//! OpenAI-compatible multimodal adapters (HTTP streaming VLM + visual
//! grounding over Chat Completions).
//!
//! All model names, endpoints and credentials come from configuration.

mod client;
mod grounding;
mod protocol;

pub use client::{
    OpenAiCompatVlmProvider, OPENAI_COMPAT_COMMAND_CHANNEL_CAPACITY,
    OPENAI_COMPAT_EVENT_CHANNEL_CAPACITY,
};
pub use grounding::OpenAiCompatGroundingProvider;
