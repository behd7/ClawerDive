//! In-memory bounded metrics aggregation and snapshot reporting.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::state::SessionState;

const LATENCY_CAPACITY: usize = 512;

/// Fixed-capacity lock-free latency ring.
#[derive(Debug)]
pub struct LatencyWindow {
    slots: Box<[AtomicU64]>,
    count: AtomicU64,
}

impl Default for LatencyWindow {
    fn default() -> Self {
        Self {
            slots: (0..LATENCY_CAPACITY)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            count: AtomicU64::new(0),
        }
    }
}

impl LatencyWindow {
    pub fn record(&self, value: u64) {
        let index = (self.count.fetch_add(1, Ordering::Relaxed) as usize) % LATENCY_CAPACITY;
        if let Some(slot) = self.slots.get(index) {
            slot.store(value, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> LatencyStats {
        let count = self.count.load(Ordering::Relaxed);
        let len = usize::try_from(count.min(LATENCY_CAPACITY as u64)).unwrap_or(0);
        let mut values: Vec<u64> = self
            .slots
            .iter()
            .take(len)
            .map(|slot| slot.load(Ordering::Relaxed))
            .collect();
        if values.is_empty() {
            return LatencyStats::default();
        }
        values.sort_unstable();
        let sum: u128 = values.iter().map(|value| u128::from(*value)).sum();
        let len_u128 = u128::try_from(values.len()).unwrap_or(1);
        let p50 = percentile(&values, 50);
        let p95 = percentile(&values, 95);
        let max = values.last().copied().unwrap_or(0) as f64;
        LatencyStats {
            count,
            avg: (sum as f64) / (len_u128 as f64),
            p50,
            p95,
            max,
        }
    }
}

fn percentile(sorted: &[u64], p: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index] as f64
}

/// Aggregated quantile summary for one latency window.
#[derive(Debug, Clone, Copy, Default, Serialize, PartialEq)]
pub struct LatencyStats {
    pub count: u64,
    pub avg: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
}

/// Localization method that produced a target point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalizationSource {
    UiaExact,
    UiaContains,
    ApproxXyFallback,
    TargetNotFound,
    GroundingL2,
    OcrL15,
}

impl LocalizationSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UiaExact => "uia_exact",
            Self::UiaContains => "uia_contains",
            Self::ApproxXyFallback => "approx_xy_fallback",
            Self::TargetNotFound => "target_not_found",
            Self::GroundingL2 => "grounding_l2",
            Self::OcrL15 => "ocr_l15",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct CaptureMetricsSnapshot {
    pub backend: Option<String>,
    pub fallback_reason: Option<String>,
    pub access_lost_count: u64,
    pub captured_frames: u64,
    pub encoded_frames: u64,
    pub pushed_frames: u64,
    pub dropped_frames: u64,
    pub force_encode_count: u64,
    pub total_jpeg_bytes: u64,
    pub resize_us: LatencyStats,
    pub encode_us: LatencyStats,
    pub total_capture_us: LatencyStats,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ProviderMetricsSnapshot {
    pub requests_total: u64,
    pub ttft_ms: LatencyStats,
    pub request_ms: LatencyStats,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: u64,
    pub images_sent: u64,
    pub cancel_count: u64,
    pub tool_calls_total: u64,
    pub max_parallel_tool_calls: u64,
    pub errors_by_code: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct LocalizationUiaMetricsSnapshot {
    pub uia_exact: u64,
    pub uia_contains: u64,
    pub approx_xy_fallback: u64,
    pub target_not_found: u64,
    pub grounding_l2: u64,
    pub ocr_l15: u64,
    pub ocr_calls: u64,
    pub ocr_elapsed_ms: LatencyStats,
    pub uia_calls: u64,
    pub uia_elapsed_ms: LatencyStats,
    pub uia_visited_nodes_total: u64,
    pub uia_truncated_count: u64,
    pub uia_timeout_count: u64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ToolStatsSnapshot {
    pub calls: u64,
    pub successes: u64,
    pub failures: u64,
    pub elapsed_ms: LatencyStats,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ToolMetricsSnapshot {
    pub tools: BTreeMap<String, ToolStatsSnapshot>,
    pub elevation_required_count: u64,
    pub shell_timeout_count: u64,
    pub clipboard_retry_count: u64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SessionMetricsSnapshot {
    pub turns_total: u64,
    pub turn_elapsed_ms: LatencyStats,
    pub state_durations_ms: BTreeMap<String, u64>,
    pub tool_rounds_total: u64,
    pub max_tool_rounds: u64,
    pub ignored_response_ids_hits: u64,
    pub invalid_transitions: u64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct SafetyMetricsSnapshot {
    pub risk_l0: u64,
    pub risk_l1: u64,
    pub risk_l2: u64,
    pub confirm_approved: u64,
    pub confirm_rejected: u64,
    pub abort_mouse: u64,
    pub abort_double_esc: u64,
    pub abort_command: u64,
    pub abort_latency_ms: LatencyStats,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ObservabilityMetricsSnapshot {
    pub dropped_log_events: u64,
    pub dropped_metric_events: u64,
    pub dropped_wire_events: u64,
}

/// Complete immutable snapshot of all observability metrics.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct MetricsSnapshot {
    pub capture: CaptureMetricsSnapshot,
    pub provider: ProviderMetricsSnapshot,
    pub localization_uia: LocalizationUiaMetricsSnapshot,
    pub tool: ToolMetricsSnapshot,
    pub session: SessionMetricsSnapshot,
    pub safety: SafetyMetricsSnapshot,
    pub observability: ObservabilityMetricsSnapshot,
}

impl MetricsSnapshot {
    /// Format a CLI `/stats` dashboard.
    pub fn format_cli_report(&self) -> String {
        let mut lines = Vec::new();
        lines.push("=== ClawerDive /stats 实时监测 ===".to_owned());
        lines.push(format!(
            "[Capture] backend={} fallback={} captured={} encoded={} pushed={} dropped={} forced={} jpeg_bytes={}",
            self.capture.backend.as_deref().unwrap_or("unknown"),
            self.capture.fallback_reason.as_deref().unwrap_or("none"),
            self.capture.captured_frames,
            self.capture.encoded_frames,
            self.capture.pushed_frames,
            self.capture.dropped_frames,
            self.capture.force_encode_count,
            self.capture.total_jpeg_bytes
        ));
        lines.push(format!(
            "  resize_us(avg/p50/p95/max)={:.0}/{:.0}/{:.0}/{:.0} encode_us={:.0}/{:.0}/{:.0}/{:.0} total_us={:.0}/{:.0}/{:.0}/{:.0} access_lost={}",
            self.capture.resize_us.avg, self.capture.resize_us.p50, self.capture.resize_us.p95, self.capture.resize_us.max,
            self.capture.encode_us.avg, self.capture.encode_us.p50, self.capture.encode_us.p95, self.capture.encode_us.max,
            self.capture.total_capture_us.avg, self.capture.total_capture_us.p50, self.capture.total_capture_us.p95, self.capture.total_capture_us.max,
            self.capture.access_lost_count
        ));
        lines.push(format!(
            "[Provider] requests={} ttft_ms(avg/p50/p95/max)={:.0}/{:.0}/{:.0}/{:.0} request_ms={:.0}/{:.0}/{:.0}/{:.0}",
            self.provider.requests_total,
            self.provider.ttft_ms.avg, self.provider.ttft_ms.p50, self.provider.ttft_ms.p95, self.provider.ttft_ms.max,
            self.provider.request_ms.avg, self.provider.request_ms.p50, self.provider.request_ms.p95, self.provider.request_ms.max
        ));
        lines.push(format!(
            "  tokens prompt={} completion={} total={} cached={} images_sent={} cancels={} tool_calls={} max_parallel={} errors={:?}",
            self.provider.prompt_tokens, self.provider.completion_tokens, self.provider.total_tokens,
            self.provider.cached_tokens, self.provider.images_sent, self.provider.cancel_count,
            self.provider.tool_calls_total, self.provider.max_parallel_tool_calls, self.provider.errors_by_code
        ));
        lines.push(format!(
            "[Localization/UIA] exact={} contains={} approx={} not_found={} l2={} ocr_l15={} uia_calls={} uia_ms(avg/p95/max)={:.0}/{:.0}/{:.0} ocr_calls={} ocr_ms(avg/p95/max)={:.0}/{:.0}/{:.0} visited={} truncated={} timeout={}",
            self.localization_uia.uia_exact, self.localization_uia.uia_contains,
            self.localization_uia.approx_xy_fallback, self.localization_uia.target_not_found,
            self.localization_uia.grounding_l2, self.localization_uia.ocr_l15,
            self.localization_uia.uia_calls,
            self.localization_uia.uia_elapsed_ms.avg, self.localization_uia.uia_elapsed_ms.p95,
            self.localization_uia.uia_elapsed_ms.max,
            self.localization_uia.ocr_calls,
            self.localization_uia.ocr_elapsed_ms.avg, self.localization_uia.ocr_elapsed_ms.p95,
            self.localization_uia.ocr_elapsed_ms.max,
            self.localization_uia.uia_visited_nodes_total,
            self.localization_uia.uia_truncated_count, self.localization_uia.uia_timeout_count
        ));
        lines.push(format!(
            "[Tools] calls={} elevation={} shell_timeout={} clipboard_retry={}",
            self.tool
                .tools
                .values()
                .map(|stats| stats.calls)
                .sum::<u64>(),
            self.tool.elevation_required_count,
            self.tool.shell_timeout_count,
            self.tool.clipboard_retry_count
        ));
        for (name, stats) in &self.tool.tools {
            lines.push(format!(
                "  {} calls={} ok={} fail={} elapsed_ms(avg/p95/max)={:.0}/{:.0}/{:.0}",
                name,
                stats.calls,
                stats.successes,
                stats.failures,
                stats.elapsed_ms.avg,
                stats.elapsed_ms.p95,
                stats.elapsed_ms.max
            ));
        }
        lines.push(format!(
            "[Session] turns={} turn_ms(avg/p50/p95/max)={:.0}/{:.0}/{:.0}/{:.0} tool_rounds={} max_tool_rounds={} ignored_ids={} invalid_transitions={}",
            self.session.turns_total,
            self.session.turn_elapsed_ms.avg, self.session.turn_elapsed_ms.p50,
            self.session.turn_elapsed_ms.p95, self.session.turn_elapsed_ms.max,
            self.session.tool_rounds_total, self.session.max_tool_rounds,
            self.session.ignored_response_ids_hits, self.session.invalid_transitions
        ));
        lines.push(format!(
            "  state_durations_ms={:?}",
            self.session.state_durations_ms
        ));
        lines.push(format!(
            "[Safety] risk_l0={} risk_l1={} risk_l2={} confirm_approved={} confirm_rejected={} abort_mouse={} abort_double_esc={} abort_command={} abort_ms(avg/p95/max)={:.0}/{:.0}/{:.0}",
            self.safety.risk_l0, self.safety.risk_l1, self.safety.risk_l2,
            self.safety.confirm_approved, self.safety.confirm_rejected,
            self.safety.abort_mouse, self.safety.abort_double_esc, self.safety.abort_command,
            self.safety.abort_latency_ms.avg, self.safety.abort_latency_ms.p95,
            self.safety.abort_latency_ms.max
        ));
        lines.push(format!(
            "[Health] dropped_log={} dropped_metric={} dropped_wire={}",
            self.observability.dropped_log_events,
            self.observability.dropped_metric_events,
            self.observability.dropped_wire_events
        ));
        lines.join("\n")
    }

    /// Format concise session exit summary.
    pub fn format_exit_summary(&self) -> String {
        format!(
            "Session summary: turns={} requests={} tokens={} (prompt={}, completion={}, cached={}) tool_calls={} aborts={} dropped(log/metric/wire)={}/{}/{}",
            self.session.turns_total,
            self.provider.requests_total,
            self.provider.total_tokens,
            self.provider.prompt_tokens,
            self.provider.completion_tokens,
            self.provider.cached_tokens,
            self.provider.tool_calls_total,
            self.safety.abort_mouse + self.safety.abort_double_esc + self.safety.abort_command,
            self.observability.dropped_log_events,
            self.observability.dropped_metric_events,
            self.observability.dropped_wire_events
        )
    }
}

#[derive(Debug, Default)]
struct ToolInternal {
    calls: u64,
    successes: u64,
    failures: u64,
    elapsed_ms: LatencyWindow,
}

/// Thread-safe metrics collector shared across runtime components.
#[derive(Debug)]
pub struct MetricsRegistry {
    capture_backend: Mutex<Option<String>>,
    capture_fallback: Mutex<Option<String>>,
    access_lost_count: AtomicU64,
    captured_frames: AtomicU64,
    encoded_frames: AtomicU64,
    pushed_frames: AtomicU64,
    dropped_frames: AtomicU64,
    capture_channel_dropped: AtomicU64,
    force_encode_count: AtomicU64,
    total_jpeg_bytes: AtomicU64,
    resize_us: LatencyWindow,
    encode_us: LatencyWindow,
    total_capture_us: LatencyWindow,

    requests_total: AtomicU64,
    ttft_ms: LatencyWindow,
    request_ms: LatencyWindow,
    prompt_tokens: AtomicU64,
    completion_tokens: AtomicU64,
    total_tokens: AtomicU64,
    cached_tokens: AtomicU64,
    images_sent: AtomicU64,
    cancel_count: AtomicU64,
    tool_calls_total: AtomicU64,
    max_parallel_tool_calls: AtomicU64,
    errors_by_code: Mutex<BTreeMap<String, u64>>,

    uia_exact: AtomicU64,
    uia_contains: AtomicU64,
    approx_xy_fallback: AtomicU64,
    target_not_found: AtomicU64,
    grounding_l2: AtomicU64,
    ocr_l15: AtomicU64,
    ocr_calls: AtomicU64,
    ocr_elapsed_ms: LatencyWindow,
    uia_calls: AtomicU64,
    uia_elapsed_ms: LatencyWindow,
    uia_visited_nodes_total: AtomicU64,
    uia_truncated_count: AtomicU64,
    uia_timeout_count: AtomicU64,

    tools: Mutex<BTreeMap<String, ToolInternal>>,
    elevation_required_count: AtomicU64,
    shell_timeout_count: AtomicU64,
    clipboard_retry_count: AtomicU64,

    turns_total: AtomicU64,
    turn_elapsed_ms: LatencyWindow,
    state_durations_ms: Mutex<BTreeMap<String, u64>>,
    tool_rounds_total: AtomicU64,
    max_tool_rounds: AtomicU64,
    ignored_response_ids_hits: AtomicU64,
    invalid_transitions: AtomicU64,

    risk_l0: AtomicU64,
    risk_l1: AtomicU64,
    risk_l2: AtomicU64,
    confirm_approved: AtomicU64,
    confirm_rejected: AtomicU64,
    abort_mouse: AtomicU64,
    abort_double_esc: AtomicU64,
    abort_command: AtomicU64,
    abort_latency_ms: LatencyWindow,

    dropped_log_events: Arc<AtomicU64>,
    dropped_metric_events: Arc<AtomicU64>,
    dropped_wire_events: Arc<AtomicU64>,
}

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self {
            capture_backend: Mutex::new(None),
            capture_fallback: Mutex::new(None),
            access_lost_count: AtomicU64::new(0),
            captured_frames: AtomicU64::new(0),
            encoded_frames: AtomicU64::new(0),
            pushed_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            capture_channel_dropped: AtomicU64::new(0),
            force_encode_count: AtomicU64::new(0),
            total_jpeg_bytes: AtomicU64::new(0),
            resize_us: LatencyWindow::default(),
            encode_us: LatencyWindow::default(),
            total_capture_us: LatencyWindow::default(),
            requests_total: AtomicU64::new(0),
            ttft_ms: LatencyWindow::default(),
            request_ms: LatencyWindow::default(),
            prompt_tokens: AtomicU64::new(0),
            completion_tokens: AtomicU64::new(0),
            total_tokens: AtomicU64::new(0),
            cached_tokens: AtomicU64::new(0),
            images_sent: AtomicU64::new(0),
            cancel_count: AtomicU64::new(0),
            tool_calls_total: AtomicU64::new(0),
            max_parallel_tool_calls: AtomicU64::new(0),
            errors_by_code: Mutex::new(BTreeMap::new()),
            uia_exact: AtomicU64::new(0),
            uia_contains: AtomicU64::new(0),
            approx_xy_fallback: AtomicU64::new(0),
            target_not_found: AtomicU64::new(0),
            grounding_l2: AtomicU64::new(0),
            ocr_l15: AtomicU64::new(0),
            ocr_calls: AtomicU64::new(0),
            ocr_elapsed_ms: LatencyWindow::default(),
            uia_calls: AtomicU64::new(0),
            uia_elapsed_ms: LatencyWindow::default(),
            uia_visited_nodes_total: AtomicU64::new(0),
            uia_truncated_count: AtomicU64::new(0),
            uia_timeout_count: AtomicU64::new(0),
            tools: Mutex::new(BTreeMap::new()),
            elevation_required_count: AtomicU64::new(0),
            shell_timeout_count: AtomicU64::new(0),
            clipboard_retry_count: AtomicU64::new(0),
            turns_total: AtomicU64::new(0),
            turn_elapsed_ms: LatencyWindow::default(),
            state_durations_ms: Mutex::new(BTreeMap::new()),
            tool_rounds_total: AtomicU64::new(0),
            max_tool_rounds: AtomicU64::new(0),
            ignored_response_ids_hits: AtomicU64::new(0),
            invalid_transitions: AtomicU64::new(0),
            risk_l0: AtomicU64::new(0),
            risk_l1: AtomicU64::new(0),
            risk_l2: AtomicU64::new(0),
            confirm_approved: AtomicU64::new(0),
            confirm_rejected: AtomicU64::new(0),
            abort_mouse: AtomicU64::new(0),
            abort_double_esc: AtomicU64::new(0),
            abort_command: AtomicU64::new(0),
            abort_latency_ms: LatencyWindow::default(),
            dropped_log_events: Arc::new(AtomicU64::new(0)),
            dropped_metric_events: Arc::new(AtomicU64::new(0)),
            dropped_wire_events: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn dropped_log_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.dropped_log_events)
    }

    pub fn dropped_metric_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.dropped_metric_events)
    }

    pub fn dropped_wire_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.dropped_wire_events)
    }

    pub fn record_dropped_metric_event(&self) {
        self.dropped_metric_events.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_dropped_wire_event(&self) {
        self.dropped_wire_events.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_capture_backend(&self, backend: &str, fallback_reason: Option<&str>) {
        if let Ok(mut slot) = self.capture_backend.lock() {
            *slot = Some(backend.to_owned());
        }
        if let Ok(mut slot) = self.capture_fallback.lock() {
            *slot = fallback_reason.map(str::to_owned);
        }
    }

    pub fn record_access_lost(&self) {
        self.access_lost_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_capture_raw(&self) {
        self.captured_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_capture_encoded(
        &self,
        resize_us: u64,
        encode_us: u64,
        total_us: u64,
        jpeg_bytes: u64,
        forced: bool,
    ) {
        self.encoded_frames.fetch_add(1, Ordering::Relaxed);
        if forced {
            self.force_encode_count.fetch_add(1, Ordering::Relaxed);
        }
        self.total_jpeg_bytes
            .fetch_add(jpeg_bytes, Ordering::Relaxed);
        self.resize_us.record(resize_us);
        self.encode_us.record(encode_us);
        self.total_capture_us.record(total_us);
    }

    pub fn record_capture_pushed(&self) {
        self.pushed_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_capture_dropped(&self) {
        self.dropped_frames.fetch_add(1, Ordering::Relaxed);
    }

    /// Synchronize the cumulative single-slot channel overwrite drop count.
    pub fn set_capture_channel_dropped(&self, total: u64) {
        self.capture_channel_dropped.store(total, Ordering::Relaxed);
    }

    pub fn record_image_sent(&self) {
        self.images_sent.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_llm_request(&self) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_llm_ttft(&self, ttft_ms: u64) {
        self.ttft_ms.record(ttft_ms);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_llm_complete(
        &self,
        request_ms: u64,
        ttft_ms: Option<u64>,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        total_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        tool_calls: u64,
        max_parallel: u64,
    ) {
        self.request_ms.record(request_ms);
        if let Some(ttft) = ttft_ms {
            self.ttft_ms.record(ttft);
        }
        if let Some(value) = prompt_tokens {
            self.prompt_tokens.fetch_add(value, Ordering::Relaxed);
        }
        if let Some(value) = completion_tokens {
            self.completion_tokens.fetch_add(value, Ordering::Relaxed);
        }
        if let Some(value) = total_tokens {
            self.total_tokens.fetch_add(value, Ordering::Relaxed);
        }
        if let Some(value) = cached_tokens {
            self.cached_tokens.fetch_add(value, Ordering::Relaxed);
        }
        self.tool_calls_total
            .fetch_add(tool_calls, Ordering::Relaxed);
        self.max_parallel_tool_calls
            .fetch_max(max_parallel, Ordering::Relaxed);
    }

    pub fn record_llm_error(&self, code: &str) {
        if let Ok(mut errors) = self.errors_by_code.lock() {
            *errors.entry(code.to_owned()).or_insert(0) += 1;
        }
    }

    pub fn record_cancel(&self) {
        self.cancel_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_uia_call(
        &self,
        elapsed_ms: u64,
        visited_nodes: u64,
        truncated: bool,
        timed_out: bool,
    ) {
        self.uia_calls.fetch_add(1, Ordering::Relaxed);
        self.uia_elapsed_ms.record(elapsed_ms);
        self.uia_visited_nodes_total
            .fetch_add(visited_nodes, Ordering::Relaxed);
        if truncated {
            self.uia_truncated_count.fetch_add(1, Ordering::Relaxed);
        }
        if timed_out {
            self.uia_timeout_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Record one completed OCR recognition call latency (L1.5).
    pub fn record_ocr_call(&self, elapsed_ms: u64) {
        self.ocr_calls.fetch_add(1, Ordering::Relaxed);
        self.ocr_elapsed_ms.record(elapsed_ms);
    }

    pub fn record_localization_source(&self, source: LocalizationSource) {
        match source {
            LocalizationSource::UiaExact => self.uia_exact.fetch_add(1, Ordering::Relaxed),
            LocalizationSource::UiaContains => self.uia_contains.fetch_add(1, Ordering::Relaxed),
            LocalizationSource::ApproxXyFallback => {
                self.approx_xy_fallback.fetch_add(1, Ordering::Relaxed)
            }
            LocalizationSource::TargetNotFound => {
                self.target_not_found.fetch_add(1, Ordering::Relaxed)
            }
            LocalizationSource::GroundingL2 => self.grounding_l2.fetch_add(1, Ordering::Relaxed),
            LocalizationSource::OcrL15 => self.ocr_l15.fetch_add(1, Ordering::Relaxed),
        };
    }

    pub fn record_tool_exec(
        &self,
        tool: &str,
        success: bool,
        elapsed_ms: u64,
        elevation_required: bool,
        shell_timeout: bool,
    ) {
        if let Ok(mut tools) = self.tools.lock() {
            let stats = tools.entry(tool.to_owned()).or_default();
            stats.calls += 1;
            if success {
                stats.successes += 1;
            } else {
                stats.failures += 1;
            }
            stats.elapsed_ms.record(elapsed_ms);
        }
        if elevation_required {
            self.elevation_required_count
                .fetch_add(1, Ordering::Relaxed);
        }
        if shell_timeout {
            self.shell_timeout_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_clipboard_retry_count(&self, count: u64) {
        self.clipboard_retry_count.store(count, Ordering::Relaxed);
    }

    pub fn record_turn(&self, elapsed_ms: u64) {
        self.turns_total.fetch_add(1, Ordering::Relaxed);
        self.turn_elapsed_ms.record(elapsed_ms);
    }

    pub fn record_state_duration(&self, state: SessionState, duration_ms: u64) {
        if let Ok(mut durations) = self.state_durations_ms.lock() {
            *durations.entry(state.as_str().to_owned()).or_insert(0) += duration_ms;
        }
    }

    pub fn record_tool_round(&self) {
        self.tool_rounds_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn update_max_tool_rounds(&self, rounds: u64) {
        self.max_tool_rounds.fetch_max(rounds, Ordering::Relaxed);
    }

    pub fn record_ignored_response_hit(&self) {
        self.ignored_response_ids_hits
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_invalid_transition(&self) {
        self.invalid_transitions.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_safety_risk(&self, level: u8) {
        match level {
            0 => self.risk_l0.fetch_add(1, Ordering::Relaxed),
            1 => self.risk_l1.fetch_add(1, Ordering::Relaxed),
            _ => self.risk_l2.fetch_add(1, Ordering::Relaxed),
        };
    }

    pub fn record_confirmation(&self, approved: bool) {
        if approved {
            self.confirm_approved.fetch_add(1, Ordering::Relaxed);
        } else {
            self.confirm_rejected.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_abort(&self, source: &str, latency_ms: Option<u64>) {
        match source {
            "physical_mouse_move" | "mouse" => self.abort_mouse.fetch_add(1, Ordering::Relaxed),
            "double_esc" => self.abort_double_esc.fetch_add(1, Ordering::Relaxed),
            "user_abort" | "command" | "user_command" => {
                self.abort_command.fetch_add(1, Ordering::Relaxed)
            }
            _ => 0,
        };
        if let Some(latency) = latency_ms {
            self.abort_latency_ms.record(latency);
        }
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let tools = self
            .tools
            .lock()
            .map(|items| {
                items
                    .iter()
                    .map(|(name, stats)| {
                        (
                            name.clone(),
                            ToolStatsSnapshot {
                                calls: stats.calls,
                                successes: stats.successes,
                                failures: stats.failures,
                                elapsed_ms: stats.elapsed_ms.stats(),
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        MetricsSnapshot {
            capture: CaptureMetricsSnapshot {
                backend: self
                    .capture_backend
                    .lock()
                    .ok()
                    .and_then(|slot| slot.clone()),
                fallback_reason: self
                    .capture_fallback
                    .lock()
                    .ok()
                    .and_then(|slot| slot.clone()),
                access_lost_count: self.access_lost_count.load(Ordering::Relaxed),
                captured_frames: self.captured_frames.load(Ordering::Relaxed),
                encoded_frames: self.encoded_frames.load(Ordering::Relaxed),
                pushed_frames: self.pushed_frames.load(Ordering::Relaxed),
                dropped_frames: self
                    .dropped_frames
                    .load(Ordering::Relaxed)
                    .saturating_add(self.capture_channel_dropped.load(Ordering::Relaxed)),
                force_encode_count: self.force_encode_count.load(Ordering::Relaxed),
                total_jpeg_bytes: self.total_jpeg_bytes.load(Ordering::Relaxed),
                resize_us: self.resize_us.stats(),
                encode_us: self.encode_us.stats(),
                total_capture_us: self.total_capture_us.stats(),
            },
            provider: ProviderMetricsSnapshot {
                requests_total: self.requests_total.load(Ordering::Relaxed),
                ttft_ms: self.ttft_ms.stats(),
                request_ms: self.request_ms.stats(),
                prompt_tokens: self.prompt_tokens.load(Ordering::Relaxed),
                completion_tokens: self.completion_tokens.load(Ordering::Relaxed),
                total_tokens: self.total_tokens.load(Ordering::Relaxed),
                cached_tokens: self.cached_tokens.load(Ordering::Relaxed),
                images_sent: self.images_sent.load(Ordering::Relaxed),
                cancel_count: self.cancel_count.load(Ordering::Relaxed),
                tool_calls_total: self.tool_calls_total.load(Ordering::Relaxed),
                max_parallel_tool_calls: self.max_parallel_tool_calls.load(Ordering::Relaxed),
                errors_by_code: self
                    .errors_by_code
                    .lock()
                    .map(|errors| errors.clone())
                    .unwrap_or_default(),
            },
            localization_uia: LocalizationUiaMetricsSnapshot {
                uia_exact: self.uia_exact.load(Ordering::Relaxed),
                uia_contains: self.uia_contains.load(Ordering::Relaxed),
                approx_xy_fallback: self.approx_xy_fallback.load(Ordering::Relaxed),
                target_not_found: self.target_not_found.load(Ordering::Relaxed),
                grounding_l2: self.grounding_l2.load(Ordering::Relaxed),
                ocr_l15: self.ocr_l15.load(Ordering::Relaxed),
                ocr_calls: self.ocr_calls.load(Ordering::Relaxed),
                ocr_elapsed_ms: self.ocr_elapsed_ms.stats(),
                uia_calls: self.uia_calls.load(Ordering::Relaxed),
                uia_elapsed_ms: self.uia_elapsed_ms.stats(),
                uia_visited_nodes_total: self.uia_visited_nodes_total.load(Ordering::Relaxed),
                uia_truncated_count: self.uia_truncated_count.load(Ordering::Relaxed),
                uia_timeout_count: self.uia_timeout_count.load(Ordering::Relaxed),
            },
            tool: ToolMetricsSnapshot {
                tools,
                elevation_required_count: self.elevation_required_count.load(Ordering::Relaxed),
                shell_timeout_count: self.shell_timeout_count.load(Ordering::Relaxed),
                clipboard_retry_count: self.clipboard_retry_count.load(Ordering::Relaxed),
            },
            session: SessionMetricsSnapshot {
                turns_total: self.turns_total.load(Ordering::Relaxed),
                turn_elapsed_ms: self.turn_elapsed_ms.stats(),
                state_durations_ms: self
                    .state_durations_ms
                    .lock()
                    .map(|durations| durations.clone())
                    .unwrap_or_default(),
                tool_rounds_total: self.tool_rounds_total.load(Ordering::Relaxed),
                max_tool_rounds: self.max_tool_rounds.load(Ordering::Relaxed),
                ignored_response_ids_hits: self.ignored_response_ids_hits.load(Ordering::Relaxed),
                invalid_transitions: self.invalid_transitions.load(Ordering::Relaxed),
            },
            safety: SafetyMetricsSnapshot {
                risk_l0: self.risk_l0.load(Ordering::Relaxed),
                risk_l1: self.risk_l1.load(Ordering::Relaxed),
                risk_l2: self.risk_l2.load(Ordering::Relaxed),
                confirm_approved: self.confirm_approved.load(Ordering::Relaxed),
                confirm_rejected: self.confirm_rejected.load(Ordering::Relaxed),
                abort_mouse: self.abort_mouse.load(Ordering::Relaxed),
                abort_double_esc: self.abort_double_esc.load(Ordering::Relaxed),
                abort_command: self.abort_command.load(Ordering::Relaxed),
                abort_latency_ms: self.abort_latency_ms.stats(),
            },
            observability: ObservabilityMetricsSnapshot {
                dropped_log_events: self.dropped_log_events.load(Ordering::Relaxed),
                dropped_metric_events: self.dropped_metric_events.load(Ordering::Relaxed),
                dropped_wire_events: self.dropped_wire_events.load(Ordering::Relaxed),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_percentiles_and_all_metric_families() {
        let registry = MetricsRegistry::new();
        for value in [1_u64, 2, 3, 4, 100] {
            registry.record_capture_encoded(value, value * 2, value * 3, 1000, value == 100);
            registry.record_llm_ttft(value);
            registry.record_abort("double_esc", Some(value));
            registry.record_llm_complete(value, None, Some(10), Some(5), Some(15), Some(2), 2, 2);
        }
        registry.record_capture_raw();
        registry.record_capture_pushed();
        registry.record_capture_dropped();
        registry.set_capture_channel_dropped(2);
        registry.set_capture_backend("wgc", None);
        registry.record_image_sent();
        registry.record_cancel();
        registry.record_llm_error("http_429");
        registry.record_localization_source(LocalizationSource::UiaExact);
        registry.record_localization_source(LocalizationSource::ApproxXyFallback);
        registry.record_uia_call(12, 9, true, false);
        registry.record_tool_exec("desktop_click", true, 15, false, false);
        registry.record_tool_exec("system_shell", false, 20, false, true);
        registry.record_tool_round();
        registry.record_tool_round();
        registry.update_max_tool_rounds(2);
        registry.record_state_duration(SessionState::Thinking, 7);
        registry.record_turn(30);
        registry.record_safety_risk(0);
        registry.record_safety_risk(2);
        registry.record_confirmation(true);
        registry.record_confirmation(false);
        registry.record_abort("physical_mouse_move", Some(3));
        registry.record_abort("user_abort", Some(4));
        registry.record_ignored_response_hit();
        registry.record_invalid_transition();
        registry.record_clipboard_retry_count(2);
        registry.record_dropped_metric_event();
        registry.record_dropped_wire_event();
        registry
            .dropped_log_counter()
            .fetch_add(1, Ordering::Relaxed);

        let snapshot = registry.snapshot();
        assert_eq!(snapshot.capture.resize_us.count, 5);
        assert!((snapshot.capture.resize_us.avg - 22.0).abs() < 0.001);
        assert_eq!(snapshot.capture.resize_us.p50, 3.0);
        assert_eq!(snapshot.capture.resize_us.p95, 100.0);
        assert_eq!(snapshot.capture.resize_us.max, 100.0);
        assert_eq!(snapshot.capture.force_encode_count, 1);
        assert_eq!(snapshot.capture.backend.as_deref(), Some("wgc"));
        assert_eq!(snapshot.capture.dropped_frames, 3);
        assert_eq!(snapshot.provider.requests_total, 0);
        assert_eq!(snapshot.provider.prompt_tokens, 50);
        assert_eq!(snapshot.provider.completion_tokens, 25);
        assert_eq!(snapshot.provider.total_tokens, 75);
        assert_eq!(snapshot.provider.cached_tokens, 10);
        assert_eq!(snapshot.provider.tool_calls_total, 10);
        assert_eq!(snapshot.provider.max_parallel_tool_calls, 2);
        assert_eq!(snapshot.provider.errors_by_code.get("http_429"), Some(&1));
        assert_eq!(snapshot.localization_uia.uia_exact, 1);
        assert_eq!(snapshot.localization_uia.approx_xy_fallback, 1);
        assert_eq!(snapshot.localization_uia.uia_truncated_count, 1);
        assert_eq!(snapshot.tool.tools["desktop_click"].calls, 1);
        assert_eq!(snapshot.tool.shell_timeout_count, 1);
        assert_eq!(snapshot.tool.clipboard_retry_count, 2);
        assert_eq!(snapshot.session.turns_total, 1);
        assert_eq!(snapshot.session.tool_rounds_total, 2);
        assert_eq!(snapshot.session.max_tool_rounds, 2);
        assert_eq!(
            snapshot.session.state_durations_ms.get("Thinking"),
            Some(&7)
        );
        assert_eq!(snapshot.safety.risk_l0, 1);
        assert_eq!(snapshot.safety.risk_l2, 1);
        assert_eq!(snapshot.safety.confirm_approved, 1);
        assert_eq!(snapshot.safety.confirm_rejected, 1);
        assert_eq!(snapshot.safety.abort_mouse, 1);
        assert_eq!(snapshot.safety.abort_double_esc, 5);
        assert_eq!(snapshot.safety.abort_command, 1);
        assert_eq!(snapshot.safety.abort_latency_ms.count, 7);
        assert_eq!(snapshot.observability.dropped_log_events, 1);
        assert_eq!(snapshot.observability.dropped_metric_events, 1);
        assert_eq!(snapshot.observability.dropped_wire_events, 1);
        let report = snapshot.format_cli_report();
        assert!(report.contains("Capture"));
        assert!(report.contains("Provider"));
        assert!(snapshot.format_exit_summary().contains("Session summary"));
    }

    #[test]
    fn ocr_l15_localization_source_and_call_latency_are_recorded() {
        let registry = MetricsRegistry::new();
        assert_eq!(LocalizationSource::OcrL15.as_str(), "ocr_l15");
        assert_eq!(
            serde_json::to_string(&LocalizationSource::OcrL15).expect("serialize source"),
            "\"ocr_l15\""
        );
        registry.record_localization_source(LocalizationSource::OcrL15);
        registry.record_localization_source(LocalizationSource::OcrL15);
        registry.record_ocr_call(10);
        registry.record_ocr_call(20);
        registry.record_ocr_call(30);

        let snapshot = registry.snapshot();
        assert_eq!(snapshot.localization_uia.ocr_l15, 2);
        assert_eq!(snapshot.localization_uia.ocr_calls, 3);
        assert_eq!(snapshot.localization_uia.ocr_elapsed_ms.count, 3);
        assert!((snapshot.localization_uia.ocr_elapsed_ms.avg - 20.0).abs() < 0.001);
        assert_eq!(snapshot.localization_uia.ocr_elapsed_ms.max, 30.0);
        assert_eq!(snapshot.localization_uia.grounding_l2, 0);
        let report = snapshot.format_cli_report();
        assert!(report.contains("ocr_l15=2"));
        assert!(report.contains("ocr_calls=3"));
        assert!(report.contains("ocr_ms(avg/p95/max)=20/"));
    }
}
