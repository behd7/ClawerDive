//! Platform-independent core types for ClawerDive.
//!
//! This crate contains configuration loading, secret redaction, logging setup
//! and the session state machine. It must not depend on any OS-specific API.

pub mod config;
pub mod dotenv;
pub mod error;
pub mod events;
pub mod logging;
pub mod media;
pub mod metrics;
pub mod secret;
pub mod state;
pub mod telemetry;

pub use config::{AppConfig, LoggingConfig};
pub use dotenv::parse_dotenv;
pub use error::CoreError;
pub use events::{ActionId, ActionIdGenerator, EventBus, RuntimeEvent, DEFAULT_EVENT_BUS_CAPACITY};
pub use logging::{init_logging, init_logging_with_counter, LoggingGuard};
pub use media::jpeg_dimensions;
pub use metrics::{LatencyStats, LocalizationSource, MetricsRegistry, MetricsSnapshot};
pub use secret::{format_sensitive_text, LogRedactor, SecretString};
pub use state::{SessionState, SessionStateMachine};
pub use telemetry::{SessionId, TelemetryWriter, TurnId, TurnIdGenerator};
