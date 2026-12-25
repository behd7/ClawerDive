//! Risk classification and human-in-the-loop execution gating for ClawerDive.

pub mod error;
pub mod privacy;
pub mod risk;

pub use error::SafetyError;
pub use privacy::{
    PrivacyFilter, PrivacyMatch, PrivacyMatchField, DEFAULT_PRIVACY_WINDOW_PATTERNS,
};
pub use risk::{
    classify_tool_action, classify_tool_action_with_context, evaluate,
    is_messaging_or_payment_window, ActionContext, GateDecision, RiskLevel,
};
