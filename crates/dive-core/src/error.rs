use std::path::PathBuf;

use thiserror::Error;

use crate::state::SessionState;

/// Errors produced by the platform-independent core crate.
#[derive(Debug, Error)]
pub enum CoreError {
    /// The configuration file could not be read from disk.
    #[error("failed to read configuration file `{path}`: {source}")]
    ConfigRead {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// The configuration text is not valid TOML or does not match the schema.
    #[error("failed to parse configuration: {0}")]
    ConfigParse(String),

    /// The configuration values failed semantic validation.
    #[error("invalid configuration: {0}")]
    ConfigValidation(String),

    /// A `${VAR}` placeholder referenced an environment variable that is unset.
    #[error("missing required environment variable: {0}")]
    MissingEnvVar(String),

    /// Logging or telemetry output could not be initialized.
    #[error("failed to initialize logging: {0}")]
    LoggingInit(String),

    /// The session state machine rejected a transition.
    #[error("invalid session state transition: {from} -> {to}")]
    InvalidStateTransition {
        from: SessionState,
        to: SessionState,
    },
}
