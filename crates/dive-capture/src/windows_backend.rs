//! Windows screen capture backend.
//!
//! Capture prefers Windows Graphics Capture (WGC) via `windows-capture` and
//! automatically falls back to DXGI Desktop Duplication when WGC creation is
//! denied or unavailable (for example when Windows 11 24H2+/26H2 returns
//! `E_ACCESSDENIED` for programmatic capture by unpackaged applications).
//! Both backends run on dedicated OS threads and preserve `row_pitch`
//! handling while copying `Bgra8` frames.

use std::ffi::c_void;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{E_ACCESSDENIED, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::d3d11::StagingTexture;
use windows_capture::dxgi_duplication_api::{
    DxgiDuplicationApi, DxgiDuplicationFormat, DxgiDuplicationFrame, Error as DxgiError,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

use crate::error::CaptureError;
use crate::pipeline::RawFrame;
use crate::types::{CapturedFrame, FrameFormat, FrameSource, MonitorBounds};

/// Timeout for a single one-shot [`WindowsFrameSource::capture_frame`] call.
const ONE_SHOT_TIMEOUT: Duration = Duration::from_millis(2000);

/// Maximum consecutive DXGI duplication reconnect attempts after access loss.
const MAX_DXGI_RECONNECT_ATTEMPTS: u32 = 3;

/// Timeout before a streaming DXGI session gives up waiting for its first frame.
const INITIAL_FRAME_TIMEOUT: Duration = Duration::from_millis(5000);

/// Capture backends supported by [`WindowsFrameSource`] / [`CaptureSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackendKind {
    /// Windows Graphics Capture (preferred).
    Wgc,
    /// DXGI Desktop Duplication (automatic fallback).
    DxgiDuplication,
}

impl CaptureBackendKind {
    /// Lowercase identifier used in logs and benchmark output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wgc => "wgc",
            Self::DxgiDuplication => "dxgi_duplication",
        }
    }
}

impl fmt::Display for CaptureBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The backend actually in effect and the reason for falling back from WGC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendSelection {
    pub active: CaptureBackendKind,
    pub fallback_reason: Option<String>,
}

impl BackendSelection {
    /// Human-readable backend description for logs and benchmark reports.
    pub fn description(&self) -> String {
        match &self.fallback_reason {
            Some(reason) => format!("{} (fallback from {reason})", self.active.as_str()),
            None => self.active.as_str().to_owned(),
        }
    }
}

/// Options for a continuous [`CaptureSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureStreamOptions {
    /// Number of initial capture events skipped before callbacks start.
    pub warmup_frames: usize,
    /// Stop automatically after delivering this many callbacks (`None` = unlimited).
    pub max_frames: Option<usize>,
    /// Maximum blocking wait per `AcquireNextFrame` call for DXGI (milliseconds).
    pub poll_timeout_ms: u32,
    /// Re-emit the cached frame on DXGI timeout instead of waiting silently.
    pub emit_cached_on_timeout: bool,
}

impl Default for CaptureStreamOptions {
    fn default() -> Self {
        Self {
            warmup_frames: 0,
            max_frames: None,
            poll_timeout_ms: 16,
            emit_cached_on_timeout: true,
        }
    }
}

/// A single event delivered by [`CaptureSession`] to its handler.
#[derive(Debug)]
pub struct CaptureEvent<'a> {
    /// Backend that produced this event.
    pub backend: CaptureBackendKind,
    /// Packed raw pixel frame (valid only for the duration of the callback).
    pub frame: &'a RawFrame,
    /// `true` for a freshly acquired frame, `false` for a reused cached frame.
    pub is_new_frame: bool,
    /// Time spent waiting for the screen to produce a frame or timeout.
    pub acquire_wait: Duration,
    /// Time spent copying GPU/staging memory into the packed raw buffer
    /// (zero for reused cached frames).
    pub copy_time: Duration,
}

/// Callback trait invoked by [`CaptureSession`] on its dedicated capture thread.
pub trait CaptureEventHandler: Send {
    /// Called once per delivered capture event.
    fn on_capture_event(&mut self, event: CaptureEvent<'_>);
}

type SharedHandler = Arc<Mutex<Box<dyn CaptureEventHandler>>>;
type RawFrameResult = Result<RawFrame, CaptureError>;

struct SessionShared {
    stop: AtomicBool,
    error: Mutex<Option<CaptureError>>,
}

impl SessionShared {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }
}

fn store_session_error(shared: &SessionShared, error: CaptureError) {
    if let Ok(mut slot) = shared.error.lock() {
        if slot.is_none() {
            *slot = Some(error);
        }
    }
}

struct LocatedMonitor {
    raw: *mut c_void,
    bounds: MonitorBounds,
}

/// Enable Per-Monitor V2 DPI awareness for this process.
///
/// Returns `Ok(())` when already enabled (Windows reports `E_ACCESSDENIED`).
pub fn try_enable_per_monitor_v2_dpi() -> Result<(), CaptureError> {
    match unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) } {
        Ok(()) => Ok(()),
        Err(error) if error.code() == E_ACCESSDENIED => Ok(()),
        Err(error) => Err(CaptureError::Platform(format!(
            "failed to enable Per-Monitor V2 DPI awareness: {error}"
        ))),
    }
}

/// Enumerate all active monitors with physical virtual-desktop coordinates.
pub fn enumerate_monitor_bounds() -> Result<Vec<MonitorBounds>, CaptureError> {
    let located = enumerate_monitors()?;
    Ok(located.into_iter().map(|item| item.bounds).collect())
}

fn enumerate_monitors() -> Result<Vec<LocatedMonitor>, CaptureError> {
    let mut found: Vec<(HMONITOR, MonitorBounds)> = Vec::new();
    let data = (&mut found as *mut Vec<(HMONITOR, MonitorBounds)>) as isize;
    let ok = unsafe { EnumDisplayMonitors(None, None, Some(monitor_enum_callback), LPARAM(data)) };
    if !ok.as_bool() {
        return Err(CaptureError::Platform(
            "EnumDisplayMonitors failed".to_owned(),
        ));
    }

    Ok(found
        .into_iter()
        .map(|(handle, bounds)| LocatedMonitor {
            raw: handle.0,
            bounds,
        })
        .collect())
}

unsafe extern "system" fn monitor_enum_callback(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> windows::core::BOOL {
    let monitors = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, MonitorBounds)>) };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(u32::MAX),
        rcMonitor: RECT::default(),
        rcWork: RECT::default(),
        dwFlags: 0,
    };
    if unsafe { GetMonitorInfoW(hmonitor, &mut info) }.as_bool() {
        let rect = info.rcMonitor;
        let width = i64::from(rect.right) - i64::from(rect.left);
        let height = i64::from(rect.bottom) - i64::from(rect.top);
        if width > 0 && height > 0 {
            if let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) {
                monitors.push((
                    hmonitor,
                    MonitorBounds {
                        origin_x: rect.left,
                        origin_y: rect.top,
                        width,
                        height,
                    },
                ));
            }
        }
    }
    TRUE
}

fn locate_monitor(monitor_index: usize) -> Result<LocatedMonitor, CaptureError> {
    let mut monitors = enumerate_monitors()?;
    if monitors.is_empty() {
        return Err(CaptureError::Platform(
            "no active display monitors found".to_owned(),
        ));
    }
    if monitor_index >= monitors.len() {
        return Err(CaptureError::InvalidArgument(format!(
            "monitor_index {monitor_index} is out of range (found {} monitor(s))",
            monitors.len()
        )));
    }
    Ok(monitors.swap_remove(monitor_index))
}

fn probe_wgc_access(monitor: Monitor) -> Result<(), String> {
    let converted: Result<GraphicsCaptureItemType, windows::core::Error> = monitor.try_into();
    match converted {
        Ok(_) => Ok(()),
        Err(error) if error.code() == E_ACCESSDENIED => Err(format!("WGC E_ACCESSDENIED: {error}")),
        Err(error) => Err(format!("WGC capture item creation failed: {error}")),
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Copy the rows of a mapped frame into a tightly packed `RawFrame`.
///
/// `row_pitch` is honored: padding bytes after `width * 4` bytes in each row
/// are stripped. `data` is reused when it already has enough capacity.
/// Returns the packed frame and the copy duration.
#[derive(Debug, Clone, Copy)]
struct RawFrameSpec {
    width: u32,
    height: u32,
    row_pitch: usize,
    format: FrameFormat,
    bounds: MonitorBounds,
}

fn copy_rows_packed_with_buffer(
    spec: RawFrameSpec,
    raw: &[u8],
    mut data: Vec<u8>,
    copy_started: Instant,
) -> Result<(RawFrame, Duration), CaptureError> {
    let RawFrameSpec {
        width,
        height,
        row_pitch,
        format,
        bounds,
    } = spec;
    if width == 0 || height == 0 {
        return Err(CaptureError::FrameGrab(format!(
            "captured frame has zero dimension: {width}x{height}"
        )));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| CaptureError::FrameGrab("frame row size overflow".to_owned()))?;
    if row_pitch < row_bytes {
        return Err(CaptureError::FrameGrab(format!(
            "row_pitch {row_pitch} is smaller than width * 4 ({row_bytes})"
        )));
    }
    let required = row_pitch
        .checked_mul(height as usize)
        .ok_or_else(|| CaptureError::FrameGrab("frame buffer size overflow".to_owned()))?;
    if raw.len() < required {
        return Err(CaptureError::FrameGrab(format!(
            "mapped frame buffer too short: need {required} bytes, got {}",
            raw.len()
        )));
    }
    let packed_len = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| CaptureError::FrameGrab("packed frame size overflow".to_owned()))?;

    data.clear();
    data.reserve(packed_len.saturating_sub(data.capacity()));
    if row_pitch == row_bytes {
        let source = raw
            .get(..required)
            .ok_or_else(|| CaptureError::FrameGrab("frame buffer slice out of range".to_owned()))?;
        data.extend_from_slice(source);
    } else {
        for row in 0..height as usize {
            let start = row * row_pitch;
            let end = start + row_bytes;
            let row_slice = raw.get(start..end).ok_or_else(|| {
                CaptureError::FrameGrab(format!(
                    "frame row {row} out of range (start={start}, end={end}, len={})",
                    raw.len()
                ))
            })?;
            data.extend_from_slice(row_slice);
        }
    }

    let copy_time = copy_started.elapsed();
    Ok((
        RawFrame {
            bounds,
            width,
            height,
            stride_bytes: row_bytes,
            format,
            captured_at_ms: now_epoch_ms(),
            data,
        },
        copy_time,
    ))
}

fn copy_wgc_frame(
    frame: &mut Frame<'_>,
    bounds: MonitorBounds,
) -> Result<(RawFrame, Duration), CaptureError> {
    copy_wgc_frame_with_buffer(frame, bounds, Vec::new())
}

fn copy_wgc_frame_with_buffer(
    frame: &mut Frame<'_>,
    bounds: MonitorBounds,
    data: Vec<u8>,
) -> Result<(RawFrame, Duration), CaptureError> {
    let copy_started = Instant::now();
    let mut buffer = frame.buffer().map_err(|error| {
        CaptureError::FrameGrab(format!("WGC frame buffer copy failed: {error}"))
    })?;
    let width = buffer.width();
    let height = buffer.height();
    let row_pitch = usize::try_from(buffer.row_pitch())
        .map_err(|_| CaptureError::FrameGrab("WGC row pitch overflow".to_owned()))?;
    let format = match buffer.color_format() {
        ColorFormat::Bgra8 => FrameFormat::Bgra8,
        ColorFormat::Rgba8 => FrameFormat::Rgba8,
        ColorFormat::Rgba16F => {
            return Err(CaptureError::Unsupported(
                "WGC Rgba16F frames are not supported".to_owned(),
            ));
        }
    };
    let raw = buffer.as_raw_buffer();
    copy_rows_packed_with_buffer(
        RawFrameSpec {
            width,
            height,
            row_pitch,
            format,
            bounds,
        },
        raw,
        data,
        copy_started,
    )
}

fn copy_dxgi_frame(
    frame: &mut DxgiDuplicationFrame<'_>,
    bounds: MonitorBounds,
) -> Result<(RawFrame, Duration), CaptureError> {
    let mut staging = None;
    copy_dxgi_frame_with_staging(frame, &mut staging, bounds, Vec::new())
}

fn copy_dxgi_frame_with_staging(
    frame: &mut DxgiDuplicationFrame<'_>,
    staging: &mut Option<StagingTexture>,
    bounds: MonitorBounds,
    data: Vec<u8>,
) -> Result<(RawFrame, Duration), CaptureError> {
    let copy_started = Instant::now();
    let frame_desc = *frame.texture_desc();
    let needs_new_staging = match staging.as_ref() {
        Some(existing) => {
            let desc = existing.desc();
            desc.Width != frame_desc.Width
                || desc.Height != frame_desc.Height
                || desc.Format != frame_desc.Format
        }
        None => true,
    };
    if needs_new_staging {
        let created = StagingTexture::new(
            frame.device(),
            frame_desc.Width,
            frame_desc.Height,
            frame_desc.Format,
        )
        .map_err(|error| {
            CaptureError::FrameGrab(format!("DXGI staging texture creation failed: {error}"))
        })?;
        *staging = Some(created);
    }

    let staging_ref = staging
        .as_mut()
        .ok_or_else(|| CaptureError::FrameGrab("DXGI staging texture unavailable".to_owned()))?;
    let mut buffer = frame.buffer_with(staging_ref).map_err(|error| {
        CaptureError::FrameGrab(format!("DXGI frame buffer copy failed: {error}"))
    })?;
    let width = buffer.width();
    let height = buffer.height();
    let row_pitch = usize::try_from(buffer.row_pitch())
        .map_err(|_| CaptureError::FrameGrab("DXGI row pitch overflow".to_owned()))?;
    let format = match buffer.format() {
        DxgiDuplicationFormat::Bgra8 => FrameFormat::Bgra8,
        DxgiDuplicationFormat::Rgba8 => FrameFormat::Rgba8,
        DxgiDuplicationFormat::Rgba16F => {
            return Err(CaptureError::Unsupported(
                "DXGI Rgba16F frames are not supported".to_owned(),
            ));
        }
    };
    let raw = buffer.as_raw_buffer();
    copy_rows_packed_with_buffer(
        RawFrameSpec {
            width,
            height,
            row_pitch,
            format,
            bounds,
        },
        raw,
        data,
        copy_started,
    )
}

fn captured_from_raw(raw: RawFrame) -> CapturedFrame {
    CapturedFrame {
        bounds: raw.bounds,
        format: raw.format,
        captured_at_ms: raw.captured_at_ms,
        data: raw.data,
    }
}

fn map_dxgi_error(error: DxgiError) -> CaptureError {
    match error {
        DxgiError::Timeout => CaptureError::Timeout("DXGI acquire_next_frame timed out".to_owned()),
        DxgiError::AccessLost => {
            CaptureError::AccessLost("DXGI duplication access lost".to_owned())
        }
        other => CaptureError::Platform(format!("DXGI capture error: {other}")),
    }
}

fn map_dxgi_init_error(error: DxgiError) -> CaptureError {
    match error {
        DxgiError::AccessLost => {
            CaptureError::AccessLost("DXGI duplication access lost during init".to_owned())
        }
        other => CaptureError::Platform(format!("DXGI duplication initialization failed: {other}")),
    }
}

fn capture_frame_dxgi(
    monitor: Monitor,
    bounds: MonitorBounds,
    timeout: Duration,
) -> Result<CapturedFrame, CaptureError> {
    let mut duplication = DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Bgra8])
        .map_err(map_dxgi_init_error)?;
    let timeout_ms = u32::try_from(timeout.as_millis().max(1)).unwrap_or(u32::MAX);
    match duplication.acquire_next_frame(timeout_ms) {
        Ok(mut frame) => {
            let (raw, _copy_time) = copy_dxgi_frame(&mut frame, bounds)?;
            Ok(captured_from_raw(raw))
        }
        Err(dxgi_error) => Err(map_dxgi_error(dxgi_error)),
    }
}

/// One-shot WGC frame handler.
struct OneshotWgcHandler {
    tx: mpsc::Sender<RawFrameResult>,
    bounds: MonitorBounds,
}

impl GraphicsCaptureApiHandler for OneshotWgcHandler {
    type Flags = (mpsc::Sender<RawFrameResult>, MonitorBounds);
    type Error = CaptureError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let (tx, bounds) = ctx.flags;
        Ok(Self { tx, bounds })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let result = copy_wgc_frame(frame, self.bounds).map(|(raw, _copy_time)| raw);
        drop(self.tx.send(result));
        capture_control.stop();
        Ok(())
    }
}

fn capture_frame_wgc(
    monitor: Monitor,
    bounds: MonitorBounds,
    timeout: Duration,
) -> Result<CapturedFrame, CaptureError> {
    let (tx, rx) = mpsc::channel();
    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::Default,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        (tx, bounds),
    );
    let control = OneshotWgcHandler::start_free_threaded(settings).map_err(|error| {
        CaptureError::Initialization(format!("failed to start WGC capture: {error}"))
    })?;

    match rx.recv_timeout(timeout) {
        Ok(result) => {
            let join_result = control.wait();
            if let Err(error) = join_result {
                tracing::warn!(target: "dive_capture", %error, "WGC oneshot capture thread join reported an error");
            }
            result.map(captured_from_raw)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            drop(control.stop());
            Err(CaptureError::Timeout(format!(
                "timed out after {} ms waiting for a WGC frame",
                timeout.as_millis()
            )))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            drop(control.stop());
            Err(CaptureError::FrameGrab(
                "WGC capture thread ended before delivering a frame".to_owned(),
            ))
        }
    }
}

struct DeliveryState {
    warmup_seen: usize,
    delivered: usize,
}

impl DeliveryState {
    fn new() -> Self {
        Self {
            warmup_seen: 0,
            delivered: 0,
        }
    }

    fn should_deliver(&mut self, options: &CaptureStreamOptions) -> bool {
        if self.warmup_seen < options.warmup_frames {
            self.warmup_seen += 1;
            return false;
        }
        if let Some(max_frames) = options.max_frames {
            if self.delivered >= max_frames {
                return false;
            }
        }
        self.delivered += 1;
        true
    }

    fn max_reached(&self, options: &CaptureStreamOptions) -> bool {
        options
            .max_frames
            .is_some_and(|max_frames| self.delivered >= max_frames)
    }
}

struct WgcStreamSeed {
    handler: SharedHandler,
    bounds: MonitorBounds,
    backend: CaptureBackendKind,
    options: CaptureStreamOptions,
    shared: Arc<SessionShared>,
}

struct WgcStreamHandler {
    handler: SharedHandler,
    bounds: MonitorBounds,
    backend: CaptureBackendKind,
    options: CaptureStreamOptions,
    shared: Arc<SessionShared>,
    delivery: DeliveryState,
    last_event_at: Option<Instant>,
    frame_buffer: Vec<u8>,
}

impl GraphicsCaptureApiHandler for WgcStreamHandler {
    type Flags = WgcStreamSeed;
    type Error = CaptureError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let seed = ctx.flags;
        Ok(Self {
            handler: seed.handler,
            bounds: seed.bounds,
            backend: seed.backend,
            options: seed.options,
            shared: seed.shared,
            delivery: DeliveryState::new(),
            last_event_at: None,
            frame_buffer: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.shared.stop.load(Ordering::SeqCst) {
            capture_control.stop();
            return Ok(());
        }

        let arrived_at = Instant::now();
        let acquire_wait = self
            .last_event_at
            .map(|previous| arrived_at.saturating_duration_since(previous))
            .unwrap_or_default();
        self.last_event_at = Some(arrived_at);

        let reuse_buffer = std::mem::take(&mut self.frame_buffer);
        let (raw, copy_time) = match copy_wgc_frame_with_buffer(frame, self.bounds, reuse_buffer) {
            Ok(captured) => captured,
            Err(error) => {
                store_session_error(&self.shared, error);
                capture_control.stop();
                return Ok(());
            }
        };

        let mut stop_now = self.shared.stop.load(Ordering::SeqCst);
        if self.delivery.should_deliver(&self.options) {
            match self.handler.lock() {
                Ok(mut guard) => guard.on_capture_event(CaptureEvent {
                    backend: self.backend,
                    frame: &raw,
                    is_new_frame: true,
                    acquire_wait,
                    copy_time,
                }),
                Err(_) => {
                    store_session_error(
                        &self.shared,
                        CaptureError::Platform("capture handler lock poisoned".to_owned()),
                    );
                    stop_now = true;
                }
            }
        }
        self.frame_buffer = raw.data;
        if self.delivery.max_reached(&self.options) || self.shared.stop.load(Ordering::SeqCst) {
            stop_now = true;
        }
        if stop_now {
            capture_control.stop();
        }
        Ok(())
    }
}

enum SessionThread {
    Wgc(CaptureControl<WgcStreamHandler, CaptureError>),
    Dxgi(JoinHandle<()>),
}

/// Continuous capture session running on a dedicated OS thread.
///
/// Prefers WGC and falls back to DXGI Desktop Duplication automatically. The
/// session stops when `max_frames` events have been delivered, when [`stop`]
/// is called, or when dropped.
pub struct CaptureSession {
    selection: BackendSelection,
    shared: Arc<SessionShared>,
    thread: Option<SessionThread>,
}

impl CaptureSession {
    /// Start a capture session for the zero-based monitor `monitor_index`.
    pub fn start<H>(
        monitor_index: usize,
        options: CaptureStreamOptions,
        handler: H,
    ) -> Result<Self, CaptureError>
    where
        H: CaptureEventHandler + 'static,
    {
        drop(try_enable_per_monitor_v2_dpi());
        let located = locate_monitor(monitor_index)?;
        let monitor = Monitor::from_raw_hmonitor(located.raw);
        let bounds = located.bounds;
        let shared = Arc::new(SessionShared::new());
        let handler: SharedHandler = Arc::new(Mutex::new(Box::new(handler)));

        let selection;
        let thread = match probe_wgc_access(monitor) {
            Ok(()) => {
                let seed = WgcStreamSeed {
                    handler: Arc::clone(&handler),
                    bounds,
                    backend: CaptureBackendKind::Wgc,
                    options,
                    shared: Arc::clone(&shared),
                };
                let settings = Settings::new(
                    monitor,
                    CursorCaptureSettings::Default,
                    DrawBorderSettings::Default,
                    SecondaryWindowSettings::Default,
                    MinimumUpdateIntervalSettings::Default,
                    DirtyRegionSettings::Default,
                    ColorFormat::Bgra8,
                    seed,
                );
                match WgcStreamHandler::start_free_threaded(settings) {
                    Ok(control) => {
                        selection = BackendSelection {
                            active: CaptureBackendKind::Wgc,
                            fallback_reason: None,
                        };
                        SessionThread::Wgc(control)
                    }
                    Err(error) => {
                        let reason = format!("WGC capture start failed: {error}");
                        tracing::warn!(
                            target: "dive_capture",
                            attempted = "wgc",
                            fallback = "dxgi_duplication",
                            reason = %reason,
                            "WGC unavailable; falling back to DXGI Desktop Duplication"
                        );
                        selection = BackendSelection {
                            active: CaptureBackendKind::DxgiDuplication,
                            fallback_reason: Some(reason),
                        };
                        let handle = spawn_dxgi_thread(
                            monitor,
                            bounds,
                            options,
                            Arc::clone(&handler),
                            Arc::clone(&shared),
                        )?;
                        SessionThread::Dxgi(handle)
                    }
                }
            }
            Err(reason) => {
                tracing::warn!(
                    target: "dive_capture",
                    attempted = "wgc",
                    fallback = "dxgi_duplication",
                    reason = %reason,
                    "WGC unavailable; falling back to DXGI Desktop Duplication"
                );
                selection = BackendSelection {
                    active: CaptureBackendKind::DxgiDuplication,
                    fallback_reason: Some(reason),
                };
                let handle = spawn_dxgi_thread(
                    monitor,
                    bounds,
                    options,
                    Arc::clone(&handler),
                    Arc::clone(&shared),
                )?;
                SessionThread::Dxgi(handle)
            }
        };

        Ok(Self {
            selection,
            shared,
            thread: Some(thread),
        })
    }

    /// Backend actually in use for this session.
    pub fn backend(&self) -> &BackendSelection {
        &self.selection
    }

    /// Request graceful shutdown and wait for the capture thread to finish.
    pub fn stop(mut self) -> Result<(), CaptureError> {
        self.stop_inner()
    }

    /// Wait for the session to finish on its own (for example after `max_frames`
    /// events were delivered).
    ///
    /// If `max_frames` is `None` and no error occurs, this blocks until
    /// [`stop`](Self::stop) would be needed from another task or the monitor is
    /// closed.
    pub fn wait(mut self) -> Result<(), CaptureError> {
        if let Some(thread) = self.thread.take() {
            match thread {
                SessionThread::Wgc(control) => {
                    if let Err(error) = control.wait() {
                        store_session_error(
                            &self.shared,
                            CaptureError::Platform(format!("WGC capture thread failed: {error}")),
                        );
                    }
                }
                SessionThread::Dxgi(handle) => {
                    if handle.join().is_err() {
                        store_session_error(
                            &self.shared,
                            CaptureError::Platform("DXGI capture thread panicked".to_owned()),
                        );
                    }
                }
            }
        }
        self.take_session_error()
    }

    fn take_session_error(&self) -> Result<(), CaptureError> {
        let error = self
            .shared
            .error
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn stop_inner(&mut self) -> Result<(), CaptureError> {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            match thread {
                SessionThread::Wgc(control) => {
                    let finished = control.is_finished();
                    let result = if finished {
                        control.wait().map_err(|error| error.to_string())
                    } else {
                        control.stop().map_err(|error| error.to_string())
                    };
                    if let Err(message) = result {
                        store_session_error(
                            &self.shared,
                            CaptureError::Platform(format!(
                                "failed to stop WGC capture thread: {message}"
                            )),
                        );
                    }
                }
                SessionThread::Dxgi(handle) => {
                    if handle.join().is_err() {
                        store_session_error(
                            &self.shared,
                            CaptureError::Platform("DXGI capture thread panicked".to_owned()),
                        );
                    }
                }
            }
        }

        self.take_session_error()
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        drop(self.stop_inner());
    }
}

fn spawn_dxgi_thread(
    monitor: Monitor,
    bounds: MonitorBounds,
    options: CaptureStreamOptions,
    handler: SharedHandler,
    shared: Arc<SessionShared>,
) -> Result<JoinHandle<()>, CaptureError> {
    let (startup_tx, startup_rx) = mpsc::channel::<Result<(), CaptureError>>();
    let handle = thread::Builder::new()
        .name("dive-capture-dxgi".to_owned())
        .spawn(move || {
            run_dxgi_stream(monitor, bounds, options, handler, shared, startup_tx);
        })
        .map_err(|error| {
            CaptureError::Initialization(format!("failed to spawn DXGI capture thread: {error}"))
        })?;

    match startup_rx.recv() {
        Ok(Ok(())) => Ok(handle),
        Ok(Err(error)) => {
            drop(handle.join());
            Err(error)
        }
        Err(_) => {
            drop(handle.join());
            Err(CaptureError::Initialization(
                "DXGI capture thread ended during startup".to_owned(),
            ))
        }
    }
}

fn run_dxgi_stream(
    monitor: Monitor,
    bounds: MonitorBounds,
    options: CaptureStreamOptions,
    handler: SharedHandler,
    shared: Arc<SessionShared>,
    startup_tx: mpsc::Sender<Result<(), CaptureError>>,
) {
    let mut duplication =
        match DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Bgra8]) {
            Ok(duplication) => {
                drop(startup_tx.send(Ok(())));
                duplication
            }
            Err(error) => {
                drop(startup_tx.send(Err(map_dxgi_init_error(error))));
                return;
            }
        };

    let backend = CaptureBackendKind::DxgiDuplication;
    let poll_timeout_ms = options.poll_timeout_ms.max(1);
    let mut delivery = DeliveryState::new();
    let mut cached: Option<RawFrame> = None;
    let mut staging: Option<StagingTexture> = None;
    let mut started_at = Instant::now();

    while !shared.stop.load(Ordering::SeqCst) {
        if delivery.max_reached(&options) {
            break;
        }

        let acquire_started = Instant::now();
        let acquire_result = duplication.acquire_next_frame(poll_timeout_ms);
        let acquire_wait = acquire_started.elapsed();

        match acquire_result {
            Ok(mut frame) => {
                let reuse_buffer = cached
                    .take()
                    .map(|cached_frame| cached_frame.data)
                    .unwrap_or_default();
                match copy_dxgi_frame_with_staging(&mut frame, &mut staging, bounds, reuse_buffer) {
                    Ok((raw, copy_time)) => {
                        cached = Some(raw);
                        started_at = Instant::now();
                        if delivery.should_deliver(&options) {
                            if let Some(cached_frame) = cached.as_ref() {
                                if !dispatch_event(
                                    &handler,
                                    &shared,
                                    CaptureEvent {
                                        backend,
                                        frame: cached_frame,
                                        is_new_frame: true,
                                        acquire_wait,
                                        copy_time,
                                    },
                                ) {
                                    break;
                                }
                            }
                        }
                        if delivery.max_reached(&options) {
                            break;
                        }
                    }
                    Err(error) => {
                        store_session_error(&shared, error);
                        break;
                    }
                }
            }
            Err(DxgiError::Timeout) => {
                if let Some(cached_frame) = cached.as_ref() {
                    if options.emit_cached_on_timeout && delivery.should_deliver(&options) {
                        if !dispatch_event(
                            &handler,
                            &shared,
                            CaptureEvent {
                                backend,
                                frame: cached_frame,
                                is_new_frame: false,
                                acquire_wait,
                                copy_time: Duration::ZERO,
                            },
                        ) {
                            break;
                        }
                        if delivery.max_reached(&options) {
                            break;
                        }
                    }
                } else if started_at.elapsed() >= INITIAL_FRAME_TIMEOUT {
                    store_session_error(
                        &shared,
                        CaptureError::Timeout(format!(
                            "timed out after {} ms waiting for the first DXGI frame",
                            INITIAL_FRAME_TIMEOUT.as_millis()
                        )),
                    );
                    break;
                }
            }
            Err(DxgiError::AccessLost) => {
                cached = None;
                staging = None;
                let mut reconnected = None;
                let mut last_error: Option<String> = None;
                for attempt in 1..=MAX_DXGI_RECONNECT_ATTEMPTS {
                    if shared.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(u64::from(attempt) * 25));
                    match DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Bgra8])
                    {
                        Ok(new_duplication) => {
                            reconnected = Some(new_duplication);
                            break;
                        }
                        Err(error) => {
                            last_error = Some(error.to_string());
                        }
                    }
                }
                match reconnected {
                    Some(new_duplication) => {
                        duplication = new_duplication;
                        started_at = Instant::now();
                        tracing::warn!(
                            target: "dive_capture",
                            "DXGI duplication access lost; recreated duplication session"
                        );
                    }
                    None => {
                        if !shared.stop.load(Ordering::SeqCst) {
                            let detail = last_error
                                .unwrap_or_else(|| "reconnect attempts exhausted".to_owned());
                            store_session_error(
                                &shared,
                                CaptureError::AccessLost(format!(
                                    "DXGI duplication access lost; reconnect failed: {detail}"
                                )),
                            );
                        }
                        break;
                    }
                }
            }
            Err(error) => {
                store_session_error(&shared, map_dxgi_error(error));
                break;
            }
        }
    }
}

fn dispatch_event(
    handler: &SharedHandler,
    shared: &SessionShared,
    event: CaptureEvent<'_>,
) -> bool {
    match handler.lock() {
        Ok(mut guard) => {
            guard.on_capture_event(event);
            true
        }
        Err(_) => {
            store_session_error(
                shared,
                CaptureError::Platform("capture handler lock poisoned".to_owned()),
            );
            false
        }
    }
}

/// One-shot and backend-inspecting frame source for Windows.
pub struct WindowsFrameSource {
    selection: Option<BackendSelection>,
}

impl WindowsFrameSource {
    /// Create a new Windows frame source.
    pub fn new() -> Self {
        drop(try_enable_per_monitor_v2_dpi());
        Self { selection: None }
    }

    /// The backend used by the most recent capture attempt, if any.
    pub fn last_backend(&self) -> Option<&BackendSelection> {
        self.selection.as_ref()
    }

    fn select_or_probe(&mut self, monitor: Monitor) -> CaptureBackendKind {
        if let Some(selection) = self.selection.as_ref() {
            return selection.active;
        }
        match probe_wgc_access(monitor) {
            Ok(()) => CaptureBackendKind::Wgc,
            Err(reason) => {
                tracing::warn!(
                    target: "dive_capture",
                    attempted = "wgc",
                    fallback = "dxgi_duplication",
                    reason = %reason,
                    "WGC unavailable; falling back to DXGI Desktop Duplication"
                );
                self.selection = Some(BackendSelection {
                    active: CaptureBackendKind::DxgiDuplication,
                    fallback_reason: Some(reason),
                });
                CaptureBackendKind::DxgiDuplication
            }
        }
    }
}

impl Default for WindowsFrameSource {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSource for WindowsFrameSource {
    fn list_monitors(&self) -> Result<Vec<MonitorBounds>, CaptureError> {
        drop(try_enable_per_monitor_v2_dpi());
        enumerate_monitor_bounds()
    }

    fn capture_frame(&mut self, monitor_index: usize) -> Result<CapturedFrame, CaptureError> {
        drop(try_enable_per_monitor_v2_dpi());
        let located = locate_monitor(monitor_index)?;
        let monitor = Monitor::from_raw_hmonitor(located.raw);
        let bounds = located.bounds;
        let backend = self.select_or_probe(monitor);

        match backend {
            CaptureBackendKind::Wgc => match capture_frame_wgc(monitor, bounds, ONE_SHOT_TIMEOUT) {
                Ok(frame) => {
                    if self.selection.is_none() {
                        self.selection = Some(BackendSelection {
                            active: CaptureBackendKind::Wgc,
                            fallback_reason: None,
                        });
                    }
                    Ok(frame)
                }
                Err(error) if matches!(error, CaptureError::Initialization(_)) => {
                    let reason = format!("WGC capture start failed: {error}");
                    tracing::warn!(
                        target: "dive_capture",
                        attempted = "wgc",
                        fallback = "dxgi_duplication",
                        reason = %reason,
                        "WGC unavailable; falling back to DXGI Desktop Duplication"
                    );
                    self.selection = Some(BackendSelection {
                        active: CaptureBackendKind::DxgiDuplication,
                        fallback_reason: Some(reason),
                    });
                    capture_frame_dxgi(monitor, bounds, ONE_SHOT_TIMEOUT)
                }
                Err(error) => Err(error),
            },
            CaptureBackendKind::DxgiDuplication => {
                capture_frame_dxgi(monitor, bounds, ONE_SHOT_TIMEOUT)
            }
        }
    }
}
