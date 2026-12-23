use anyhow::Result;

/// Run the Windows screen capture + resize + JPEG encode benchmark.
pub fn run_capture_bench(frames: usize, max_width: u32, quality: u8) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        platform::run(frames, max_width, quality)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (frames, max_width, quality);
        anyhow::bail!("--bench-capture is only supported on Windows (Unsupported)")
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, bail, Context, Result};

    use dive_capture::pipeline::{EncodeOptions, FrameProcessor};
    use dive_capture::types::FrameSource;
    use dive_capture::windows_backend::{
        try_enable_per_monitor_v2_dpi, CaptureEvent, CaptureEventHandler, CaptureSession,
        CaptureStreamOptions, WindowsFrameSource,
    };

    const WARMUP_FRAMES: usize = 3;
    const POLL_TIMEOUT_MS: u32 = 16;
    const TARGET_MS: f64 = 15.0;

    #[derive(Debug, Clone, Copy)]
    struct Sample {
        acquire_wait_ms: f64,
        copy_ms: f64,
        resize_ms: f64,
        encode_ms: f64,
        process_total_ms: f64,
    }

    #[derive(Default)]
    struct BenchData {
        samples: Vec<Sample>,
        new_frames: usize,
        reused_frames: usize,
        total_jpeg_bytes: u64,
        source_size: Option<(u32, u32)>,
        target_size: Option<(u32, u32)>,
        warmup_remaining: usize,
        warmup_processed: usize,
        error: Option<String>,
    }

    struct BenchHandler {
        data: Arc<Mutex<BenchData>>,
        processor: FrameProcessor,
        options: EncodeOptions,
    }

    impl CaptureEventHandler for BenchHandler {
        fn on_capture_event(&mut self, event: CaptureEvent<'_>) {
            let already_failed = match self.data.lock() {
                Ok(data) => data.error.is_some(),
                Err(_) => true,
            };
            if already_failed {
                return;
            }

            let acquire_wait_ms = duration_ms(event.acquire_wait);
            let copy_ms = duration_ms(event.copy_time);

            let encoded = match self.processor.process_to_jpeg(event.frame, self.options) {
                Ok(encoded) => encoded,
                Err(error) => {
                    record_error(&self.data, error.to_string());
                    return;
                }
            };

            let resize_ms = encoded.resize_us as f64 / 1000.0;
            let encode_ms = encoded.encode_us as f64 / 1000.0;
            let process_total_ms = copy_ms + resize_ms + encode_ms;
            let jpeg_bytes = encoded.frame.data.len() as u64;
            let source_size = (encoded.source_width, encoded.source_height);
            let target_size = (encoded.target_width, encoded.target_height);

            let Ok(mut data) = self.data.lock() else {
                return;
            };
            if data.warmup_remaining > 0 {
                data.warmup_remaining -= 1;
                data.warmup_processed += 1;
                return;
            }
            if event.is_new_frame {
                data.new_frames += 1;
            } else {
                data.reused_frames += 1;
            }
            data.source_size = Some(source_size);
            data.target_size = Some(target_size);
            data.total_jpeg_bytes = data.total_jpeg_bytes.saturating_add(jpeg_bytes);
            data.samples.push(Sample {
                acquire_wait_ms,
                copy_ms,
                resize_ms,
                encode_ms,
                process_total_ms,
            });
        }
    }

    fn record_error(data: &Arc<Mutex<BenchData>>, message: String) {
        if let Ok(mut data) = data.lock() {
            if data.error.is_none() {
                data.error = Some(message);
            }
        }
    }

    fn duration_ms(duration: Duration) -> f64 {
        duration.as_secs_f64() * 1000.0
    }

    #[derive(Debug, Clone, Copy)]
    struct Stats {
        min: f64,
        p50: f64,
        p95: f64,
        max: f64,
        avg: f64,
    }

    fn compute_stats(values: &[f64]) -> Stats {
        if values.is_empty() {
            return Stats {
                min: 0.0,
                p50: 0.0,
                p95: 0.0,
                max: 0.0,
                avg: 0.0,
            };
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
        let sum: f64 = sorted.iter().sum();
        let average = sum / sorted.len() as f64;
        let percentile = |percent: f64| -> f64 {
            let last = sorted.len().saturating_sub(1);
            let rank = ((percent / 100.0) * last as f64).round() as usize;
            sorted[rank.min(last)]
        };
        Stats {
            min: sorted[0],
            p50: percentile(50.0),
            p95: percentile(95.0),
            max: sorted[last_index(sorted.len())],
            avg: average,
        }
    }

    fn last_index(len: usize) -> usize {
        len.saturating_sub(1)
    }

    pub(super) fn run(frames: usize, max_width: u32, quality: u8) -> Result<()> {
        let options = EncodeOptions {
            max_width,
            jpeg_quality: quality,
        };
        options
            .validate()
            .map_err(|error| anyhow!("{error}"))
            .context("invalid benchmark options")?;

        try_enable_per_monitor_v2_dpi()
            .map_err(|error| anyhow!("{error}"))
            .context("failed to enable Per-Monitor V2 DPI awareness")?;

        let source = WindowsFrameSource::new();
        let monitors = source
            .list_monitors()
            .map_err(|error| anyhow!("{error}"))
            .context("failed to enumerate monitors")?;
        if monitors.is_empty() {
            bail!("no active display monitors found");
        }

        println!("Displays ({}):", monitors.len());
        for (index, monitor) in monitors.iter().enumerate() {
            println!(
                "  monitor {index}: origin=({}, {}) size={}x{}",
                monitor.origin_x, monitor.origin_y, monitor.width, monitor.height
            );
        }
        println!(
            "Benchmarking monitor 0 ({}x{}): warmup={} frames, measure={} frames, max_width={}, quality={}",
            monitors[0].width, monitors[0].height, WARMUP_FRAMES, frames, max_width, quality
        );

        let data = Arc::new(Mutex::new(BenchData {
            warmup_remaining: WARMUP_FRAMES,
            ..BenchData::default()
        }));
        let handler = BenchHandler {
            data: Arc::clone(&data),
            processor: FrameProcessor::new(),
            options,
        };
        let stream_options = CaptureStreamOptions {
            warmup_frames: 0,
            max_frames: Some(frames.saturating_add(WARMUP_FRAMES)),
            poll_timeout_ms: POLL_TIMEOUT_MS,
            emit_cached_on_timeout: true,
        };

        let started = Instant::now();
        let session = CaptureSession::start(0, stream_options, handler)
            .map_err(|error| anyhow!("{error}"))
            .context("failed to start capture session")?;
        let selection = session.backend().clone();
        session
            .wait()
            .map_err(|error| anyhow!("{error}"))
            .context("capture session failed")?;
        let elapsed = started.elapsed();

        let data = Arc::try_unwrap(data)
            .map_err(|_| anyhow!("benchmark handler still holds shared data"))?
            .into_inner()
            .map_err(|_| anyhow!("benchmark data mutex was poisoned"))?;
        if let Some(error) = data.error {
            bail!("frame processing failed: {error}");
        }
        if data.samples.len() != frames {
            bail!(
                "expected {frames} measured samples but collected {} (warmup processed: {}, elapsed: {:.1} ms)",
                data.samples.len(),
                data.warmup_processed,
                duration_ms(elapsed)
            );
        }

        let (source_w, source_h) = data
            .source_size
            .unwrap_or((monitors[0].width, monitors[0].height));
        let (target_w, target_h) = data.target_size.unwrap_or((source_w, source_h));
        let sample_count = data.samples.len() as f64;
        let avg_jpeg_kb = data.total_jpeg_bytes as f64 / sample_count / 1024.0;

        let acquire: Vec<f64> = data
            .samples
            .iter()
            .map(|sample| sample.acquire_wait_ms)
            .collect();
        let copy: Vec<f64> = data.samples.iter().map(|sample| sample.copy_ms).collect();
        let resize: Vec<f64> = data.samples.iter().map(|sample| sample.resize_ms).collect();
        let encode: Vec<f64> = data.samples.iter().map(|sample| sample.encode_ms).collect();
        let total: Vec<f64> = data
            .samples
            .iter()
            .map(|sample| sample.process_total_ms)
            .collect();

        println!("backend: {}", selection.description());
        println!(
            "resolution: {}x{} -> {}x{} (jpeg_quality={quality})",
            source_w, source_h, target_w, target_h
        );
        println!(
            "samples: {} measured (new frames: {}, reused cached frames: {}), warmup frames: {}, total elapsed: {:.1} ms",
            data.samples.len(),
            data.new_frames,
            data.reused_frames,
            data.warmup_processed,
            duration_ms(elapsed)
        );
        println!("avg jpeg size: {avg_jpeg_kb:.2} KB");
        println!();
        println!("All timings in milliseconds:");
        println!(
            "{:<20} {:>9} {:>9} {:>9} {:>9} {:>9}",
            "metric", "min", "p50", "p95", "max", "avg"
        );
        print_stats_row("acquire_wait_ms", &acquire);
        print_stats_row("copy_ms", &copy);
        print_stats_row("resize_ms", &resize);
        print_stats_row("encode_ms", &encode);
        print_stats_row("process_total_ms", &total);

        let total_stats = compute_stats(&total);
        let passed = total_stats.p95 < TARGET_MS;
        println!();
        println!(
            "result: process_total_ms p95 = {:.3} ms, avg = {:.3} ms -> {} ({} < 15 ms target)",
            total_stats.p95,
            total_stats.avg,
            if passed { "PASS" } else { "FAIL" },
            if passed { "satisfies" } else { "exceeds" }
        );

        Ok(())
    }

    fn print_stats_row(name: &str, values: &[f64]) {
        let stats = compute_stats(values);
        println!(
            "{:<20} {:>9.3} {:>9.3} {:>9.3} {:>9.3} {:>9.3}",
            name, stats.min, stats.p50, stats.p95, stats.max, stats.avg
        );
    }
}
