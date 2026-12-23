//! Platform-independent model provider contracts for ClawerDive.
//!
//! Concrete vendor implementations (DashScope, OpenAI-compatible grounding,
//! etc.) are added in later phases behind these traits.

pub mod error;
pub mod grounding;
pub mod realtime;

pub use error::ProviderError;
pub use grounding::{GroundingProvider, GroundingRequest, GroundingResult, NormalizedPoint};
pub use realtime::RealtimeProvider;
