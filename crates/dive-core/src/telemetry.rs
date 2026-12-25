//! Correlation IDs, bounded non-blocking file writers and JSONL telemetry.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::error::CoreError;
use crate::metrics::{MetricsRegistry, MetricsSnapshot};
use crate::secret::LogRedactor;

/// Identifier for one runtime session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    /// Generate a process-unique session id.
    pub fn generate() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let sequence = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        Self(format!(
            "sess-{unix_secs}-{}-{sequence}",
            std::process::id()
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Monotonic per-session turn id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct TurnId(pub u64);

impl std::fmt::Display for TurnId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Lock-free generator for sequential turn ids starting at 1.
#[derive(Debug, Default)]
pub struct TurnIdGenerator {
    next: AtomicU64,
}

impl TurnIdGenerator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_id(&self) -> TurnId {
        TurnId(self.next.fetch_add(1, Ordering::Relaxed) + 1)
    }
}

/// Current UNIX epoch milliseconds.
pub fn now_epoch_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

pub(crate) const FILE_QUEUE_CAPACITY: usize = 4096;
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    Log,
    Metrics,
    Wire,
}

impl FileKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Log => "clawerdive-",
            Self::Metrics => "metrics-",
            Self::Wire => "wire-",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Log => ".log",
            Self::Metrics | Self::Wire => ".jsonl",
        }
    }

    fn filename(self, date: &str) -> String {
        format!("{}{date}{}", self.prefix(), self.suffix())
    }
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year + i64::from(month <= 2);
    (year as i32, month as u32, day as u32)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = (year - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

pub(crate) fn utc_date_string(unix_secs: u64) -> String {
    let (year, month, day) = civil_from_days((unix_secs / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02}")
}

fn parse_date_days(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let year = parts.next()?.parse::<i64>().ok()?;
    let month = parts.next()?.parse::<u32>().ok()?;
    let day = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

fn cleanup_old_files(dir: &Path, kind: FileKind, retention_days: u32) {
    let today = (unix_secs_now() / 86_400) as i64;
    let cutoff = today - i64::from(retention_days.max(1)) + 1;
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(date) = name
            .strip_prefix(kind.prefix())
            .and_then(|rest| rest.strip_suffix(kind.suffix()))
        else {
            continue;
        };
        if let Some(days) = parse_date_days(date) {
            if days < cutoff {
                let _ = fs::remove_file(path);
            }
        }
    }
}

enum FileMsg {
    Line(String),
    Flush(SyncSender<()>),
    Shutdown(SyncSender<()>),
}

/// Cloneable non-blocking bounded sink shared with hot-path/tracing writers.
#[derive(Clone)]
pub(crate) struct NonBlockingFileSink {
    tx: Arc<Mutex<SyncSender<FileMsg>>>,
    dropped: Arc<AtomicU64>,
}

impl NonBlockingFileSink {
    pub(crate) fn try_send(&self, line: String) -> bool {
        let Ok(guard) = self.tx.lock() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        match guard.try_send(FileMsg::Line(line)) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub(crate) fn flush(&self) -> bool {
        let (ack_tx, ack_rx) = sync_channel(0);
        {
            let Ok(guard) = self.tx.lock() else {
                return false;
            };
            if guard.send(FileMsg::Flush(ack_tx)).is_err() {
                return false;
            }
        }
        ack_rx.recv_timeout(FLUSH_TIMEOUT).is_ok()
    }

    pub(crate) fn dropped_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.dropped)
    }

    pub(crate) fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

pub(crate) struct FileWorker {
    tx: Arc<Mutex<SyncSender<FileMsg>>>,
    handle: Option<JoinHandle<()>>,
}

impl FileWorker {
    pub(crate) fn shutdown(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let (ack_tx, ack_rx) = sync_channel(0);
        let sent = match self.tx.lock() {
            Ok(guard) => guard.send(FileMsg::Shutdown(ack_tx)).is_ok(),
            Err(_) => false,
        };
        if sent {
            let _ = ack_rx.recv_timeout(FLUSH_TIMEOUT);
        }
        let _ = handle.join();
    }
}

impl Drop for FileWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn open_dated_file(
    dir: &Path,
    kind: FileKind,
    date: &str,
) -> Result<(PathBuf, BufWriter<File>), CoreError> {
    let path = dir.join(kind.filename(date));
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| {
            CoreError::LoggingInit(format!("failed to open `{}`: {error}", path.display()))
        })?;
    Ok((path, BufWriter::new(file)))
}

pub(crate) fn open_file_sink(
    dir: &Path,
    kind: FileKind,
    retention_days: u32,
    redactor: LogRedactor,
    dropped: Arc<AtomicU64>,
) -> Result<(NonBlockingFileSink, FileWorker, PathBuf), CoreError> {
    fs::create_dir_all(dir).map_err(|error| {
        CoreError::LoggingInit(format!(
            "failed to create log directory `{}`: {error}",
            dir.display()
        ))
    })?;
    cleanup_old_files(dir, kind, retention_days);
    let current_date = utc_date_string(unix_secs_now());
    let (initial_path, initial_file) = open_dated_file(dir, kind, &current_date)?;
    let (tx, rx): (SyncSender<FileMsg>, Receiver<FileMsg>) = sync_channel(FILE_QUEUE_CAPACITY);
    let tx = Arc::new(Mutex::new(tx));
    let dir_owned = dir.to_path_buf();
    let tx_worker = Arc::clone(&tx);
    let handle = std::thread::Builder::new()
        .name(format!("clawerdive-{:?}-writer", kind))
        .spawn(move || file_worker_loop(rx, dir_owned, kind, redactor, current_date, initial_file))
        .map_err(|error| {
            CoreError::LoggingInit(format!("failed to spawn file writer thread: {error}"))
        })?;
    let sink = NonBlockingFileSink {
        tx: Arc::clone(&tx_worker),
        dropped,
    };
    let worker = FileWorker {
        tx,
        handle: Some(handle),
    };
    Ok((sink, worker, initial_path))
}

fn file_worker_loop(
    rx: Receiver<FileMsg>,
    dir: PathBuf,
    kind: FileKind,
    redactor: LogRedactor,
    mut current_date: String,
    initial_file: BufWriter<File>,
) {
    let mut file = initial_file;
    while let Ok(message) = rx.recv() {
        match message {
            FileMsg::Line(line) => {
                let now_date = utc_date_string(unix_secs_now());
                if now_date != current_date {
                    let _ = file.flush();
                    if let Ok((_, next_file)) = open_dated_file(&dir, kind, &now_date) {
                        file = next_file;
                        current_date = now_date;
                    }
                }
                let sanitized = redactor.redact(&line);
                if file.write_all(sanitized.as_bytes()).is_err() || file.flush().is_err() {
                    let _ = std::io::stderr().write_all(b"[logging] file write failed\n");
                }
            }
            FileMsg::Flush(ack) => {
                let _ = file.flush();
                let _ = ack.send(());
            }
            FileMsg::Shutdown(ack) => {
                let _ = file.flush();
                let _ = ack.send(());
                break;
            }
        }
    }
    let _ = file.flush();
}

fn sanitize_string(value: &str, key: Option<&str>, redactor: &LogRedactor) -> String {
    if let Some(key) = key {
        let lower = key.to_ascii_lowercase();
        if matches!(lower.as_str(), "api_key" | "authorization" | "workspace_id") {
            return "[REDACTED]".to_owned();
        }
        if matches!(
            lower.as_str(),
            "image" | "audio" | "image_url" | "screenshot"
        ) && (value.len() > 32 || value.starts_with("data:"))
        {
            return "[omitted-media]".to_owned();
        }
    }
    if value.contains("data:image/") || value.contains("data:audio/") {
        return "[omitted-media]".to_owned();
    }
    if value.len() > 256 && value.is_ascii() && !value.chars().any(char::is_whitespace) {
        return "[omitted-media]".to_owned();
    }
    redactor.redact(value)
}

/// Recursively redact secrets and omit media/base64 from wire payloads.
pub fn sanitize_wire_value(value: &Value, redactor: &LogRedactor) -> Value {
    match value {
        Value::Object(map) => {
            let mut output = Map::new();
            for (key, item) in map {
                let sanitized = match item {
                    Value::String(text) => {
                        Value::String(sanitize_string(text, Some(key), redactor))
                    }
                    other => sanitize_wire_value(other, redactor),
                };
                output.insert(key.clone(), sanitized);
            }
            Value::Object(output)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_wire_value(item, redactor))
                .collect(),
        ),
        Value::String(text) => Value::String(sanitize_string(text, None, redactor)),
        other => other.clone(),
    }
}

/// Bounded JSONL metrics / wire trace writer.
pub struct TelemetryWriter {
    metrics_sink: Option<NonBlockingFileSink>,
    metrics_worker: Mutex<Option<FileWorker>>,
    wire_sink: Option<NonBlockingFileSink>,
    wire_worker: Mutex<Option<FileWorker>>,
    metrics_path: Option<PathBuf>,
    wire_path: Option<PathBuf>,
    redactor: LogRedactor,
    session_id: Mutex<Option<SessionId>>,
}

impl TelemetryWriter {
    /// Open metrics/wire JSONL sinks according to logging configuration.
    pub fn open(
        config: &crate::config::LoggingConfig,
        secrets: &[String],
        metrics: Arc<MetricsRegistry>,
    ) -> Result<Self, CoreError> {
        let redactor = LogRedactor::new(secrets.to_vec());
        let dir = Path::new(&config.dir);
        let (metrics_sink, metrics_worker, metrics_path) = if config.enable_metrics_jsonl {
            let (sink, worker, path) = open_file_sink(
                dir,
                FileKind::Metrics,
                config.retention_days,
                redactor.clone(),
                metrics.dropped_metric_counter(),
            )?;
            (Some(sink), Some(worker), Some(path))
        } else {
            (None, None, None)
        };
        let (wire_sink, wire_worker, wire_path) = if config.trace_wire {
            let (sink, worker, path) = open_file_sink(
                dir,
                FileKind::Wire,
                config.retention_days,
                redactor.clone(),
                metrics.dropped_wire_counter(),
            )?;
            (Some(sink), Some(worker), Some(path))
        } else {
            (None, None, None)
        };
        Ok(Self {
            metrics_sink,
            metrics_worker: Mutex::new(metrics_worker),
            wire_sink,
            wire_worker: Mutex::new(wire_worker),
            metrics_path,
            wire_path,
            redactor,
            session_id: Mutex::new(None),
        })
    }

    pub fn set_session_id(&self, session_id: SessionId) {
        if let Ok(mut slot) = self.session_id.lock() {
            *slot = Some(session_id);
        }
    }

    fn session_string(&self) -> String {
        self.session_id
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|id| id.to_string()))
            .unwrap_or_else(|| "unknown".to_owned())
    }

    pub fn metrics_path(&self) -> Option<&Path> {
        self.metrics_path.as_deref()
    }

    pub fn wire_path(&self) -> Option<&Path> {
        self.wire_path.as_deref()
    }

    pub fn has_wire_sink(&self) -> bool {
        self.wire_sink.is_some()
    }

    fn write_event(&self, mut event: Value) {
        let Some(sink) = &self.metrics_sink else {
            return;
        };
        if let Some(object) = event.as_object_mut() {
            object.insert("ts_ms".to_owned(), json!(now_epoch_ms()));
        }
        if let Ok(serialized) = serde_json::to_string(&event) {
            let _ = sink.try_send(format!("{serialized}\n"));
        }
    }

    pub fn write_wire(&self, direction: &str, value: &Value) {
        let Some(sink) = &self.wire_sink else {
            return;
        };
        let sanitized = sanitize_wire_value(value, &self.redactor);
        let event = json!({
            "ts_ms": now_epoch_ms(),
            "event": "wire",
            "session_id": self.session_string(),
            "direction": direction,
            "payload": sanitized,
        });
        if let Ok(serialized) = serde_json::to_string(&event) {
            let _ = sink.try_send(format!("{serialized}\n"));
        }
    }

    pub fn write_session_start(
        &self,
        session_id: &SessionId,
        provider: &str,
        model: &str,
        mode: &str,
    ) {
        self.write_event(json!({
            "event": "session_start",
            "session_id": session_id.as_str(),
            "provider": provider,
            "model": model,
            "mode": mode,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_llm_call(
        &self,
        session_id: &SessionId,
        turn_id: TurnId,
        response_id: Option<&str>,
        model: &str,
        request_ms: u64,
        ttft_ms: Option<u64>,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        total_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        error_code: Option<&str>,
    ) {
        self.write_event(json!({
            "event": "llm_call",
            "session_id": session_id.as_str(),
            "turn_id": turn_id.0,
            "response_id": response_id,
            "model": model,
            "request_ms": request_ms,
            "ttft_ms": ttft_ms,
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": total_tokens,
            "cached_tokens": cached_tokens,
            "error_code": error_code,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_tool_exec(
        &self,
        session_id: &SessionId,
        turn_id: TurnId,
        action_id: Option<u64>,
        tool_name: &str,
        call_id: &str,
        success: bool,
        elapsed_ms: u64,
        error_code: Option<&str>,
        localization_source: Option<&str>,
    ) {
        self.write_event(json!({
            "event": "tool_exec",
            "session_id": session_id.as_str(),
            "turn_id": turn_id.0,
            "action_id": action_id,
            "tool_name": tool_name,
            "call_id": call_id,
            "success": success,
            "elapsed_ms": elapsed_ms,
            "error_code": error_code,
            "localization_source": localization_source,
        }));
    }

    pub fn write_safety_decision(
        &self,
        session_id: &SessionId,
        turn_id: TurnId,
        tool_name: &str,
        risk_level: &str,
        decision: &str,
    ) {
        self.write_event(json!({
            "event": "safety_decision",
            "session_id": session_id.as_str(),
            "turn_id": turn_id.0,
            "tool_name": tool_name,
            "risk_level": risk_level,
            "decision": decision,
        }));
    }

    pub fn write_kill_switch_abort(
        &self,
        session_id: &SessionId,
        turn_id: Option<TurnId>,
        source: &str,
        reason: &str,
        latency_ms: Option<u64>,
    ) {
        self.write_event(json!({
            "event": "kill_switch_abort",
            "session_id": session_id.as_str(),
            "turn_id": turn_id.map(|id| id.0),
            "source": source,
            "reason": reason,
            "latency_ms": latency_ms,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_turn_summary(
        &self,
        session_id: &SessionId,
        turn_id: TurnId,
        elapsed_ms: u64,
        tool_rounds: u64,
        ttft_ms: Option<u64>,
        request_ms: u64,
        total_tokens: Option<u64>,
        error: Option<&str>,
    ) {
        self.write_event(json!({
            "event": "turn_summary",
            "session_id": session_id.as_str(),
            "turn_id": turn_id.0,
            "elapsed_ms": elapsed_ms,
            "tool_rounds": tool_rounds,
            "ttft_ms": ttft_ms,
            "request_ms": request_ms,
            "total_tokens": total_tokens,
            "error": error,
        }));
    }

    pub fn write_session_summary(
        &self,
        session_id: &SessionId,
        elapsed_ms: u64,
        snapshot: &MetricsSnapshot,
    ) {
        self.write_event(json!({
            "event": "session_summary",
            "session_id": session_id.as_str(),
            "elapsed_ms": elapsed_ms,
            "turns_total": snapshot.session.turns_total,
            "tool_calls_total": snapshot.provider.tool_calls_total,
            "requests_total": snapshot.provider.requests_total,
            "total_tokens": snapshot.provider.total_tokens,
            "abort_count": snapshot.safety.abort_mouse + snapshot.safety.abort_double_esc + snapshot.safety.abort_command,
            "snapshot": snapshot,
        }));
    }

    pub fn flush(&self) {
        if let Some(sink) = &self.metrics_sink {
            let _ = sink.flush();
        }
        if let Some(sink) = &self.wire_sink {
            let _ = sink.flush();
        }
    }

    pub fn shutdown(&self) {
        self.flush();
        if let Ok(mut guard) = self.metrics_worker.lock() {
            if let Some(mut worker) = guard.take() {
                worker.shutdown();
            }
        }
        if let Ok(mut guard) = self.wire_worker.lock() {
            if let Some(mut worker) = guard.take() {
                worker.shutdown();
            }
        }
    }
}

impl Drop for TelemetryWriter {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.metrics_worker.lock() {
            if let Some(mut worker) = guard.take() {
                worker.shutdown();
            }
        }
        if let Ok(mut guard) = self.wire_worker.lock() {
            if let Some(mut worker) = guard.take() {
                worker.shutdown();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clawerdive-{tag}-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn session_and_turn_ids_are_unique_and_monotonic() {
        let a = SessionId::generate();
        let b = SessionId::generate();
        assert!(a.as_str().starts_with("sess-"));
        assert_ne!(a, b);
        let generator = TurnIdGenerator::new();
        assert_eq!(generator.next_id(), TurnId(1));
        assert_eq!(generator.next_id(), TurnId(2));
        assert!(utc_date_string(0).starts_with("1970-01-01"));
    }

    #[test]
    fn rolling_file_sink_redacts_and_cleans_expired_matching_files_only() {
        let dir = temp_dir("rolling");
        let old_log = dir.join("clawerdive-2020-01-01.log");
        let old_metrics = dir.join("metrics-2020-01-01.jsonl");
        let unrelated = dir.join("keep.txt");
        let invalid = dir.join("clawerdive-notadate.log");
        fs::write(&old_log, "old").expect("write old log");
        fs::write(&old_metrics, "{}").expect("write old metrics");
        fs::write(&unrelated, "keep").expect("write unrelated");
        fs::write(&invalid, "invalid").expect("write invalid");

        let dropped = Arc::new(AtomicU64::new(0));
        let redactor = LogRedactor::new(vec!["secret-abc".to_owned()]);
        let (sink, mut worker, log_path) =
            open_file_sink(&dir, FileKind::Log, 7, redactor, Arc::clone(&dropped))
                .expect("open log sink");
        assert!(log_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("clawerdive-") && name.ends_with(".log")));
        assert!(!old_log.exists());
        assert!(old_metrics.exists());
        assert!(unrelated.exists());
        assert!(invalid.exists());

        assert!(sink.try_send("hello secret-abc Bearer token123\n".to_owned()));
        assert!(sink.try_send("line2\n".to_owned()));
        assert!(sink.flush());
        worker.shutdown();
        let contents = fs::read_to_string(&log_path).expect("read log file");
        assert!(contents.contains("line2"));
        assert!(!contents.contains("secret-abc"));
        assert!(!contents.contains("token123"));
        assert!(contents.contains("[REDACTED]"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounded_sink_drops_without_blocking_when_queue_is_full() {
        let (tx, _rx) = sync_channel::<FileMsg>(1);
        let sink = NonBlockingFileSink {
            tx: Arc::new(Mutex::new(tx)),
            dropped: Arc::new(AtomicU64::new(0)),
        };
        assert!(sink.try_send("first\n".to_owned()));
        let started = Instant::now();
        assert!(!sink.try_send("second\n".to_owned()));
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(sink.dropped_count(), 1);
    }

    #[test]
    fn wire_sanitizer_removes_secrets_and_media_base64() {
        let redactor = LogRedactor::new(vec!["sk-secret".to_owned()]);
        let value = json!({
            "api_key": "plain-key",
            "authorization": "Bearer xyz",
            "messages": [{"content": [
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AAAA"}},
                {"type": "text", "text": "key=sk-secret"}
            ]}],
            "image": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"
        });
        let sanitized = sanitize_wire_value(&value, &redactor).to_string();
        assert!(!sanitized.contains("plain-key"));
        assert!(!sanitized.contains("Bearer xyz"));
        assert!(!sanitized.contains("data:image/jpeg"));
        assert!(!sanitized.contains("BBBBBBBB"));
        assert!(sanitized.contains("[omitted-media]"));
        assert!(sanitized.contains("[REDACTED]"));
    }
    #[test]
    fn telemetry_queue_drop_is_counted_once_by_shared_metrics_counter() {
        let metrics = Arc::new(MetricsRegistry::new());
        let (tx, _rx) = sync_channel::<FileMsg>(0);
        let (wtx, _wrx) = sync_channel::<FileMsg>(0);
        let writer = TelemetryWriter {
            metrics_sink: Some(NonBlockingFileSink {
                tx: Arc::new(Mutex::new(tx)),
                dropped: metrics.dropped_metric_counter(),
            }),
            metrics_worker: Mutex::new(None),
            wire_sink: Some(NonBlockingFileSink {
                tx: Arc::new(Mutex::new(wtx)),
                dropped: metrics.dropped_wire_counter(),
            }),
            wire_worker: Mutex::new(None),
            metrics_path: None,
            wire_path: None,
            redactor: LogRedactor::default(),
            session_id: Mutex::new(Some(SessionId::generate())),
        };
        writer.write_session_start(&SessionId::generate(), "mock", "model", "drive");
        assert_eq!(metrics.snapshot().observability.dropped_metric_events, 1);
        writer.write_wire("request", &json!({"message": "hello"}));
        assert_eq!(metrics.snapshot().observability.dropped_wire_events, 1);
    }
}
