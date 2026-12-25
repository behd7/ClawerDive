//! Smart FPS and verification-window frame scheduler.

use crate::diff::{compute_frame_diff, FrameDiffConfig, FrameDiffResult, FrameThumbnail};

/// Tunable scheduling and verification-window configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartFpsConfig {
    /// Static-screen keepalive frame rate.
    pub idle_fps: f64,
    /// Active interaction or detected-motion frame rate.
    pub active_fps: f64,
    /// Fallback verification checkpoints after a desktop action.
    pub verify_delays_ms: Vec<u64>,
    /// Length of the post-action verification observation window.
    pub verify_window_ms: u64,
    /// Minimum interval between verification-triggered encodes.
    pub verify_debounce_ms: u64,
    /// Short settle delay after an effect-changing frame before encoding.
    pub effect_settle_ms: u64,
    /// Maximum wait from first detected effect change until forced encode.
    pub effect_max_settle_ms: u64,
    /// Delay after an action before a small (typing-like) change is encoded.
    pub small_change_min_delay_ms: u64,
    /// Thumbnail difference thresholds.
    pub diff: FrameDiffConfig,
}

impl Default for SmartFpsConfig {
    fn default() -> Self {
        Self {
            idle_fps: 0.5,
            active_fps: 1.5,
            verify_delays_ms: vec![250, 700, 1400],
            verify_window_ms: 2000,
            verify_debounce_ms: 40,
            effect_settle_ms: 80,
            effect_max_settle_ms: 220,
            small_change_min_delay_ms: 130,
            diff: FrameDiffConfig::default(),
        }
    }
}

/// Why the scheduler decided to encode or skip a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameTriggerReason {
    Initial,
    Forced,
    VerifyChangeDetected,
    VerifyCheckpoint,
    MotionActive,
    IdleKeepalive,
    Skipped,
}

/// Scheduler decision for one sampled thumbnail.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameDecision {
    pub should_encode: bool,
    pub reason: FrameTriggerReason,
    pub diff: Option<FrameDiffResult>,
}

/// Stateful Smart FPS scheduler with block/baseline thumbnail tracking.
#[derive(Debug)]
pub struct SmartFpsScheduler {
    config: SmartFpsConfig,
    last_encoded_ms: Option<u64>,
    last_encoded_thumbnail: Option<FrameThumbnail>,
    action_at_ms: Option<u64>,
    action_seq: u64,
    next_checkpoint_index: usize,
    effect_first_change_ms: Option<u64>,
    effect_last_change_ms: Option<u64>,
    effect_emitted: bool,
    small_change_seen: bool,
    last_action_thumbnail: Option<FrameThumbnail>,
    active: bool,
}

impl SmartFpsScheduler {
    /// Create a scheduler starting idle with no baseline thumbnail.
    pub fn new(config: SmartFpsConfig) -> Self {
        Self {
            config,
            last_encoded_ms: None,
            last_encoded_thumbnail: None,
            action_at_ms: None,
            action_seq: 0,
            next_checkpoint_index: 0,
            effect_first_change_ms: None,
            effect_last_change_ms: None,
            effect_emitted: false,
            small_change_seen: false,
            last_action_thumbnail: None,
            active: false,
        }
    }

    /// Record the start of a desktop write action and restart its
    /// verification observation window/checkpoint sequence.
    pub fn notify_action(&mut self, now_ms: u64) {
        let next_seq = self.action_seq.wrapping_add(1);
        self.notify_action_with_seq(now_ms, next_seq);
    }

    /// Record an action start bound to an explicit generation/sequence id.
    pub fn notify_action_with_seq(&mut self, now_ms: u64, action_seq: u64) {
        self.action_seq = action_seq;
        self.action_at_ms = Some(now_ms);
        self.next_checkpoint_index = 0;
        self.effect_first_change_ms = None;
        self.effect_last_change_ms = None;
        self.effect_emitted = false;
        self.small_change_seen = false;
        self.last_action_thumbnail = self.last_encoded_thumbnail.clone();
    }

    /// Current action generation/sequence id.
    pub fn current_action_seq(&self) -> u64 {
        self.action_seq
    }

    /// Mark whether the session is in an active interaction state.
    pub fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    fn mark_encoded(&mut self, now_ms: u64, thumbnail: FrameThumbnail) {
        self.last_encoded_ms = Some(now_ms);
        self.last_encoded_thumbnail = Some(thumbnail);
    }

    fn advance_expired_checkpoints(&mut self, now_ms: u64) {
        let Some(action_at) = self.action_at_ms else {
            return;
        };
        while let Some(delay) = self.config.verify_delays_ms.get(self.next_checkpoint_index) {
            if now_ms >= action_at.saturating_add(*delay) {
                self.next_checkpoint_index += 1;
            } else {
                break;
            }
        }
    }

    /// Evaluate one thumbnail at `now_ms`, optionally forcing an encode.
    pub fn evaluate(
        &mut self,
        now_ms: u64,
        thumbnail: FrameThumbnail,
        forced: bool,
    ) -> FrameDecision {
        if self.last_encoded_thumbnail.is_none() {
            self.mark_encoded(now_ms, thumbnail);
            return FrameDecision {
                should_encode: true,
                reason: FrameTriggerReason::Initial,
                diff: None,
            };
        }

        let diff = self
            .last_encoded_thumbnail
            .as_ref()
            .and_then(|baseline| compute_frame_diff(baseline, &thumbnail, self.config.diff).ok());

        if forced {
            if self.action_at_ms.is_some() {
                self.effect_emitted = true;
            }
            self.advance_expired_checkpoints(now_ms);
            self.mark_encoded(now_ms, thumbnail);
            return FrameDecision {
                should_encode: true,
                reason: FrameTriggerReason::Forced,
                diff,
            };
        }

        if let Some(action_at) = self.action_at_ms {
            if now_ms >= action_at.saturating_add(self.config.verify_window_ms) {
                self.action_at_ms = None;
            } else if now_ms >= action_at {
                if !self.effect_emitted {
                    if self.effect_first_change_ms.is_some() {
                        let change_diff =
                            self.last_action_thumbnail.as_ref().and_then(|reference| {
                                compute_frame_diff(reference, &thumbnail, self.config.diff).ok()
                            });
                        if change_diff.is_some_and(|result| result.is_changed) {
                            self.effect_last_change_ms = Some(now_ms);
                            self.last_action_thumbnail = Some(thumbnail.clone());
                        }
                        let settle_due = self.effect_last_change_ms.is_some_and(|last| {
                            now_ms >= last.saturating_add(self.config.effect_settle_ms)
                        });
                        let max_due = self.effect_first_change_ms.is_some_and(|first| {
                            now_ms >= first.saturating_add(self.config.effect_max_settle_ms)
                        });
                        if settle_due || max_due {
                            self.effect_emitted = true;
                            self.advance_expired_checkpoints(now_ms);
                            self.mark_encoded(now_ms, thumbnail);
                            return FrameDecision {
                                should_encode: true,
                                reason: FrameTriggerReason::VerifyChangeDetected,
                                diff,
                            };
                        }
                        return FrameDecision {
                            should_encode: false,
                            reason: FrameTriggerReason::Skipped,
                            diff,
                        };
                    }
                    if diff.is_some_and(|result| result.is_changed) {
                        self.effect_first_change_ms = Some(now_ms);
                        self.effect_last_change_ms = Some(now_ms);
                        self.last_action_thumbnail = Some(thumbnail.clone());
                        if self.config.effect_settle_ms == 0 {
                            self.effect_emitted = true;
                            self.advance_expired_checkpoints(now_ms);
                            self.mark_encoded(now_ms, thumbnail);
                            return FrameDecision {
                                should_encode: true,
                                reason: FrameTriggerReason::VerifyChangeDetected,
                                diff,
                            };
                        }
                        return FrameDecision {
                            should_encode: false,
                            reason: FrameTriggerReason::Skipped,
                            diff,
                        };
                    }
                    if diff.is_some_and(|result| result.changed_pixels >= 1) {
                        self.small_change_seen = true;
                    }
                    if self.small_change_seen
                        && now_ms >= action_at.saturating_add(self.config.small_change_min_delay_ms)
                    {
                        self.effect_emitted = true;
                        self.advance_expired_checkpoints(now_ms);
                        self.mark_encoded(now_ms, thumbnail);
                        return FrameDecision {
                            should_encode: true,
                            reason: FrameTriggerReason::VerifyChangeDetected,
                            diff,
                        };
                    }
                    if let Some(delay) =
                        self.config.verify_delays_ms.get(self.next_checkpoint_index)
                    {
                        if now_ms >= action_at.saturating_add(*delay) {
                            self.effect_emitted = true;
                            self.advance_expired_checkpoints(now_ms);
                            self.mark_encoded(now_ms, thumbnail);
                            return FrameDecision {
                                should_encode: true,
                                reason: FrameTriggerReason::VerifyCheckpoint,
                                diff,
                            };
                        }
                    }
                    return FrameDecision {
                        should_encode: false,
                        reason: FrameTriggerReason::Skipped,
                        diff,
                    };
                }
                if let Some(result) = diff {
                    if result.is_changed {
                        let debounce_ok = self.last_encoded_ms.is_none_or(|last| {
                            now_ms.saturating_sub(last) >= self.config.verify_debounce_ms
                        });
                        if debounce_ok {
                            self.advance_expired_checkpoints(now_ms);
                            self.mark_encoded(now_ms, thumbnail);
                            return FrameDecision {
                                should_encode: true,
                                reason: FrameTriggerReason::VerifyChangeDetected,
                                diff: Some(result),
                            };
                        }
                    }
                }
                if let Some(delay) = self.config.verify_delays_ms.get(self.next_checkpoint_index) {
                    if now_ms >= action_at.saturating_add(*delay) {
                        self.advance_expired_checkpoints(now_ms);
                        self.mark_encoded(now_ms, thumbnail);
                        return FrameDecision {
                            should_encode: true,
                            reason: FrameTriggerReason::VerifyCheckpoint,
                            diff,
                        };
                    }
                }
                return FrameDecision {
                    should_encode: false,
                    reason: FrameTriggerReason::Skipped,
                    diff,
                };
            }
        }

        let changed = diff.is_some_and(|result| result.is_changed);
        let use_active_rate = self.active || changed;
        let fps = if use_active_rate {
            self.config.active_fps
        } else {
            self.config.idle_fps
        };
        let interval_ms = if fps.is_finite() && fps > 0.0 {
            1000.0 / fps
        } else {
            f64::INFINITY
        };
        let elapsed_ms = self
            .last_encoded_ms
            .map_or(f64::INFINITY, |last| now_ms.saturating_sub(last) as f64);
        if elapsed_ms >= interval_ms {
            self.mark_encoded(now_ms, thumbnail);
            FrameDecision {
                should_encode: true,
                reason: if use_active_rate {
                    FrameTriggerReason::MotionActive
                } else {
                    FrameTriggerReason::IdleKeepalive
                },
                diff,
            }
        } else {
            FrameDecision {
                should_encode: false,
                reason: FrameTriggerReason::Skipped,
                diff,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH};

    fn thumb(fill: u8) -> FrameThumbnail {
        FrameThumbnail {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            luma: vec![fill; THUMBNAIL_WIDTH * THUMBNAIL_HEIGHT],
        }
    }

    fn changed_thumb(fill: u8, block_fill: u8) -> FrameThumbnail {
        let mut luma = vec![fill; THUMBNAIL_WIDTH * THUMBNAIL_HEIGHT];
        for y in 0..THUMBNAIL_HEIGHT / 2 {
            for x in 0..THUMBNAIL_WIDTH / 2 {
                luma[y * THUMBNAIL_WIDTH + x] = block_fill;
            }
        }
        FrameThumbnail {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            luma,
        }
    }

    fn fast_config() -> SmartFpsConfig {
        SmartFpsConfig {
            idle_fps: 1.0,
            active_fps: 2.0,
            ..SmartFpsConfig::default()
        }
    }

    fn immediate_effect_config() -> SmartFpsConfig {
        SmartFpsConfig {
            effect_settle_ms: 0,
            ..fast_config()
        }
    }

    fn two_pixel_thumb(base: u8, changed: u8) -> FrameThumbnail {
        let mut luma = vec![base; THUMBNAIL_WIDTH * THUMBNAIL_HEIGHT];
        luma[0] = changed;
        luma[1] = changed;
        FrameThumbnail {
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            luma,
        }
    }

    #[test]
    fn first_frame_is_initial_and_sets_baseline() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        let decision = scheduler.evaluate(100, thumb(10), false);
        assert!(decision.should_encode);
        assert_eq!(decision.reason, FrameTriggerReason::Initial);
        assert!(decision.diff.is_none());
        let skipped = scheduler.evaluate(150, thumb(10), false);
        assert!(!skipped.should_encode);
        assert_eq!(skipped.reason, FrameTriggerReason::Skipped);
    }

    #[test]
    fn forced_always_encodes_with_diff() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        scheduler.evaluate(0, thumb(10), false);
        let decision = scheduler.evaluate(15, changed_thumb(10, 200), true);
        assert!(decision.should_encode);
        assert_eq!(decision.reason, FrameTriggerReason::Forced);
        assert!(decision.diff.is_some_and(|result| result.is_changed));
    }

    #[test]
    fn idle_static_screen_drops_to_idle_fps() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        scheduler.evaluate(0, thumb(10), false);
        assert_eq!(
            scheduler.evaluate(500, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        assert_eq!(
            scheduler.evaluate(999, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        let due = scheduler.evaluate(1000, thumb(10), false);
        assert!(due.should_encode);
        assert_eq!(due.reason, FrameTriggerReason::IdleKeepalive);
        assert_eq!(
            scheduler.evaluate(1500, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        assert_eq!(
            scheduler.evaluate(2000, thumb(10), false).reason,
            FrameTriggerReason::IdleKeepalive
        );
    }

    #[test]
    fn active_state_uses_active_fps_even_when_static() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        scheduler.set_active(true);
        scheduler.evaluate(0, thumb(10), false);
        assert_eq!(
            scheduler.evaluate(499, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        let due = scheduler.evaluate(500, thumb(10), false);
        assert!(due.should_encode);
        assert_eq!(due.reason, FrameTriggerReason::MotionActive);
        assert_eq!(
            scheduler.evaluate(999, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        assert_eq!(
            scheduler.evaluate(1000, thumb(10), false).reason,
            FrameTriggerReason::MotionActive
        );
    }

    #[test]
    fn detected_motion_uses_active_fps_while_idle() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        scheduler.evaluate(0, thumb(10), false);
        let early = scheduler.evaluate(499, changed_thumb(10, 120), false);
        assert!(!early.should_encode);
        assert!(early.diff.is_some_and(|result| result.is_changed));
        let due = scheduler.evaluate(500, changed_thumb(10, 120), false);
        assert!(due.should_encode);
        assert_eq!(due.reason, FrameTriggerReason::MotionActive);
        assert!(due.diff.is_some_and(|result| result.is_changed));
    }

    #[test]
    fn verify_change_detected_immediately_and_respects_debounce() {
        let mut scheduler = SmartFpsScheduler::new(immediate_effect_config());
        scheduler.evaluate(0, thumb(10), false);
        scheduler.notify_action(100);
        let immediate = scheduler.evaluate(130, thumb(150), false);
        assert!(immediate.should_encode);
        assert_eq!(immediate.reason, FrameTriggerReason::VerifyChangeDetected);
        // Same baseline after first encode; a fresh change only 20ms later is
        // suppressed by verify_debounce_ms = 40.
        let debounced = scheduler.evaluate(150, thumb(210), false);
        assert!(!debounced.should_encode);
        assert_eq!(debounced.reason, FrameTriggerReason::Skipped);
        assert!(debounced.diff.is_some_and(|result| result.is_changed));
        let after_debounce = scheduler.evaluate(170, thumb(210), false);
        assert!(after_debounce.should_encode);
        assert_eq!(
            after_debounce.reason,
            FrameTriggerReason::VerifyChangeDetected
        );
    }

    #[test]
    fn verify_static_screen_falls_back_to_checkpoints() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        scheduler.evaluate(0, thumb(10), false);
        scheduler.notify_action(500);
        assert_eq!(
            scheduler.evaluate(700, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        let first = scheduler.evaluate(750, thumb(10), false);
        assert!(first.should_encode);
        assert_eq!(first.reason, FrameTriggerReason::VerifyCheckpoint);
        assert_eq!(
            scheduler.evaluate(800, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        assert_eq!(
            scheduler.evaluate(1200, thumb(10), false).reason,
            FrameTriggerReason::VerifyCheckpoint
        );
        assert_eq!(
            scheduler.evaluate(1900, thumb(10), false).reason,
            FrameTriggerReason::VerifyCheckpoint
        );
        assert_eq!(
            scheduler.evaluate(2100, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        assert_eq!(
            scheduler.evaluate(2501, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
    }

    #[test]
    fn verify_change_advances_expired_checkpoints_without_duplicates() {
        let mut scheduler = SmartFpsScheduler::new(immediate_effect_config());
        scheduler.evaluate(0, thumb(10), false);
        scheduler.notify_action(1000);
        assert_eq!(
            scheduler.evaluate(1200, thumb(10), false).reason,
            FrameTriggerReason::Skipped
        );
        let changed = scheduler.evaluate(1300, thumb(150), false);
        assert_eq!(changed.reason, FrameTriggerReason::VerifyChangeDetected);
        // The 250ms checkpoint was already passed at 1250ms, so 1400ms must
        // not emit a duplicate checkpoint; 1700ms is the next pending one.
        assert_eq!(
            scheduler.evaluate(1400, thumb(150), false).reason,
            FrameTriggerReason::Skipped
        );
        let next = scheduler.evaluate(1700, thumb(150), false);
        assert!(next.should_encode);
        assert_eq!(next.reason, FrameTriggerReason::VerifyCheckpoint);
    }

    #[test]
    fn defaults_match_phase_2b_contract() {
        let config = SmartFpsConfig::default();
        assert_eq!(config.idle_fps, 0.5);
        assert_eq!(config.active_fps, 1.5);
        assert_eq!(config.verify_delays_ms, vec![250, 700, 1400]);
        assert_eq!(config.verify_window_ms, 2000);
        assert_eq!(config.verify_debounce_ms, 40);
        assert_eq!(config.effect_settle_ms, 80);
        assert_eq!(config.effect_max_settle_ms, 220);
        assert_eq!(config.small_change_min_delay_ms, 130);
    }

    #[test]
    fn effect_change_settles_before_encoding() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        scheduler.evaluate(0, thumb(10), false);
        scheduler.notify_action(100);
        let first = scheduler.evaluate(120, changed_thumb(10, 150), false);
        assert!(!first.should_encode, "must not encode immediately at +20ms");
        assert!(first.diff.is_some_and(|result| result.is_changed));
        let still_settling = scheduler.evaluate(170, changed_thumb(10, 150), false);
        assert!(!still_settling.should_encode);
        let settled = scheduler.evaluate(200, changed_thumb(10, 150), false);
        assert!(settled.should_encode);
        assert_eq!(settled.reason, FrameTriggerReason::VerifyChangeDetected);
        assert!(settled.diff.is_some_and(|result| result.is_changed));
    }

    #[test]
    fn continuous_animation_is_capped_by_effect_max_settle() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        scheduler.evaluate(0, thumb(10), false);
        scheduler.notify_action(100);
        for step in 0..9 {
            let now = 120 + step * 30;
            let fill = 20u8.saturating_add((step as u8 + 1) * 20);
            let decision = scheduler.evaluate(now, changed_thumb(10, fill), false);
            if step < 8 {
                assert!(!decision.should_encode, "unexpected early encode at {now}");
            } else {
                assert!(decision.should_encode, "should force encode by max settle");
                assert_eq!(decision.reason, FrameTriggerReason::VerifyChangeDetected);
            }
        }
    }

    #[test]
    fn small_two_pixel_change_encodes_after_min_delay() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        scheduler.evaluate(0, thumb(10), false);
        scheduler.notify_action(500);
        let at_40ms = scheduler.evaluate(540, two_pixel_thumb(10, 200), false);
        assert!(!at_40ms.should_encode);
        assert!(at_40ms
            .diff
            .is_some_and(|result| { !result.is_changed && result.changed_pixels == 2 }));
        let at_129ms = scheduler.evaluate(629, two_pixel_thumb(10, 200), false);
        assert!(!at_129ms.should_encode);
        let at_130ms = scheduler.evaluate(630, two_pixel_thumb(10, 200), false);
        assert!(at_130ms.should_encode);
        assert_eq!(at_130ms.reason, FrameTriggerReason::VerifyChangeDetected);
        assert!(at_130ms
            .diff
            .is_some_and(|result| result.changed_pixels == 2));
    }

    #[test]
    fn action_sequence_tracking_is_reset_and_exposed() {
        let mut scheduler = SmartFpsScheduler::new(fast_config());
        assert_eq!(scheduler.current_action_seq(), 0);
        scheduler.notify_action(100);
        assert_eq!(scheduler.current_action_seq(), 1);
        scheduler.notify_action(200);
        assert_eq!(scheduler.current_action_seq(), 2);
        scheduler.notify_action_with_seq(300, 42);
        assert_eq!(scheduler.current_action_seq(), 42);
        scheduler.notify_action(400);
        assert_eq!(scheduler.current_action_seq(), 43);
    }
}
