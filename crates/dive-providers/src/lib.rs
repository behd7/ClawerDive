//! Platform-independent model provider contracts and adapters for ClawerDive.

pub mod dashscope;
pub mod error;
pub mod grounding;
pub mod realtime;

pub use dashscope::{
    sanitize_wire_json, DashScopeRealtimeProvider, WireEventRecorder,
    DASHSCOPE_COMMAND_CHANNEL_CAPACITY, DASHSCOPE_EVENT_CHANNEL_CAPACITY,
};
pub use error::ProviderError;
pub use grounding::{GroundingProvider, GroundingRequest, GroundingResult, NormalizedPoint};
pub use realtime::{
    BoxFuture, FunctionCallOutput, FunctionCallRequest, RealtimeCommand, RealtimeConnection,
    RealtimeEvent, RealtimeEventStream, RealtimeModality, RealtimeProvider, RealtimeSender,
    RealtimeSessionConfig, ToolDefinition, VadMode,
};
