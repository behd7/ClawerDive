//! Alibaba Cloud Bailian (DashScope) realtime provider adapter.

mod client;
pub mod protocol;

pub use client::{DASHSCOPE_COMMAND_CHANNEL_CAPACITY, DASHSCOPE_EVENT_CHANNEL_CAPACITY};
pub use protocol::{sanitize_wire_json, DashScopeRealtimeProvider, WireEventRecorder};
