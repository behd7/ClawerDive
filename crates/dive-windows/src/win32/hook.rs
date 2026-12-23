//! Physical input kill switch using low-level mouse/keyboard hooks.
//!
//! The hooks run on a dedicated named OS thread with its own message loop.
//! Callback state is thread-local plus atomic outputs, so the hook path takes
//! no cross-thread locks and never blocks.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
    LLKHF_LOWER_IL_INJECTED, LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT,
    PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_MOUSEMOVE, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::error::WindowsError;
use crate::kill_switch::{AbortReason, KillSwitchConfig, KillSwitchTracker};

const ABORT_KIND_NONE: u64 = 0;
const ABORT_KIND_MOUSE: u64 = 1;
const ABORT_KIND_DOUBLE_ESC: u64 = 2;

struct HookThreadState {
    tracker: KillSwitchTracker,
    tracker_armed: bool,
    tracker_epoch: u64,
    armed: Arc<AtomicBool>,
    arm_epoch: Arc<AtomicU64>,
    cancel: CancellationToken,
    abort_kind: Arc<AtomicU64>,
    abort_distance_bits: Arc<AtomicU64>,
    triggered_at_ms: Arc<AtomicU64>,
    started: Instant,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookThreadState>> = const { RefCell::new(None) };
}

#[derive(Clone)]
struct HookShared {
    armed: Arc<AtomicBool>,
    arm_epoch: Arc<AtomicU64>,
    cancel: CancellationToken,
    abort_kind: Arc<AtomicU64>,
    abort_distance_bits: Arc<AtomicU64>,
    triggered_at_ms: Arc<AtomicU64>,
}

impl HookShared {
    fn new(cancel: CancellationToken) -> Self {
        Self {
            armed: Arc::new(AtomicBool::new(false)),
            arm_epoch: Arc::new(AtomicU64::new(0)),
            cancel,
            abort_kind: Arc::new(AtomicU64::new(ABORT_KIND_NONE)),
            abort_distance_bits: Arc::new(AtomicU64::new(0)),
            triggered_at_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn arm(&self) {
        self.abort_kind.store(ABORT_KIND_NONE, Ordering::Release);
        self.abort_distance_bits.store(0, Ordering::Release);
        self.triggered_at_ms.store(0, Ordering::Release);
        self.arm_epoch.fetch_add(1, Ordering::AcqRel);
        self.armed.store(true, Ordering::Release);
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::Release);
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn sync_tracker_armed(state: &mut HookThreadState) -> bool {
    let armed_now = state.armed.load(Ordering::Acquire);
    if armed_now {
        let epoch_now = state.arm_epoch.load(Ordering::Acquire);
        if !state.tracker_armed || epoch_now != state.tracker_epoch {
            // arm() bumps arm_epoch after clearing outputs; any arm epoch change
            // (including a quick disarm() -> arm() between hook events) resets
            // the tracker anchor, Esc history and latched trigger state.
            state.tracker.arm();
            state.tracker_armed = true;
            state.tracker_epoch = epoch_now;
        }
    } else if state.tracker_armed {
        state.tracker.disarm();
        state.tracker_armed = false;
    }
    armed_now
}

fn trigger_abort(state: &HookThreadState, reason: AbortReason) {
    let kind = match reason {
        AbortReason::PhysicalMouseMove { distance_px } => {
            state
                .abort_distance_bits
                .store(distance_px.to_bits(), Ordering::Release);
            ABORT_KIND_MOUSE
        }
        AbortReason::DoubleEsc => ABORT_KIND_DOUBLE_ESC,
    };
    state.abort_kind.store(kind, Ordering::Release);
    state
        .triggered_at_ms
        .store(now_epoch_ms(), Ordering::Release);
    state.cancel.cancel();
}

fn handle_mouse_event(wparam: WPARAM, lparam: LPARAM) {
    if wparam.0 as u32 != WM_MOUSEMOVE || lparam.0 == 0 {
        return;
    }
    let info_ptr = lparam.0 as *const MSLLHOOKSTRUCT;
    if info_ptr.is_null() {
        return;
    }
    // SAFETY: For WH_MOUSE_LL callbacks lParam points to a valid
    // MSLLHOOKSTRUCT for the duration of the callback.
    let info = unsafe { &*info_ptr };
    let injected = (info.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0;
    let x = info.pt.x;
    let y = info.pt.y;

    HOOK_STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            if let Some(state) = slot.as_mut() {
                if !sync_tracker_armed(state) {
                    return;
                }
                if let Some(reason) = state.tracker.on_mouse_move(x, y, injected) {
                    trigger_abort(state, reason);
                }
            }
        }
    });
}

fn handle_keyboard_event(wparam: WPARAM, lparam: LPARAM) {
    if lparam.0 == 0 {
        return;
    }
    let message = wparam.0 as u32;
    let is_key_down = match message {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return,
    };
    let info_ptr = lparam.0 as *const KBDLLHOOKSTRUCT;
    if info_ptr.is_null() {
        return;
    }
    // SAFETY: For WH_KEYBOARD_LL callbacks lParam points to a valid
    // KBDLLHOOKSTRUCT for the duration of the callback.
    let info = unsafe { &*info_ptr };
    let is_escape = info.vkCode == u32::from(VK_ESCAPE.0);
    let injected = (info.flags.0 & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0)) != 0;

    HOOK_STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            if let Some(state) = slot.as_mut() {
                if !sync_tracker_armed(state) {
                    return;
                }
                let now_ms = u64::try_from(state.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                if let Some(reason) =
                    state
                        .tracker
                        .on_key_event(is_escape, is_key_down, injected, now_ms)
                {
                    trigger_abort(state, reason);
                }
            }
        }
    });
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        handle_mouse_event(wparam, lparam);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        handle_keyboard_event(wparam, lparam);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn clear_thread_state() {
    HOOK_STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = None;
        }
    });
}

fn run_hook_thread(
    config: KillSwitchConfig,
    shared: HookShared,
    startup_tx: mpsc::Sender<Result<u32, WindowsError>>,
) {
    let thread_id = unsafe { GetCurrentThreadId() };

    // Force creation of this thread's message queue before publishing its id,
    // so PostThreadMessageW(WM_QUIT) from a concurrent stop() cannot race.
    let mut queue_probe = MSG::default();
    let _ = unsafe { PeekMessageW(&mut queue_probe, None, 0, 0, PM_NOREMOVE) };

    let state = HookThreadState {
        tracker: KillSwitchTracker::new(config),
        tracker_armed: false,
        tracker_epoch: 0,
        armed: Arc::clone(&shared.armed),
        arm_epoch: Arc::clone(&shared.arm_epoch),
        cancel: shared.cancel,
        abort_kind: Arc::clone(&shared.abort_kind),
        abort_distance_bits: Arc::clone(&shared.abort_distance_bits),
        triggered_at_ms: Arc::clone(&shared.triggered_at_ms),
        started: Instant::now(),
    };
    HOOK_STATE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = Some(state);
        }
    });

    let mouse_hook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0) }
    {
        Ok(hook) => hook,
        Err(error) => {
            clear_thread_state();
            drop(startup_tx.send(Err(WindowsError::Platform(format!(
                "SetWindowsHookExW(WH_MOUSE_LL) failed: {error}"
            )))));
            return;
        }
    };

    let keyboard_hook =
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0) } {
            Ok(hook) => hook,
            Err(error) => {
                let _ = unsafe { UnhookWindowsHookEx(mouse_hook) };
                clear_thread_state();
                drop(startup_tx.send(Err(WindowsError::Platform(format!(
                    "SetWindowsHookExW(WH_KEYBOARD_LL) failed: {error}"
                )))));
                return;
            }
        };

    drop(startup_tx.send(Ok(thread_id)));

    let mut msg = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Err(error) = unsafe { UnhookWindowsHookEx(mouse_hook) } {
        tracing::warn!(%error, "failed to unhook WH_MOUSE_LL");
    }
    if let Err(error) = unsafe { UnhookWindowsHookEx(keyboard_hook) } {
        tracing::warn!(%error, "failed to unhook WH_KEYBOARD_LL");
    }
    clear_thread_state();
}

/// Physical input kill switch running low-level hooks on a dedicated thread.
pub struct Win32KillSwitch {
    shared: HookShared,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Win32KillSwitch {
    /// Install low-level mouse/keyboard hooks on a dedicated OS thread.
    pub fn start(
        config: KillSwitchConfig,
        cancel: CancellationToken,
    ) -> Result<Self, WindowsError> {
        let shared = HookShared::new(cancel);
        let (startup_tx, startup_rx) = mpsc::channel::<Result<u32, WindowsError>>();
        let thread_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("dive-windows-kill-switch".to_owned())
            .spawn(move || run_hook_thread(config, thread_shared, startup_tx))
            .map_err(|error| {
                WindowsError::Platform(format!("failed to spawn kill-switch hook thread: {error}"))
            })?;

        match startup_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                shared,
                thread_id,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(WindowsError::Platform(
                    "kill-switch hook thread exited during startup".to_owned(),
                ))
            }
        }
    }

    /// Arm physical preemption detection (active AI execution/thinking).
    ///
    /// Clears any previous abort reason/timestamp, increments the arm epoch so
    /// the hook thread resets its tracker on the next event even after a quick
    /// `disarm()` -> `arm()` cycle, and sets `armed`.
    ///
    /// Note: the [`CancellationToken`] passed at construction is one-shot; once
    /// cancelled it stays cancelled. A new cancellable execution round needs a
    /// new [`Win32KillSwitch`] and a new token.
    pub fn arm(&self) {
        self.shared.arm();
    }

    /// Disarm physical preemption detection.
    pub fn disarm(&self) {
        self.shared.disarm();
    }

    /// Whether the switch is currently armed.
    pub fn is_armed(&self) -> bool {
        self.shared.armed.load(Ordering::Acquire)
    }

    /// Clone of the cancellation token passed at construction.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.shared.cancel.clone()
    }

    /// Recorded abort reason, if triggered.
    pub fn abort_reason(&self) -> Option<AbortReason> {
        match self.shared.abort_kind.load(Ordering::Acquire) {
            ABORT_KIND_MOUSE => {
                let bits = self.shared.abort_distance_bits.load(Ordering::Acquire);
                Some(AbortReason::PhysicalMouseMove {
                    distance_px: f64::from_bits(bits),
                })
            }
            ABORT_KIND_DOUBLE_ESC => Some(AbortReason::DoubleEsc),
            _ => None,
        }
    }

    /// Stable numeric abort kind (`0` none, `1` mouse move, `2` double Esc).
    pub fn abort_kind(&self) -> u64 {
        self.shared.abort_kind.load(Ordering::Acquire)
    }

    /// UNIX epoch milliseconds when the abort was triggered.
    pub fn triggered_at_ms(&self) -> Option<u64> {
        let value = self.shared.triggered_at_ms.load(Ordering::Acquire);
        if value == 0 {
            None
        } else {
            Some(value)
        }
    }

    /// Signal the hook thread to exit, unhook both hooks, and join the thread.
    pub fn stop(mut self) -> Result<(), WindowsError> {
        self.stop_inner()
    }

    fn stop_inner(&mut self) -> Result<(), WindowsError> {
        if self.thread_id != 0 {
            let thread_id = std::mem::take(&mut self.thread_id);
            if let Err(error) =
                unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
            {
                let finished = self
                    .thread
                    .as_ref()
                    .is_some_and(std::thread::JoinHandle::is_finished);
                if !finished {
                    self.thread_id = thread_id;
                    return Err(WindowsError::Platform(format!(
                        "PostThreadMessageW(WM_QUIT) failed: {error}"
                    )));
                }
            }
        }
        if let Some(handle) = self.thread.take() {
            if handle.join().is_err() {
                return Err(WindowsError::Platform(
                    "kill-switch hook thread panicked".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

impl Drop for Win32KillSwitch {
    fn drop(&mut self) {
        let _ = self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(shared: &HookShared) -> HookThreadState {
        HookThreadState {
            tracker: KillSwitchTracker::new(KillSwitchConfig::default()),
            tracker_armed: false,
            tracker_epoch: 0,
            armed: Arc::clone(&shared.armed),
            arm_epoch: Arc::clone(&shared.arm_epoch),
            cancel: shared.cancel.clone(),
            abort_kind: Arc::clone(&shared.abort_kind),
            abort_distance_bits: Arc::clone(&shared.abort_distance_bits),
            triggered_at_ms: Arc::clone(&shared.triggered_at_ms),
            started: Instant::now(),
        }
    }

    #[test]
    fn arm_epoch_resets_hook_tracker_after_quick_disarm_arm() {
        let shared = HookShared::new(CancellationToken::new());
        let mut state = test_state(&shared);

        shared.arm();
        assert!(sync_tracker_armed(&mut state));
        assert!(state.tracker.on_mouse_move(100, 100, false).is_none());
        assert!(state.tracker.on_mouse_move(200, 100, false).is_some());
        assert!(state.tracker.is_triggered());

        // Simulate disarm -> arm between two hook events: the hook thread
        // never observes the disarmed phase, so the epoch change alone must
        // reset the tracker latch/anchor.
        shared.disarm();
        shared.arm();
        assert!(sync_tracker_armed(&mut state));
        assert!(!state.tracker.is_triggered());
        assert!(state.tracker.on_mouse_move(300, 300, false).is_none());
        assert!(state.tracker.on_mouse_move(400, 300, false).is_some());
    }

    #[test]
    fn arm_clears_previous_abort_outputs_and_bumps_epoch() {
        let shared = HookShared::new(CancellationToken::new());
        let epoch = shared.arm_epoch.load(Ordering::Acquire);
        shared.abort_kind.store(ABORT_KIND_MOUSE, Ordering::Release);
        shared
            .abort_distance_bits
            .store(17.5f64.to_bits(), Ordering::Release);
        shared.triggered_at_ms.store(123_456, Ordering::Release);

        shared.arm();

        assert_eq!(shared.abort_kind.load(Ordering::Acquire), ABORT_KIND_NONE);
        assert_eq!(shared.abort_distance_bits.load(Ordering::Acquire), 0);
        assert_eq!(shared.triggered_at_ms.load(Ordering::Acquire), 0);
        assert_eq!(shared.arm_epoch.load(Ordering::Acquire), epoch + 1);
        assert!(shared.armed.load(Ordering::Acquire));
    }
}
