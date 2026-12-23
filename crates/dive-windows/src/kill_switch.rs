//! Platform-independent kill-switch state machine.
//!
//! Physical mouse movement beyond a threshold or a double physical `Esc`
//! press aborts active AI execution. Injected (AI-synthesized) input events
//! are always ignored. The state machine is pure logic so it can be unit
//! tested on any platform and used from the Windows low-level hook thread
//! without cross-thread locks.

/// Configuration for the physical input kill switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillSwitchConfig {
    /// Physical mouse travel in pixels required to abort.
    pub mouse_override_px: u32,
    /// Whether a double `Esc` press aborts.
    pub double_esc_abort: bool,
    /// Maximum interval between the two physical `Esc` presses.
    pub double_esc_window_ms: u64,
}

impl Default for KillSwitchConfig {
    fn default() -> Self {
        Self {
            mouse_override_px: 15,
            double_esc_abort: true,
            double_esc_window_ms: 1000,
        }
    }
}

/// Reason the kill switch triggered.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AbortReason {
    /// Physical mouse moved beyond the configured threshold.
    PhysicalMouseMove { distance_px: f64 },
    /// Two physical `Esc` presses within the configured window.
    DoubleEsc,
}

impl AbortReason {
    /// Short stable label for logs and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PhysicalMouseMove { .. } => "physical_mouse_move",
            Self::DoubleEsc => "double_esc",
        }
    }
}

/// Pure, lock-free state machine for physical input preemption.
#[derive(Debug, Clone)]
pub struct KillSwitchTracker {
    config: KillSwitchConfig,
    armed: bool,
    triggered: bool,
    anchor: Option<(i32, i32)>,
    esc_down: bool,
    last_esc_down_ms: Option<u64>,
}

impl KillSwitchTracker {
    /// Create a disarmed tracker.
    pub fn new(config: KillSwitchConfig) -> Self {
        Self {
            config,
            armed: false,
            triggered: false,
            anchor: None,
            esc_down: false,
            last_esc_down_ms: None,
        }
    }

    /// Current configuration.
    pub fn config(&self) -> KillSwitchConfig {
        self.config
    }

    /// Whether the tracker is armed.
    pub fn is_armed(&self) -> bool {
        self.armed
    }

    /// Whether an abort has already been triggered since the last reset.
    pub fn is_triggered(&self) -> bool {
        self.triggered
    }

    /// Arm the tracker and clear per-session tracking state.
    pub fn arm(&mut self) {
        self.armed = true;
        self.reset();
    }

    /// Disarm the tracker and clear per-session tracking state.
    pub fn disarm(&mut self) {
        self.armed = false;
        self.reset();
    }

    /// Clear anchor/timing/latch state while preserving the armed flag.
    pub fn reset(&mut self) {
        self.triggered = false;
        self.anchor = None;
        self.esc_down = false;
        self.last_esc_down_ms = None;
    }

    /// Feed a low-level mouse move event.
    ///
    /// `injected` must be `true` for `LLMHF_INJECTED` or
    /// `LLMHF_LOWER_IL_INJECTED` events. Movement distance is measured from
    /// the first physical point observed after arming.
    pub fn on_mouse_move(&mut self, x: i32, y: i32, injected: bool) -> Option<AbortReason> {
        if injected || !self.armed || self.triggered {
            return None;
        }
        match self.anchor {
            None => {
                self.anchor = Some((x, y));
                None
            }
            Some((anchor_x, anchor_y)) => {
                let dx = (i64::from(x) - i64::from(anchor_x)) as f64;
                let dy = (i64::from(y) - i64::from(anchor_y)) as f64;
                let distance_px = dx.hypot(dy);
                if distance_px > f64::from(self.config.mouse_override_px) {
                    self.triggered = true;
                    Some(AbortReason::PhysicalMouseMove { distance_px })
                } else {
                    None
                }
            }
        }
    }

    /// Feed a low-level keyboard event.
    ///
    /// Only a physical `Esc` key down that occurs after a key-up (i.e. not a
    /// held-key auto-repeat) counts. Two physical `Esc` presses within
    /// `double_esc_window_ms` trigger [`AbortReason::DoubleEsc`].
    pub fn on_key_event(
        &mut self,
        is_escape: bool,
        is_key_down: bool,
        injected: bool,
        now_ms: u64,
    ) -> Option<AbortReason> {
        if injected || !self.armed || self.triggered || !self.config.double_esc_abort || !is_escape
        {
            return None;
        }

        if is_key_down {
            // Ignore auto-repeat: a new press requires a prior release.
            if self.esc_down {
                return None;
            }
            self.esc_down = true;

            if let Some(previous_down) = self.last_esc_down_ms {
                if now_ms >= previous_down
                    && now_ms - previous_down <= self.config.double_esc_window_ms
                {
                    self.triggered = true;
                    return Some(AbortReason::DoubleEsc);
                }
            }
            self.last_esc_down_ms = Some(now_ms);
            None
        } else {
            self.esc_down = false;
            None
        }
    }
}

impl Default for KillSwitchTracker {
    fn default() -> Self {
        Self::new(KillSwitchConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn armed_tracker(config: KillSwitchConfig) -> KillSwitchTracker {
        let mut tracker = KillSwitchTracker::new(config);
        tracker.arm();
        tracker
    }

    #[test]
    fn injected_mouse_and_keyboard_events_are_ignored() {
        let mut tracker = armed_tracker(KillSwitchConfig::default());

        assert!(tracker.on_mouse_move(0, 0, true).is_none());
        assert!(tracker.on_mouse_move(500, 500, true).is_none());
        assert!(tracker.on_key_event(true, true, true, 0).is_none());
        assert!(tracker.on_key_event(true, false, true, 10).is_none());
        assert!(tracker.on_key_event(true, true, true, 20).is_none());
        assert!(!tracker.is_triggered());

        // Injected events must not have installed a mouse anchor either.
        assert!(tracker.on_mouse_move(10, 10, false).is_none());
        assert!(tracker.on_mouse_move(12, 10, false).is_none());
        assert!(!tracker.is_triggered());
    }

    #[test]
    fn disarmed_physical_mouse_movement_does_not_trigger() {
        let mut tracker = KillSwitchTracker::new(KillSwitchConfig::default());
        assert!(tracker.on_mouse_move(0, 0, false).is_none());
        assert!(tracker.on_mouse_move(500, 500, false).is_none());
        assert!(!tracker.is_triggered());

        tracker.arm();
        assert!(tracker.on_mouse_move(100, 100, false).is_none());
        assert!(tracker.on_mouse_move(130, 100, false).is_some());
    }

    #[test]
    fn armed_mouse_jitter_below_threshold_does_not_trigger() {
        let mut tracker = armed_tracker(KillSwitchConfig::default());

        assert!(tracker.on_mouse_move(100, 100, false).is_none());
        // Exactly 15px is not "greater than 15px".
        assert!(tracker.on_mouse_move(109, 112, false).is_none());
        assert!(tracker.on_mouse_move(103, 101, false).is_none());
        assert!(!tracker.is_triggered());

        let reason = tracker
            .on_mouse_move(110, 115, false)
            .expect("movement beyond 15px should abort");
        match reason {
            AbortReason::PhysicalMouseMove { distance_px } => {
                assert!((distance_px - 18.027_756).abs() < 1e-4, "{distance_px}");
            }
            other => panic!("unexpected reason: {other:?}"),
        }
        assert!(tracker.is_triggered());
        // Latched: further events do not trigger again until reset/arm.
        assert!(tracker.on_mouse_move(900, 900, false).is_none());
    }

    #[test]
    fn held_escape_key_repeat_does_not_count_as_double_escape() {
        let mut tracker = armed_tracker(KillSwitchConfig::default());

        // Held down with auto-repeat key-down events (no key-up between).
        assert!(tracker.on_key_event(true, true, false, 0).is_none());
        assert!(tracker.on_key_event(true, true, false, 500).is_none());
        assert!(tracker.on_key_event(true, true, false, 1_500).is_none());
        assert!(!tracker.is_triggered());

        // Released long after the first press: a new press is a fresh baseline.
        assert!(tracker.on_key_event(true, false, false, 1_600).is_none());
        assert!(tracker.on_key_event(true, true, false, 1_700).is_none());
        assert!(!tracker.is_triggered());
    }

    #[test]
    fn two_escape_presses_within_window_trigger() {
        let mut tracker = armed_tracker(KillSwitchConfig::default());

        assert!(tracker.on_key_event(true, true, false, 1_000).is_none());
        assert!(tracker.on_key_event(true, false, false, 1_050).is_none());
        assert_eq!(
            tracker.on_key_event(true, true, false, 1_500),
            Some(AbortReason::DoubleEsc)
        );
        assert!(tracker.is_triggered());
        // Boundary: exactly 1000 ms still counts.
        let mut boundary = armed_tracker(KillSwitchConfig::default());
        assert!(boundary.on_key_event(true, true, false, 0).is_none());
        assert!(boundary.on_key_event(true, false, false, 100).is_none());
        assert_eq!(
            boundary.on_key_event(true, true, false, 1_000),
            Some(AbortReason::DoubleEsc)
        );
    }

    #[test]
    fn escape_presses_spaced_beyond_window_do_not_trigger() {
        let mut tracker = armed_tracker(KillSwitchConfig::default());

        assert!(tracker.on_key_event(true, true, false, 0).is_none());
        assert!(tracker.on_key_event(true, false, false, 100).is_none());
        assert!(tracker.on_key_event(true, true, false, 1_001).is_none());
        assert!(!tracker.is_triggered());
    }

    #[test]
    fn double_escape_can_be_disabled_and_ignores_other_keys() {
        let config = KillSwitchConfig {
            double_esc_abort: false,
            ..KillSwitchConfig::default()
        };
        let mut disabled = armed_tracker(config);
        assert!(disabled.on_key_event(true, true, false, 0).is_none());
        assert!(disabled.on_key_event(true, false, false, 10).is_none());
        assert!(disabled.on_key_event(true, true, false, 20).is_none());
        assert!(!disabled.is_triggered());

        let mut tracker = armed_tracker(KillSwitchConfig::default());
        assert!(tracker.on_key_event(false, true, false, 0).is_none());
        assert!(tracker.on_key_event(false, false, false, 10).is_none());
        assert!(tracker.on_key_event(false, true, false, 20).is_none());
        assert!(!tracker.is_triggered());
    }

    #[test]
    fn injected_escape_events_do_not_affect_real_press_tracking() {
        let mut tracker = armed_tracker(KillSwitchConfig::default());
        assert!(tracker.on_key_event(true, true, false, 100).is_none());
        // Injected events in between are completely ignored.
        assert!(tracker.on_key_event(true, false, true, 110).is_none());
        assert!(tracker.on_key_event(true, true, true, 120).is_none());
        assert!(tracker.on_key_event(true, true, true, 130).is_none());
        assert!(tracker.on_key_event(true, false, false, 200).is_none());
        assert_eq!(
            tracker.on_key_event(true, true, false, 300),
            Some(AbortReason::DoubleEsc)
        );
    }
}
