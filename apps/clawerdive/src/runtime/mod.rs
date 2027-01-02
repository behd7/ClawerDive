//! Platform-independent end-to-end orchestration runtime.

pub mod engine;
pub mod executor;
pub mod locator_subagent;
pub mod playbook;
#[cfg(test)]
mod tests;
pub mod tools;
#[cfg(target_os = "windows")]
pub mod win_adapter;

pub use engine::{EngineDependencies, EngineOptions, SessionEngine};
pub use executor::ConfirmationHandler;
pub use tools::core_tool_definitions;
