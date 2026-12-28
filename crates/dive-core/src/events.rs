//! Action identifiers and bounded runtime observability event bus.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::broadcast;

use crate::state::SessionState;

/// Default capacity for [`EventBus`] broadcast channels.
pub const DEFAULT_EVENT_BUS_CAPACITY: usize = 256;

/// Monotonic identifier attached to every desktop/tool action for tracing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ActionId(pub u64);

impl ActionId {
    /// Raw numeric value.
    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ActionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Lock-free generator of unique [`ActionId`] values.
#[derive(Debug)]
pub struct ActionIdGenerator {
    next: AtomicU64,
}

impl ActionIdGenerator {
    /// Create a generator whose first id is `1`.
    pub fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
        }
    }

    /// Generate the next action id.
    pub fn next_id(&self) -> ActionId {
        ActionId(self.next.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for ActionIdGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// Platform-independent runtime observability events.
#[derive(Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    StateChanged {
        from: SessionState,
        to: SessionState,
    },
    AssistantTextDelta {
        text: String,
    },
    AssistantTextDone {
        text: String,
    },
    ToolStarted {
        action_id: ActionId,
        call_id: String,
        tool_name: String,
    },
    ToolFinished {
        action_id: ActionId,
        call_id: String,
        tool_name: String,
        success: bool,
        elapsed_ms: u64,
    },
    ConfirmationRequested {
        action_id: ActionId,
        tool_name: String,
        summary: String,
    },
    Aborted {
        reason: String,
    },
    ProviderError {
        message: String,
    },
    PrivacyPauseChanged {
        paused: bool,
        reason: String,
    },
    TaskPlanUpdated {
        summary: Option<String>,
    },
    TurnBudgetReached {
        completed_rounds: usize,
        max_rounds: usize,
    },
    SessionStopped,
}

fn preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

impl fmt::Debug for RuntimeEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StateChanged { from, to } => f
                .debug_struct("StateChanged")
                .field("from", from)
                .field("to", to)
                .finish(),
            Self::AssistantTextDelta { text } => f
                .debug_struct("AssistantTextDelta")
                .field("text_preview", &preview(text, 80))
                .finish(),
            Self::AssistantTextDone { text } => f
                .debug_struct("AssistantTextDone")
                .field("text_preview", &preview(text, 80))
                .finish(),
            Self::ToolStarted {
                action_id,
                call_id,
                tool_name,
            } => f
                .debug_struct("ToolStarted")
                .field("action_id", action_id)
                .field("call_id", call_id)
                .field("tool_name", tool_name)
                .finish(),
            Self::ToolFinished {
                action_id,
                call_id,
                tool_name,
                success,
                elapsed_ms,
            } => f
                .debug_struct("ToolFinished")
                .field("action_id", action_id)
                .field("call_id", call_id)
                .field("tool_name", tool_name)
                .field("success", success)
                .field("elapsed_ms", elapsed_ms)
                .finish(),
            Self::ConfirmationRequested {
                action_id,
                tool_name,
                summary,
            } => f
                .debug_struct("ConfirmationRequested")
                .field("action_id", action_id)
                .field("tool_name", tool_name)
                .field("summary_preview", &preview(summary, 120))
                .finish(),
            Self::Aborted { reason } => f
                .debug_struct("Aborted")
                .field("reason", &preview(reason, 80))
                .finish(),
            Self::ProviderError { message } => f
                .debug_struct("ProviderError")
                .field("message_preview", &preview(message, 160))
                .finish(),
            Self::PrivacyPauseChanged { paused, reason } => f
                .debug_struct("PrivacyPauseChanged")
                .field("paused", paused)
                .field("reason_preview", &preview(reason, 120))
                .finish(),
            Self::TaskPlanUpdated { summary } => f
                .debug_struct("TaskPlanUpdated")
                .field(
                    "summary_preview",
                    &summary.as_deref().map(|value| preview(value, 120)),
                )
                .finish(),
            Self::TurnBudgetReached {
                completed_rounds,
                max_rounds,
            } => f
                .debug_struct("TurnBudgetReached")
                .field("completed_rounds", completed_rounds)
                .field("max_rounds", max_rounds)
                .finish(),
            Self::SessionStopped => f.write_str("SessionStopped"),
        }
    }
}

/// Bounded broadcast event bus. Publishing never blocks; slow subscribers may
/// observe `Lagged` and are expected to resubscribe/skip old events.
#[derive(Clone)]
pub struct EventBus {
    sender: broadcast::Sender<RuntimeEvent>,
}

impl EventBus {
    /// Create a bus with a bounded capacity (at least 1).
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// Publish an event without blocking; returns the number of receivers that
    /// received it (`0` when there are currently no subscribers).
    pub fn publish(&self, event: RuntimeEvent) -> usize {
        self.sender.send(event).unwrap_or(0)
    }

    /// Subscribe a new bounded receiver.
    pub fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
        self.sender.subscribe()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(DEFAULT_EVENT_BUS_CAPACITY)
    }
}

impl fmt::Debug for EventBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventBus")
            .field("subscribers", &self.sender.receiver_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_id_generator_is_unique_and_monotonic() {
        let generator = ActionIdGenerator::new();
        let first = generator.next_id();
        let second = generator.next_id();
        let third = generator.next_id();
        assert_eq!(first.get(), 1);
        assert_eq!(second.get(), 2);
        assert_eq!(third.get(), 3);
        assert!(first < second && second < third);
        assert_eq!(first.to_string(), "1");
    }

    #[tokio::test]
    async fn event_bus_publishes_to_subscribers_without_blocking() {
        let bus = EventBus::default();
        let mut receiver = bus.subscribe();
        let event = RuntimeEvent::ToolStarted {
            action_id: ActionId(7),
            call_id: "call_1".to_owned(),
            tool_name: "desktop_click".to_owned(),
        };
        assert_eq!(bus.publish(event.clone()), 1);
        assert_eq!(receiver.recv().await.expect("event delivered"), event);

        // Publishing with no receivers succeeds as a no-op.
        drop(receiver);
        assert_eq!(bus.publish(RuntimeEvent::SessionStopped), 0);
    }

    #[test]
    fn task_plan_and_budget_events_debug_are_bounded_and_redacted() {
        let long = format!("{}SECRET_PLAN_VALUE", "长".repeat(160));
        let plan = RuntimeEvent::TaskPlanUpdated {
            summary: Some(long.clone()),
        };
        let plan_debug = format!("{plan:?}");
        assert!(plan_debug.contains("TaskPlanUpdated"));
        assert!(plan_debug.contains("summary_preview"));
        assert!(plan_debug.contains("..."));
        assert!(!plan_debug.contains(&long));
        assert!(!plan_debug.contains("SECRET_PLAN_VALUE"));

        let budget = RuntimeEvent::TurnBudgetReached {
            completed_rounds: 25,
            max_rounds: 25,
        };
        assert_eq!(
            format!("{budget:?}"),
            "TurnBudgetReached { completed_rounds: 25, max_rounds: 25 }"
        );
        assert_eq!(
            format!("{:?}", RuntimeEvent::TaskPlanUpdated { summary: None }),
            "TaskPlanUpdated { summary_preview: None }"
        );
    }
}
