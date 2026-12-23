//! Risk classification and human-in-the-loop execution gating for ClawerDive.

pub mod error;
pub mod risk;

pub use error::SafetyError;
pub use risk::{classify_tool_action, evaluate, GateDecision, RiskLevel};
