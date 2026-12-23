//! Platform-independent core types for ClawerDive.
//!
//! This crate contains configuration loading, secret redaction, logging setup
//! and the session state machine. It must not depend on any OS-specific API.

pub mod config;
pub mod dotenv;
pub mod error;
pub mod events;
pub mod logging;
pub mod secret;
pub mod state;

pub use config::AppConfig;
pub use dotenv::parse_dotenv;
pub use error::CoreError;
pub use events::{ActionId, ActionIdGenerator, EventBus, RuntimeEvent, DEFAULT_EVENT_BUS_CAPACITY};
pub use secret::SecretString;
pub use state::{SessionState, SessionStateMachine};
