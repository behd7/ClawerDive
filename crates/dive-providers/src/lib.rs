//! Platform-independent model provider contracts and adapters for ClawerDive.

pub mod dashscope;
pub mod error;
pub mod grounding;
pub mod openai_compat;
pub mod realtime;

pub use dashscope::{
    sanitize_wire_json, DashScopeRealtimeProvider, WireEventRecorder,
    DASHSCOPE_COMMAND_CHANNEL_CAPACITY, DASHSCOPE_EVENT_CHANNEL_CAPACITY,
};
pub use error::ProviderError;
pub use grounding::{
    GroundingBBox, GroundingProvider, GroundingRequest, GroundingResult, NormalizedPoint,
};
pub use openai_compat::{
    OpenAiCompatGroundingProvider, OpenAiCompatVlmProvider, OPENAI_COMPAT_COMMAND_CHANNEL_CAPACITY,
    OPENAI_COMPAT_EVENT_CHANNEL_CAPACITY,
};
pub use realtime::{
    BoxFuture, ExtraImage, FunctionCallOutput, FunctionCallRequest, NextRequestOptions,
    RealtimeCommand, RealtimeConnection, RealtimeEvent, RealtimeEventStream, RealtimeModality,
    RealtimeProvider, RealtimeSender, RealtimeSessionConfig, TokenUsage, ToolDefinition, VadMode,
    WireTraceSink,
};
