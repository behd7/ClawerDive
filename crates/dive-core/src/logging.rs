//! Non-blocking console/file logging with centralized redaction.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::config::LoggingConfig;
use crate::error::CoreError;
use crate::secret::LogRedactor;
use crate::telemetry::{open_file_sink, FileKind, FileWorker, NonBlockingFileSink};

static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Initialize global `tracing` logging (legacy simple console initializer).
///
/// The filter prefers `RUST_LOG` and falls back to `default_filter`. Calling
/// this function more than once is safe and returns `Ok(())`.
pub fn init_tracing(default_filter: &str) -> Result<(), CoreError> {
    if INITIALIZED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();
    Ok(())
}

/// Guard owning the background log-file writer. Dropping it drains and joins
/// the writer thread.
pub struct LoggingGuard {
    sink: NonBlockingFileSink,
    worker: Option<FileWorker>,
    log_path: PathBuf,
}

impl LoggingGuard {
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn dropped_count(&self) -> u64 {
        self.sink.dropped_count()
    }

    pub fn dropped_counter(&self) -> Arc<AtomicU64> {
        self.sink.dropped_counter()
    }

    pub fn flush(&self) -> bool {
        self.sink.flush()
    }
}

impl Drop for LoggingGuard {
    fn drop(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown();
        }
    }
}

#[derive(Clone)]
struct RedactingMakeWriter {
    redactor: LogRedactor,
    sink: Arc<dyn Fn(String) + Send + Sync>,
}

struct RedactingWriter {
    buffer: Vec<u8>,
    redactor: LogRedactor,
    sink: Arc<dyn Fn(String) + Send + Sync>,
}

impl std::io::Write for RedactingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for RedactingWriter {
    fn drop(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(&self.buffer);
        let redacted = self.redactor.redact(&text);
        (self.sink)(redacted);
    }
}

impl<'a> MakeWriter<'a> for RedactingMakeWriter {
    type Writer = RedactingWriter;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            buffer: Vec::with_capacity(256),
            redactor: self.redactor.clone(),
            sink: Arc::clone(&self.sink),
        }
    }
}

/// Initialize dual-layer logging: stderr (managed levels) + bounded rolling
/// redacted file sink.
pub fn init_logging(config: &LoggingConfig, secrets: &[String]) -> Result<LoggingGuard, CoreError> {
    let dropped = Arc::new(AtomicU64::new(0));
    init_logging_with_counter(config, secrets, dropped)
}

/// Same as [`init_logging`] while sharing a metrics drop counter.
pub fn init_logging_with_counter(
    config: &LoggingConfig,
    secrets: &[String],
    dropped_log_events: Arc<AtomicU64>,
) -> Result<LoggingGuard, CoreError> {
    let redactor = LogRedactor::new(secrets.to_vec());
    let dir = Path::new(&config.dir);
    let (sink, worker, log_path) = open_file_sink(
        dir,
        FileKind::Log,
        config.retention_days,
        redactor.clone(),
        dropped_log_events,
    )?;

    if !INITIALIZED.swap(true, Ordering::SeqCst) {
        let console_filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(&config.console_level));
        let file_filter = EnvFilter::new(&config.file_level);

        let console_make = RedactingMakeWriter {
            redactor: redactor.clone(),
            sink: Arc::new(|line: String| {
                let mut stderr = std::io::stderr().lock();
                let _ = stderr.write_all(line.as_bytes());
            }),
        };
        let file_make = {
            let file_sink = sink.clone();
            RedactingMakeWriter {
                redactor: redactor.clone(),
                sink: Arc::new(move |line: String| {
                    let _ = file_sink.try_send(line);
                }),
            }
        };

        let registry = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(true)
                    .with_writer(console_make)
                    .with_filter(console_filter),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(file_make)
                    .with_filter(file_filter),
            );
        let _ = registry.try_init();
    }

    Ok(LoggingGuard {
        sink,
        worker: Some(worker),
        log_path,
    })
}
