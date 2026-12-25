use std::fmt;

use crate::error::CoreError;

/// Session/action state machine states from PLAN.md §2.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionState {
    Idle,
    Listening,
    Thinking,
    ToolRouting,
    Grounding,
    Confirming,
    Acting,
    Verifying,
    Aborted,
}

impl SessionState {
    /// Canonical state name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Listening => "Listening",
            Self::Thinking => "Thinking",
            Self::ToolRouting => "ToolRouting",
            Self::Grounding => "Grounding",
            Self::Confirming => "Confirming",
            Self::Acting => "Acting",
            Self::Verifying => "Verifying",
            Self::Aborted => "Aborted",
        }
    }

    /// Whether this state represents an active session that can be aborted.
    pub fn is_active(self) -> bool {
        !matches!(self, Self::Idle | Self::Aborted)
    }

    /// Whether the state diagram in PLAN.md §2.2 permits moving to `next`.
    pub fn can_transition_to(self, next: Self) -> bool {
        if self == next {
            return false;
        }

        match (self, next) {
            (Self::Idle, Self::Listening) => true,
            (Self::Listening, Self::Thinking | Self::Idle) => true,
            (Self::Thinking, Self::ToolRouting | Self::Listening) => true,
            (Self::ToolRouting, Self::Grounding | Self::Confirming | Self::Acting) => true,
            (Self::Grounding, Self::Confirming | Self::Acting) => true,
            (Self::Confirming, Self::Acting | Self::Grounding | Self::Listening) => true,
            (Self::Acting, Self::Verifying) => true,
            (Self::Verifying, Self::Thinking | Self::Listening) => true,
            (Self::Aborted, Self::Listening) => true,
            // Any active state can be preempted by a physical-input abort.
            (state, Self::Aborted) if state.is_active() => true,
            _ => false,
        }
    }
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Tracks the current [`SessionState`] and enforces legal transitions.
#[derive(Debug, Clone)]
pub struct SessionStateMachine {
    state: SessionState,
}

impl SessionStateMachine {
    /// Create a state machine starting in [`SessionState::Idle`].
    pub fn new() -> Self {
        Self {
            state: SessionState::Idle,
        }
    }

    /// Create a state machine at an arbitrary starting state.
    pub fn with_state(state: SessionState) -> Self {
        Self { state }
    }

    /// Current state.
    pub fn state(&self) -> SessionState {
        self.state
    }

    /// Attempt to move to `next`, returning an error for illegal transitions.
    pub fn transition_to(&mut self, next: SessionState) -> Result<(), CoreError> {
        if self.state.can_transition_to(next) {
            self.state = next;
            Ok(())
        } else {
            Err(CoreError::InvalidStateTransition {
                from: self.state,
                to: next,
            })
        }
    }
}

impl Default for SessionStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTIVE_STATES: [SessionState; 7] = [
        SessionState::Listening,
        SessionState::Thinking,
        SessionState::ToolRouting,
        SessionState::Grounding,
        SessionState::Confirming,
        SessionState::Acting,
        SessionState::Verifying,
    ];

    #[test]
    fn allows_thinking_to_listening_for_direct_reply() {
        let mut machine = SessionStateMachine::with_state(SessionState::Thinking);
        machine
            .transition_to(SessionState::Listening)
            .expect("Thinking -> Listening should be legal");
        assert_eq!(machine.state(), SessionState::Listening);
    }

    #[test]
    fn follows_happy_path_transitions() {
        let mut machine = SessionStateMachine::new();
        assert_eq!(machine.state(), SessionState::Idle);

        let path = [
            SessionState::Listening,
            SessionState::Thinking,
            SessionState::ToolRouting,
            SessionState::Grounding,
            SessionState::Acting,
            SessionState::Verifying,
            SessionState::Thinking,
            SessionState::ToolRouting,
            SessionState::Confirming,
            SessionState::Acting,
            SessionState::Verifying,
            SessionState::Listening,
            SessionState::Idle,
        ];

        for next in path {
            machine
                .transition_to(next)
                .expect("legal transition should succeed");
            assert_eq!(machine.state(), next);
        }
    }

    #[test]
    fn any_active_state_can_abort_then_listen() {
        for state in ACTIVE_STATES {
            let mut machine = SessionStateMachine::with_state(state);
            machine
                .transition_to(SessionState::Aborted)
                .unwrap_or_else(|error| panic!("{state} should abort: {error}"));
            assert_eq!(machine.state(), SessionState::Aborted);
            machine
                .transition_to(SessionState::Listening)
                .expect("Aborted -> Listening should be legal");
            assert_eq!(machine.state(), SessionState::Listening);
        }
    }

    #[test]
    fn rejects_illegal_transitions_without_mutating_state() {
        let illegal_pairs = [
            (SessionState::Idle, SessionState::Thinking),
            (SessionState::Idle, SessionState::Aborted),
            (SessionState::Listening, SessionState::Acting),
            (SessionState::Thinking, SessionState::Acting),
            (SessionState::Acting, SessionState::Thinking),
            (SessionState::Verifying, SessionState::Acting),
            (SessionState::Aborted, SessionState::Thinking),
            (SessionState::Aborted, SessionState::Aborted),
            (SessionState::Listening, SessionState::Listening),
        ];

        for (from, to) in illegal_pairs {
            let mut machine = SessionStateMachine::with_state(from);
            let error = machine
                .transition_to(to)
                .expect_err("illegal transition must be rejected");
            assert!(
                matches!(
                    error,
                    CoreError::InvalidStateTransition { from: f, to: t } if f == from && t == to
                ),
                "unexpected error variant: {error}"
            );
            assert_eq!(machine.state(), from);
        }
    }

    #[test]
    fn confirming_can_transition_to_grounding_then_acting() {
        let mut machine = SessionStateMachine::with_state(SessionState::Confirming);
        machine
            .transition_to(SessionState::Grounding)
            .expect("Confirming -> Grounding allowed");
        machine
            .transition_to(SessionState::Acting)
            .expect("Grounding -> Acting allowed");
        assert_eq!(machine.state(), SessionState::Acting);
    }
}
