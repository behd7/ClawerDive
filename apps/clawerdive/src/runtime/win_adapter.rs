//! Windows runtime adapter assembling capture, Win32 tools and kill switch.

use std::io::{ErrorKind, Read};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dive_capture::diff::FrameThumbnail;
use dive_capture::pipeline::{EncodeOptions, FrameProcessor};
use dive_capture::smart_fps::{SmartFpsConfig, SmartFpsScheduler};
use dive_capture::stream::{HighResFrameCache, LatestFrameChannel};
use dive_capture::windows_backend::{
    CaptureEvent, CaptureEventHandler, CaptureSession, CaptureStreamOptions, WindowsFrameSource,
};
use dive_capture::{CaptureError, EncodedFrame, RawFrame};
use dive_capture::{FrameSource, LatestFrameReceiver, LatestFrameSender};
use dive_core::config::AppConfig;
use dive_core::metrics::MetricsRegistry;
use dive_core::telemetry::now_epoch_ms;
use dive_windows::kill_switch::KillSwitchConfig;
use dive_windows::win32::clipboard::Win32Clipboard;
use dive_windows::win32::dpi::{try_enable_per_monitor_v2_dpi, virtual_desktop_rect};
use dive_windows::win32::hook::Win32KillSwitch;
use dive_windows::win32::input::Win32InputController;
use dive_windows::win32::uia::Win32UiaProvider;
use dive_windows::win32::window::Win32WindowManager;
use dive_windows::{
    MonitorRect, NoopOverlayController, OcrProvider, OverlayController, Win32OcrProvider,
    Win32Overlay, WindowsError,
};
use tokio_util::sync::CancellationToken;
use windows::core::PCWSTR;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use super::engine::{
    CaptureSignals, HighResFrameSource, KillSwitch, KillSwitchAbortInfo, KillSwitchFactory,
};
use super::executor::{DesktopToolExecutor, ShellOutput, SystemToolRunner};

const SHELL_TIMEOUT: Duration = Duration::from_secs(15);
const SHELL_POLL_INTERVAL: Duration = Duration::from_millis(20);
const POWERSHELL_UTF8_PREFIX: &str = "try { [Console]::InputEncoding = [System.Text.Encoding]::UTF8; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch {}; $OutputEncoding = [System.Text.Encoding]::UTF8; ";

/// Wrap a PowerShell command with UTF-8 console/output encoding setup.
pub(crate) fn wrap_powershell_utf8_command(command: &str) -> String {
    format!("{POWERSHELL_UTF8_PREFIX}{command}")
}

/// Windows-only real `SystemToolRunner` using `Command` and PowerShell.
#[derive(Debug, Default)]
pub struct Win32SystemRunner;

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn shell_execute_open(target: &str, args: &[String]) -> Result<(), WindowsError> {
    let operation = wide_null("open");
    let file = wide_null(target);
    let parameters = if args.is_empty() {
        None
    } else {
        Some(wide_null(&args.join(" ")))
    };
    let parameters_ptr = parameters
        .as_ref()
        .map_or(PCWSTR::null(), |value| PCWSTR::from_raw(value.as_ptr()));
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR::from_raw(operation.as_ptr()),
            PCWSTR::from_raw(file.as_ptr()),
            parameters_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code <= 32 {
        Err(WindowsError::Platform(format!(
            "ShellExecuteW failed to open `{target}` (code {code})"
        )))
    } else {
        Ok(())
    }
}

impl SystemToolRunner for Win32SystemRunner {
    fn open_app(&self, name_or_path: &str, args: &[String]) -> Result<(), WindowsError> {
        let lower = name_or_path.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return shell_execute_open(name_or_path, args);
        }
        match Command::new(name_or_path)
            .args(args)
            .stdin(Stdio::null())
            .spawn()
        {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                shell_execute_open(name_or_path, args)
            }
            Err(error) => Err(WindowsError::Platform(format!(
                "failed to open `{name_or_path}`: {error}"
            ))),
        }
    }

    fn run_shell(&self, command: &str, cwd: Option<&str>) -> Result<ShellOutput, WindowsError> {
        let wrapped_command = wrap_powershell_utf8_command(command);
        let mut child_command = Command::new("powershell.exe");
        child_command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &wrapped_command,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            child_command.current_dir(dir);
        }

        let mut child = child_command.spawn().map_err(|error| {
            WindowsError::Platform(format!("failed to spawn powershell.exe: {error}"))
        })?;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut buffer);
            }
            buffer
        });
        let stderr_reader = std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buffer);
            }
            buffer
        });

        let deadline = Instant::now() + SHELL_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(SHELL_POLL_INTERVAL);
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };

        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        let Some(status) = status else {
            return Err(WindowsError::Platform(format!(
                "PowerShell command timed out after {}s",
                SHELL_TIMEOUT.as_secs()
            )));
        };
        Ok(ShellOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        })
    }
}

struct Win32KillSwitchHandle {
    token: CancellationToken,
    switch: Mutex<Option<Win32KillSwitch>>,
}

impl Win32KillSwitchHandle {
    fn new(token: CancellationToken, switch: Win32KillSwitch) -> Self {
        Self {
            token,
            switch: Mutex::new(Some(switch)),
        }
    }
}

impl KillSwitch for Win32KillSwitchHandle {
    fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    fn arm(&self) {
        if let Ok(guard) = self.switch.lock() {
            if let Some(switch) = guard.as_ref() {
                switch.arm();
            }
        }
    }

    fn disarm(&self) {
        if let Ok(guard) = self.switch.lock() {
            if let Some(switch) = guard.as_ref() {
                switch.disarm();
            }
        }
    }

    fn stop(&self) {
        if let Ok(mut guard) = self.switch.lock() {
            if let Some(switch) = guard.take() {
                let _ = switch.stop();
            }
        }
    }

    fn abort_info(&self) -> Option<KillSwitchAbortInfo> {
        let guard = self.switch.lock().ok()?;
        let switch = guard.as_ref()?;
        let reason = switch.abort_reason()?;
        Some(KillSwitchAbortInfo {
            source: reason.as_str().to_owned(),
            triggered_at_ms: switch.triggered_at_ms(),
        })
    }
}

impl Drop for Win32KillSwitchHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Factory creating fresh `Win32KillSwitch` instances with new tokens.
#[derive(Debug, Clone)]
pub struct Win32KillSwitchFactory {
    config: KillSwitchConfig,
}

impl Win32KillSwitchFactory {
    pub fn new(config: KillSwitchConfig) -> Self {
        Self { config }
    }
}

impl KillSwitchFactory for Win32KillSwitchFactory {
    fn create(&self) -> Result<Box<dyn KillSwitch>, String> {
        let token = CancellationToken::new();
        let switch = Win32KillSwitch::start(self.config, token.clone())
            .map_err(|error| error.to_string())?;
        Ok(Box::new(Win32KillSwitchHandle::new(token, switch)))
    }
}

/// Guard that stops the capture session/thread on drop.
pub struct WindowsCaptureGuard {
    session: Option<CaptureSession>,
}

impl WindowsCaptureGuard {
    /// Stop capture and join the capture worker thread.
    pub fn stop(&mut self) -> Result<(), String> {
        if let Some(session) = self.session.take() {
            session.stop().map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

impl Drop for WindowsCaptureGuard {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct CaptureEncodeHandler {
    processor: FrameProcessor,
    options: EncodeOptions,
    sender: LatestFrameSender,
    scheduler: SmartFpsScheduler,
    last_action_epoch_ms: u64,
    last_action_seq: u64,
    signals: CaptureSignals,
    high_res_cache: HighResFrameCache,
    force_encode: Arc<AtomicBool>,
    metrics: Arc<MetricsRegistry>,
}

impl CaptureEncodeHandler {
    fn sync_signals(&mut self) {
        // Engine publishes action_epoch_ms before action_seq; read the
        // sequence first and only load the epoch when the sequence advanced.
        let action_seq = self.signals.action_seq.load(Ordering::Acquire);
        if action_seq != 0 && action_seq != self.last_action_seq {
            let action_epoch = self.signals.action_epoch_ms.load(Ordering::Acquire);
            self.scheduler
                .notify_action_with_seq(action_epoch, action_seq);
            self.last_action_seq = action_seq;
            self.last_action_epoch_ms = action_epoch;
        } else if action_seq == 0 {
            let action_epoch = self.signals.action_epoch_ms.load(Ordering::Acquire);
            if action_epoch != 0 && action_epoch != self.last_action_epoch_ms {
                self.scheduler.notify_action(action_epoch);
                self.last_action_epoch_ms = action_epoch;
            }
        }
        self.scheduler
            .set_active(self.signals.session_active.load(Ordering::Acquire));
    }
}

impl CaptureEventHandler for CaptureEncodeHandler {
    fn on_capture_event(&mut self, event: CaptureEvent<'_>) {
        self.metrics.record_capture_raw();
        if self.signals.privacy_paused.load(Ordering::Acquire) {
            return;
        }
        self.sync_signals();
        let now_ms = now_epoch_ms();
        let current_seq = self.signals.action_seq.load(Ordering::Acquire);
        let mut high_res_updated = false;
        if event.is_new_frame
            && current_seq > 0
            && now_ms <= self.last_action_epoch_ms.saturating_add(2000)
        {
            let _ = self.high_res_cache.try_update(event.frame.clone());
            high_res_updated = true;
            if self.signals.last_effect_action_seq.load(Ordering::Acquire) != current_seq {
                self.signals
                    .first_effect_ms
                    .store(now_ms, Ordering::Release);
            }
            self.signals.last_effect_ms.store(now_ms, Ordering::Release);
            self.signals
                .last_effect_action_seq
                .store(current_seq, Ordering::Release);
        }
        let thumbnail = match FrameThumbnail::from_raw_frame(event.frame) {
            Ok(thumbnail) => thumbnail,
            Err(error) => {
                self.metrics.record_capture_dropped();
                tracing::warn!(%error, "thumbnail sampling failed");
                return;
            }
        };
        let forced = self.force_encode.swap(false, Ordering::AcqRel);
        let decision = self.scheduler.evaluate(now_ms, thumbnail, forced);
        let force_high_res = self.signals.force_high_res.swap(false, Ordering::AcqRel);
        if !decision.should_encode && !force_high_res {
            return;
        }
        // Copy the full raw frame only for an actual encode or an explicit
        // high-res grounding request, never for every 165Hz callback.
        if !high_res_updated {
            let _ = self.high_res_cache.try_update(event.frame.clone());
        }
        if !decision.should_encode {
            return;
        }
        let copy_us = u64::try_from(event.copy_time.as_micros()).unwrap_or(u64::MAX);
        match self.processor.process_to_jpeg(event.frame, self.options) {
            Ok(encoded) => {
                let total_us = copy_us
                    .saturating_add(encoded.resize_us)
                    .saturating_add(encoded.encode_us);
                self.metrics.record_capture_encoded(
                    encoded.resize_us,
                    encoded.encode_us,
                    total_us,
                    u64::try_from(encoded.frame.data.len()).unwrap_or(u64::MAX),
                    forced,
                );
                self.sender.publish_with_tag(encoded.frame, current_seq);
                self.metrics
                    .set_capture_channel_dropped(self.sender.dropped_frames());
            }
            Err(error) => {
                self.metrics.record_capture_dropped();
                tracing::warn!(%error, "capture frame encode failed");
            }
        }
    }
}

struct HighResCaptureSource {
    cache: HighResFrameCache,
    processor: Mutex<FrameProcessor>,
}

impl HighResFrameSource for HighResCaptureSource {
    fn encode_latest(&self, options: EncodeOptions) -> Result<Option<EncodedFrame>, CaptureError> {
        let mut processor = self.processor.lock().map_err(|_| {
            CaptureError::InvalidArgument("grounding frame processor lock poisoned".to_owned())
        })?;
        self.cache.encode_latest(&mut processor, options)
    }

    fn clear(&self) {
        self.cache.clear();
    }

    fn latest_raw_frame(&self) -> Option<Arc<RawFrame>> {
        self.cache.latest_frame()
    }
}

/// Assembled Windows runtime pieces for the CLI session engine.
pub struct WindowsRuntimeParts {
    pub executor: Arc<DesktopToolExecutor>,
    pub kill_switch_factory: Arc<dyn KillSwitchFactory>,
    pub frames: Option<LatestFrameReceiver>,
    pub capture_guard: Option<WindowsCaptureGuard>,
    pub force_encode: Option<Arc<AtomicBool>>,
    pub capture_signals: Option<CaptureSignals>,
    pub high_res_frame: Option<Arc<dyn HighResFrameSource>>,
    /// Overlay controller (Direct2D overlay when available, otherwise a no-op).
    pub overlay: Option<Arc<dyn OverlayController>>,
    /// Optional Windows local OCR engine for L1.5/local text reading.
    pub ocr: Option<Arc<dyn OcrProvider>>,
}

/// Try to start the Direct2D overlay; fall back to a no-op controller when no
/// desktop session is available or capture exclusion cannot be guaranteed.
fn start_overlay_controller() -> Arc<dyn OverlayController> {
    match Win32Overlay::start() {
        Ok(overlay) => {
            if overlay.is_capture_excluded() {
                Arc::new(overlay)
            } else {
                tracing::warn!(
                    "Direct2D overlay is not capture-excluded; falling back to no-op overlay"
                );
                overlay.shutdown();
                Arc::new(NoopOverlayController)
            }
        }
        Err(error) => {
            tracing::warn!(%error, "Direct2D overlay unavailable; falling back to no-op overlay");
            Arc::new(NoopOverlayController)
        }
    }
}

/// Fallback secret lookup backed by the Windows DPAPI vault at
/// `%APPDATA%\ClawerDive\secrets.json`. Missing vault files or unreadable
/// entries quietly resolve to `None` so `.env` loading keeps working.
pub fn dpapi_secret_lookup() -> impl Fn(&str) -> Option<String> + Send + Sync {
    use dive_windows::dpapi::EncryptedSecretVault;
    use dive_windows::Win32DpapiProtector;
    let vault = EncryptedSecretVault::default_vault_path()
        .filter(|path| path.is_file())
        .map(|path| EncryptedSecretVault::new(path, Arc::new(Win32DpapiProtector::new())));
    move |name: &str| match vault.as_ref() {
        Some(vault) => match vault.get(name) {
            Ok(secret) => secret,
            Err(error) => {
                tracing::debug!(%error, "DPAPI secret lookup failed; ignoring entry");
                None
            }
        },
        None => None,
    }
}

type CapturePipelineParts = (
    LatestFrameReceiver,
    WindowsCaptureGuard,
    Arc<AtomicBool>,
    CaptureSignals,
    Arc<dyn HighResFrameSource>,
);

fn start_capture_pipeline(
    config: &AppConfig,
    metrics: &Arc<MetricsRegistry>,
) -> Result<CapturePipelineParts, String> {
    let (sender, receiver) = LatestFrameChannel::new();
    let options = EncodeOptions {
        max_width: config.capture.stream_max_width,
        jpeg_quality: config.capture.jpeg_quality,
    };
    let smart_config = SmartFpsConfig {
        idle_fps: config.capture.idle_fps,
        active_fps: config.capture.active_fps,
        verify_delays_ms: config.capture.verify_delays_ms.clone(),
        ..SmartFpsConfig::default()
    };
    let force_encode = Arc::new(AtomicBool::new(false));
    let signals = CaptureSignals::default();
    let high_res_cache = HighResFrameCache::default();
    let handler = CaptureEncodeHandler {
        processor: FrameProcessor::new(),
        options,
        sender,
        scheduler: SmartFpsScheduler::new(smart_config),
        last_action_epoch_ms: 0,
        last_action_seq: 0,
        signals: signals.clone(),
        high_res_cache: high_res_cache.clone(),
        force_encode: Arc::clone(&force_encode),
        metrics: Arc::clone(metrics),
    };
    let stream_options = CaptureStreamOptions {
        warmup_frames: 2,
        max_frames: None,
        poll_timeout_ms: 16,
        emit_cached_on_timeout: true,
    };
    let session = CaptureSession::start(0, stream_options, handler)
        .map_err(|error| format!("failed to start screen capture: {error}"))?;
    let selection = session.backend();
    metrics.set_capture_backend(
        selection.active.as_str(),
        selection.fallback_reason.as_deref(),
    );
    let high_res_source: Arc<dyn HighResFrameSource> = Arc::new(HighResCaptureSource {
        cache: high_res_cache,
        processor: Mutex::new(FrameProcessor::new()),
    });
    Ok((
        receiver,
        WindowsCaptureGuard {
            session: Some(session),
        },
        force_encode,
        signals,
        high_res_source,
    ))
}

/// Build Windows tools, kill-switch factory and optional latest-frame capture.
pub fn build_runtime_parts(
    config: &AppConfig,
    dry_run: bool,
    no_capture: bool,
    metrics: Arc<MetricsRegistry>,
) -> Result<WindowsRuntimeParts, String> {
    try_enable_per_monitor_v2_dpi().map_err(|error| error.to_string())?;
    let source = WindowsFrameSource::new();
    let monitor = match source.list_monitors() {
        Ok(monitors) if !monitors.is_empty() => {
            let first = monitors[0];
            MonitorRect {
                origin_x: first.origin_x,
                origin_y: first.origin_y,
                width: first.width,
                height: first.height,
            }
        }
        _ => {
            let desktop = virtual_desktop_rect().map_err(|error| error.to_string())?;
            MonitorRect {
                origin_x: desktop.left,
                origin_y: desktop.top,
                width: desktop.width,
                height: desktop.height,
            }
        }
    };
    let overlay_controller = start_overlay_controller();
    let ocr: Option<Arc<dyn OcrProvider>> = match Win32OcrProvider::new() {
        Ok(provider) => Some(Arc::new(provider)),
        Err(error) => {
            tracing::warn!(%error, "Windows local OCR unavailable; L1.5/local text reading disabled");
            None
        }
    };
    let executor = Arc::new(
        DesktopToolExecutor::new(
            Box::new(Win32InputController::new()),
            Arc::new(Win32UiaProvider),
            Arc::new(Win32Clipboard),
            Arc::new(Win32SystemRunner),
            monitor,
            dry_run,
        )
        .with_window_manager(Arc::new(Win32WindowManager))
        .with_overlay(Arc::clone(&overlay_controller)),
    );
    let kill_config = KillSwitchConfig {
        mouse_override_px: config.safety.mouse_override_px,
        double_esc_abort: config.safety.double_esc_abort,
        double_esc_window_ms: 1000,
    };
    let kill_switch_factory: Arc<dyn KillSwitchFactory> =
        Arc::new(Win32KillSwitchFactory::new(kill_config));
    let (frames, capture_guard, force_encode, capture_signals, high_res_frame) = if no_capture {
        (None, None, None, None, None)
    } else {
        let (receiver, guard, force, signals, high_res) = start_capture_pipeline(config, &metrics)?;
        (
            Some(receiver),
            Some(guard),
            Some(force),
            Some(signals),
            Some(high_res),
        )
    };
    Ok(WindowsRuntimeParts {
        executor,
        kill_switch_factory,
        frames,
        capture_guard,
        force_encode,
        capture_signals,
        high_res_frame,
        overlay: Some(overlay_controller),
        ocr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_command_wrapper_sets_utf8_and_preserves_original() {
        let command = "Get-ChildItem | Select-Object -ExpandProperty Name";
        let wrapped = wrap_powershell_utf8_command(command);
        assert!(wrapped.starts_with(POWERSHELL_UTF8_PREFIX));
        assert!(wrapped.contains("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8"));
        assert!(wrapped.contains("[Console]::InputEncoding = [System.Text.Encoding]::UTF8"));
        assert!(wrapped.contains("$OutputEncoding = [System.Text.Encoding]::UTF8"));
        assert!(wrapped.ends_with(command));
        assert_eq!(wrap_powershell_utf8_command(""), POWERSHELL_UTF8_PREFIX);
    }
}
