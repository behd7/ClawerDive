use dive_core::config::ExecutionMode;

/// Risk level of a candidate action (PLAN.md §6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RiskLevel {
    /// Read-only or otherwise safe operations.
    L0ReadOnly,
    /// Regular writes such as typing into a search box or clicking a normal button.
    L1StandardWrite,
    /// High-risk operations such as deleting, sending, paying or destructive shell commands.
    L2HighRisk,
}

/// Gate decision returned for a candidate action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GateDecision {
    /// Execute immediately.
    Allow,
    /// Pause and ask the user for explicit confirmation.
    RequireConfirmation,
    /// Do not execute directly; only guide the user (Guide mode).
    GuideOnly,
}

/// Evaluate the PLAN.md §6.2 safety matrix.
///
/// * `Drive`: L0/L1 are allowed; L2 requires confirmation when
///   `confirm_high_risk` is enabled.
/// * `Ask`: L0 is allowed; L1 and L2 require confirmation.
/// * `Guide`: never executes directly and returns [`GateDecision::GuideOnly`].
pub fn evaluate(mode: ExecutionMode, risk: RiskLevel, confirm_high_risk: bool) -> GateDecision {
    match mode {
        ExecutionMode::Guide => GateDecision::GuideOnly,
        ExecutionMode::Drive => match risk {
            RiskLevel::L0ReadOnly | RiskLevel::L1StandardWrite => GateDecision::Allow,
            RiskLevel::L2HighRisk => {
                if confirm_high_risk {
                    GateDecision::RequireConfirmation
                } else {
                    GateDecision::Allow
                }
            }
        },
        ExecutionMode::Ask => match risk {
            RiskLevel::L0ReadOnly => GateDecision::Allow,
            RiskLevel::L1StandardWrite | RiskLevel::L2HighRisk => GateDecision::RequireConfirmation,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_mode_matrix_with_confirmation_enabled() {
        assert_eq!(
            evaluate(ExecutionMode::Drive, RiskLevel::L0ReadOnly, true),
            GateDecision::Allow
        );
        assert_eq!(
            evaluate(ExecutionMode::Drive, RiskLevel::L1StandardWrite, true),
            GateDecision::Allow
        );
        assert_eq!(
            evaluate(ExecutionMode::Drive, RiskLevel::L2HighRisk, true),
            GateDecision::RequireConfirmation
        );
    }

    #[test]
    fn drive_mode_matrix_with_confirmation_disabled() {
        assert_eq!(
            evaluate(ExecutionMode::Drive, RiskLevel::L0ReadOnly, false),
            GateDecision::Allow
        );
        assert_eq!(
            evaluate(ExecutionMode::Drive, RiskLevel::L1StandardWrite, false),
            GateDecision::Allow
        );
        assert_eq!(
            evaluate(ExecutionMode::Drive, RiskLevel::L2HighRisk, false),
            GateDecision::Allow
        );
    }

    #[test]
    fn ask_mode_matrix_requires_confirmation_for_writes() {
        for confirm_high_risk in [true, false] {
            assert_eq!(
                evaluate(ExecutionMode::Ask, RiskLevel::L0ReadOnly, confirm_high_risk),
                GateDecision::Allow
            );
            assert_eq!(
                evaluate(
                    ExecutionMode::Ask,
                    RiskLevel::L1StandardWrite,
                    confirm_high_risk
                ),
                GateDecision::RequireConfirmation
            );
            assert_eq!(
                evaluate(ExecutionMode::Ask, RiskLevel::L2HighRisk, confirm_high_risk),
                GateDecision::RequireConfirmation
            );
        }
    }

    #[test]
    fn guide_mode_never_executes_directly() {
        for risk in [
            RiskLevel::L0ReadOnly,
            RiskLevel::L1StandardWrite,
            RiskLevel::L2HighRisk,
        ] {
            for confirm_high_risk in [true, false] {
                assert_eq!(
                    evaluate(ExecutionMode::Guide, risk, confirm_high_risk),
                    GateDecision::GuideOnly
                );
            }
        }
    }
}
