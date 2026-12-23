use std::sync::atomic::{AtomicBool, Ordering};

use tracing_subscriber::EnvFilter;

use crate::error::CoreError;

static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// Initialize global `tracing` logging.
///
/// The filter prefers `RUST_LOG` and falls back to `default_filter`. Calling
/// this function more than once is safe and returns `Ok(())`.
pub fn init_tracing(default_filter: &str) -> Result<(), CoreError> {
    if INITIALIZED.load(Ordering::SeqCst) {
        return Ok(());
    }

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));

    // If another subscriber is already installed (for example by a test
    // harness), treat it as an idempotent no-op instead of panicking.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .try_init();

    INITIALIZED.store(true, Ordering::SeqCst);
    Ok(())
}
