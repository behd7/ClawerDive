//! Platform-independent overlay scene model and animation engine.
//!
//! `OverlayScene` is pure logic (no Win32 dependencies) so ripple/highlight/
//! cursor animation timing, capacity limits and negative-origin coordinate
//! conversion can be tested on every platform.

use crate::coords::{MonitorRect, PhysicalPoint, VirtualDesktopRect};
use crate::error::WindowsError;

/// Maximum simultaneous click ripples retained by [`OverlayScene`].
pub const MAX_RIPPLES: usize = 16;
/// Maximum simultaneous target highlights retained by [`OverlayScene`].
pub const MAX_HIGHLIGHTS: usize = 8;
/// Maximum number of trail dots emitted for cursor movement.
pub const MAX_TRAIL_DOTS: usize = 16;
/// Initial click ripple radius in physical/local pixels.
pub const RIPPLE_START_RADIUS: f32 = 10.0;
/// Final click ripple radius before expiry in physical/local pixels.
pub const RIPPLE_END_RADIUS: f32 = 64.0;

const TRAIL_SAMPLE_COUNT: usize = 16;
const TRAIL_START_RADIUS: f32 = 2.5;
const TRAIL_END_RADIUS: f32 = 8.5;
const TRAIL_START_ALPHA: f32 = 0.25;
const TRAIL_END_ALPHA: f32 = 0.92;
const CURSOR_HOLD_FADE_MS: f32 = 250.0;

/// Straight-alpha RGBA color used by overlay primitives.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayColor {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl OverlayColor {
    pub const CLICK_RIPPLE_CYAN: Self = Self {
        r: 0.10,
        g: 0.82,
        b: 0.95,
        a: 0.95,
    };
    pub const HIGHLIGHT_BLUE: Self = Self {
        r: 0.16,
        g: 0.52,
        b: 1.0,
        a: 0.92,
    };
    pub const HIGH_RISK_RED: Self = Self {
        r: 1.0,
        g: 0.22,
        b: 0.18,
        a: 0.95,
    };
}

/// Imperative commands emitted to an overlay controller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OverlayCommand {
    ShowClickRipple {
        point: PhysicalPoint,
        duration_ms: u64,
        color: OverlayColor,
    },
    ShowTargetHighlight {
        bounds: MonitorRect,
        is_high_risk: bool,
        duration_ms: u64,
    },
    MoveCursor {
        from: Option<PhysicalPoint>,
        to: PhysicalPoint,
        duration_ms: u64,
        hold_ms: u64,
    },
    Clear,
    Shutdown,
}

/// Platform abstraction over an overlay window/controller.
pub trait OverlayController: Send + Sync {
    fn send(&self, command: OverlayCommand) -> Result<(), WindowsError>;
    fn is_capture_excluded(&self) -> bool;
    fn shutdown(&self);
}

/// No-op controller for tests or headless environments.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopOverlayController;

impl OverlayController for NoopOverlayController {
    fn send(&self, _command: OverlayCommand) -> Result<(), WindowsError> {
        Ok(())
    }

    fn is_capture_excluded(&self) -> bool {
        // No window is ever created, so nothing can leak into capture.
        true
    }

    fn shutdown(&self) {}
}

/// One rendered click ripple in window-local logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RipplePrimitive {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub color: OverlayColor,
    pub alpha: f32,
}

/// One rendered target highlight rectangle in window-local logical coords.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HighlightPrimitive {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub color: OverlayColor,
    pub alpha: f32,
    pub is_high_risk: bool,
}

/// Virtual mouse cursor arrow tip in window-local logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorPrimitive {
    pub x: f32,
    pub y: f32,
    pub alpha: f32,
}

/// One fading trail dot behind a moving virtual cursor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrailDotPrimitive {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub alpha: f32,
}

/// One control point of the continuous comet trail path, ordered from the
/// movement start anchor to the current cursor tip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrailPoint {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub alpha: f32,
}

/// Immutable snapshot consumed by the renderer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayRenderList {
    pub ripples: Vec<RipplePrimitive>,
    pub highlights: Vec<HighlightPrimitive>,
    pub cursor: Option<CursorPrimitive>,
    pub trail: Vec<TrailDotPrimitive>,
    pub trail_path: Vec<TrailPoint>,
}

#[derive(Debug, Clone, Copy)]
struct RippleState {
    point: PhysicalPoint,
    start_ms: u64,
    duration_ms: u64,
    color: OverlayColor,
}

#[derive(Debug, Clone, Copy)]
struct HighlightState {
    bounds: MonitorRect,
    start_ms: u64,
    duration_ms: u64,
    is_high_risk: bool,
}

#[derive(Debug, Clone, Copy)]
struct CursorState {
    /// Physical-desktop floating start position (allows seamless handoff from
    /// a previous eased position before rounding).
    start: (f32, f32),
    target: (f32, f32),
    start_ms: u64,
    duration_ms: u64,
    hold_ms: u64,
    /// Direct appearances (no previous cursor and no explicit `from`) do not
    /// generate a trail.
    sliding: bool,
}

impl CursorState {
    fn total_ms(&self) -> u64 {
        self.duration_ms.saturating_add(self.hold_ms)
    }

    fn expiry_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.total_ms())
    }

    fn progress(&self, now_ms: u64) -> f32 {
        if self.duration_ms == 0 {
            1.0
        } else {
            progress(now_ms, self.start_ms, self.duration_ms)
        }
    }

    fn position_at(&self, now_ms: u64) -> (f32, f32) {
        let t = self.progress(now_ms);
        let eased = 1.0 - (1.0 - t).powi(3);
        (
            self.start.0 + (self.target.0 - self.start.0) * eased,
            self.start.1 + (self.target.1 - self.start.1) * eased,
        )
    }

    fn alpha_at(&self, now_ms: u64) -> f32 {
        let elapsed = now_ms.saturating_sub(self.start_ms);
        let total = self.total_ms();
        if elapsed >= total {
            return 0.0;
        }
        if self.hold_ms == 0 {
            return 1.0;
        }
        let hold_remaining = if elapsed <= self.duration_ms {
            self.hold_ms as f32
        } else {
            (total - elapsed) as f32
        };
        let fade_window = CURSOR_HOLD_FADE_MS.min(self.hold_ms as f32).max(1.0);
        if hold_remaining >= fade_window {
            1.0
        } else {
            (hold_remaining / fade_window).clamp(0.0, 1.0)
        }
    }
}

/// Bounded animation scene for click ripples, target highlights and the
/// virtual cursor arrow with its fading trail.
#[derive(Debug, Clone)]
pub struct OverlayScene {
    desktop: VirtualDesktopRect,
    ripples: Vec<RippleState>,
    highlights: Vec<HighlightState>,
    cursor: Option<CursorState>,
}

impl OverlayScene {
    /// Create an empty scene whose local origin is the virtual desktop origin.
    pub fn new(desktop: VirtualDesktopRect) -> Self {
        Self {
            desktop,
            ripples: Vec::new(),
            highlights: Vec::new(),
            cursor: None,
        }
    }

    /// Current virtual desktop bounds used for local coordinate conversion.
    pub fn desktop(&self) -> VirtualDesktopRect {
        self.desktop
    }

    /// Apply a controller command at monotonic timestamp `now_ms`.
    pub fn push_command(&mut self, command: OverlayCommand, now_ms: u64) {
        match command {
            OverlayCommand::ShowClickRipple {
                point,
                duration_ms,
                color,
            } => {
                if self.ripples.len() >= MAX_RIPPLES {
                    self.ripples.remove(0);
                }
                self.ripples.push(RippleState {
                    point,
                    start_ms: now_ms,
                    duration_ms: duration_ms.max(1),
                    color,
                });
            }
            OverlayCommand::ShowTargetHighlight {
                bounds,
                is_high_risk,
                duration_ms,
            } => {
                if self.highlights.len() >= MAX_HIGHLIGHTS {
                    self.highlights.remove(0);
                }
                self.highlights.push(HighlightState {
                    bounds,
                    start_ms: now_ms,
                    duration_ms: duration_ms.max(1),
                    is_high_risk,
                });
            }
            OverlayCommand::MoveCursor {
                from,
                to,
                duration_ms,
                hold_ms,
            } => {
                let previous = self.cursor.filter(|previous| now_ms < previous.expiry_ms());
                let target = (to.x as f32, to.y as f32);
                let (start, direct) = match (from, previous) {
                    (Some(point), _) => ((point.x as f32, point.y as f32), false),
                    (None, Some(previous)) => (previous.position_at(now_ms), false),
                    (None, None) => (target, true),
                };
                self.cursor = Some(CursorState {
                    start,
                    target,
                    start_ms: now_ms,
                    duration_ms: if direct { 0 } else { duration_ms },
                    hold_ms,
                    sliding: !direct,
                });
            }
            OverlayCommand::Clear | OverlayCommand::Shutdown => {
                self.ripples.clear();
                self.highlights.clear();
                self.cursor = None;
            }
        }
    }

    /// Drop expired primitives and compute the current render list.
    pub fn step(&mut self, now_ms: u64) -> OverlayRenderList {
        self.ripples
            .retain(|ripple| now_ms < ripple.start_ms.saturating_add(ripple.duration_ms));
        self.highlights
            .retain(|highlight| now_ms < highlight.start_ms.saturating_add(highlight.duration_ms));
        if let Some(cursor) = self.cursor {
            if now_ms >= cursor.expiry_ms() {
                self.cursor = None;
            }
        }

        let origin_x = self.desktop.left as f32;
        let origin_y = self.desktop.top as f32;
        let ripples = self
            .ripples
            .iter()
            .map(|ripple| {
                let progress = progress(now_ms, ripple.start_ms, ripple.duration_ms);
                let eased = 1.0 - (1.0 - progress).powi(3);
                let radius =
                    RIPPLE_START_RADIUS + (RIPPLE_END_RADIUS - RIPPLE_START_RADIUS) * eased;
                RipplePrimitive {
                    x: ripple.point.x as f32 - origin_x,
                    y: ripple.point.y as f32 - origin_y,
                    radius,
                    color: ripple.color,
                    alpha: (ripple.color.a * (1.0 - progress)).clamp(0.0, 1.0),
                }
            })
            .collect();
        let highlights = self
            .highlights
            .iter()
            .map(|highlight| {
                let progress = progress(now_ms, highlight.start_ms, highlight.duration_ms);
                let color = if highlight.is_high_risk {
                    OverlayColor::HIGH_RISK_RED
                } else {
                    OverlayColor::HIGHLIGHT_BLUE
                };
                HighlightPrimitive {
                    x: highlight.bounds.origin_x as f32 - origin_x,
                    y: highlight.bounds.origin_y as f32 - origin_y,
                    width: highlight.bounds.width as f32,
                    height: highlight.bounds.height as f32,
                    color,
                    alpha: (color.a * (1.0 - progress)).clamp(0.0, 1.0),
                    is_high_risk: highlight.is_high_risk,
                }
            })
            .collect();

        let (cursor, trail, trail_path) = if let Some(state) = self.cursor {
            let (cx, cy) = state.position_at(now_ms);
            let alpha = state.alpha_at(now_ms);
            let primitive = Some(CursorPrimitive {
                x: cx - origin_x,
                y: cy - origin_y,
                alpha,
            });
            let mut dots = Vec::new();
            let mut path = Vec::new();
            if state.sliding && alpha > 0.001 {
                let dx = cx - state.start.0;
                let dy = cy - state.start.1;
                let distance = (dx * dx + dy * dy).sqrt();
                if distance > 0.75 {
                    let count = TRAIL_SAMPLE_COUNT.clamp(2, MAX_TRAIL_DOTS);
                    // Uniform 16-point control polyline from the start anchor
                    // to the current cursor position; radius and alpha taper
                    // smoothly from start to tip and stay visible during hold.
                    for index in 0..count {
                        let frac = index as f32 / (count - 1) as f32;
                        let px = state.start.0 + dx * frac;
                        let py = state.start.1 + dy * frac;
                        let radius =
                            TRAIL_START_RADIUS + (TRAIL_END_RADIUS - TRAIL_START_RADIUS) * frac;
                        let base_alpha =
                            TRAIL_START_ALPHA + (TRAIL_END_ALPHA - TRAIL_START_ALPHA) * frac;
                        path.push(TrailPoint {
                            x: px - origin_x,
                            y: py - origin_y,
                            radius,
                            alpha: (base_alpha * alpha).clamp(0.0, 0.92),
                        });
                    }
                    // Legacy dot list remains newest-to-oldest for consumers
                    // and tests that inspect per-dot taper ordering.
                    for point in path.iter().rev() {
                        dots.push(TrailDotPrimitive {
                            x: point.x,
                            y: point.y,
                            radius: point.radius,
                            alpha: point.alpha,
                        });
                    }
                }
            }
            (primitive, dots, path)
        } else {
            (None, Vec::new(), Vec::new())
        };

        OverlayRenderList {
            ripples,
            highlights,
            cursor,
            trail,
            trail_path,
        }
    }

    /// Whether any primitive still needs periodic repaints.
    pub fn has_active_animations(&self) -> bool {
        !self.ripples.is_empty() || !self.highlights.is_empty() || self.cursor.is_some()
    }
}

fn progress(now_ms: u64, start_ms: u64, duration_ms: u64) -> f32 {
    let elapsed = now_ms.saturating_sub(start_ms);
    let progress = elapsed as f32 / duration_ms as f32;
    progress.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop() -> VirtualDesktopRect {
        VirtualDesktopRect {
            left: -1920,
            top: -100,
            width: 3840,
            height: 1200,
        }
    }

    #[test]
    fn ripple_radius_increases_and_alpha_fades_monotonically() {
        let mut scene = OverlayScene::new(desktop());
        scene.push_command(
            OverlayCommand::ShowClickRipple {
                point: PhysicalPoint { x: -1000, y: -20 },
                duration_ms: 100,
                color: OverlayColor::CLICK_RIPPLE_CYAN,
            },
            1000,
        );
        let start = scene.step(1000);
        assert_eq!(start.ripples.len(), 1);
        let first = start.ripples[0];
        assert_eq!(first.x, 920.0);
        assert_eq!(first.y, 80.0);
        assert!((first.radius - RIPPLE_START_RADIUS).abs() < 1e-4);
        assert!((first.alpha - OverlayColor::CLICK_RIPPLE_CYAN.a).abs() < 1e-4);

        let middle = scene.step(1050);
        let mid = middle.ripples[0];
        assert!(mid.radius > first.radius);
        assert!(mid.radius < RIPPLE_END_RADIUS);
        assert!(mid.alpha < first.alpha);
        assert!(mid.alpha > 0.0);

        let late = scene.step(1099);
        let last = late.ripples[0];
        assert!(last.radius > mid.radius);
        assert!(last.radius <= RIPPLE_END_RADIUS);
        assert!(last.alpha < mid.alpha);

        let expired = scene.step(1100);
        assert!(expired.ripples.is_empty());
        assert!(!scene.has_active_animations());
    }

    #[test]
    fn highlight_uses_negative_origin_desktop_local_coordinates_and_colors() {
        let mut scene = OverlayScene::new(desktop());
        scene.push_command(
            OverlayCommand::ShowTargetHighlight {
                bounds: MonitorRect {
                    origin_x: -1920,
                    origin_y: -100,
                    width: 300,
                    height: 200,
                },
                is_high_risk: false,
                duration_ms: 50,
            },
            2000,
        );
        scene.push_command(
            OverlayCommand::ShowTargetHighlight {
                bounds: MonitorRect {
                    origin_x: -500,
                    origin_y: 50,
                    width: 120,
                    height: 80,
                },
                is_high_risk: true,
                duration_ms: 50,
            },
            2000,
        );
        let rendered = scene.step(2000);
        assert_eq!(rendered.highlights.len(), 2);
        assert_eq!(
            (rendered.highlights[0].x, rendered.highlights[0].y),
            (0.0, 0.0)
        );
        assert_eq!(rendered.highlights[0].color, OverlayColor::HIGHLIGHT_BLUE);
        assert!(!rendered.highlights[0].is_high_risk);
        assert_eq!(
            (rendered.highlights[1].x, rendered.highlights[1].y),
            (1420.0, 150.0)
        );
        assert_eq!(rendered.highlights[1].color, OverlayColor::HIGH_RISK_RED);
        assert!(rendered.highlights[1].is_high_risk);

        let late = scene.step(2025);
        assert!(late.highlights[0].alpha < rendered.highlights[0].alpha);
        let expired = scene.step(2050);
        assert!(expired.highlights.is_empty());
        assert!(!scene.has_active_animations());
    }

    #[test]
    fn move_cursor_ease_out_cubic_trail_and_negative_origin() {
        let mut scene = OverlayScene::new(desktop());
        scene.push_command(
            OverlayCommand::MoveCursor {
                from: Some(PhysicalPoint { x: -1920, y: -100 }),
                to: PhysicalPoint { x: -960, y: 500 },
                duration_ms: 100,
                hold_ms: 100,
            },
            1000,
        );
        let start = scene.step(1000);
        let cursor = start.cursor.expect("cursor at start");
        assert!((cursor.x - 0.0).abs() < 1e-4);
        assert!((cursor.y - 0.0).abs() < 1e-4);
        assert!((cursor.alpha - 1.0).abs() < 1e-4);

        let middle = scene.step(1050);
        let mid = middle.cursor.expect("cursor at midpoint");
        // t=0.5 -> ease-out cubic = 1 - 0.5^3 = 0.875
        assert!((mid.x - 960.0 * 0.875).abs() < 1e-3);
        assert!((mid.y - 600.0 * 0.875).abs() < 1e-3);
        assert_eq!(mid.x, 840.0);
        assert_eq!(mid.y, 525.0);
        assert!(!middle.trail.is_empty());
        assert!(middle.trail.len() <= MAX_TRAIL_DOTS);
        assert!(middle.trail[0].alpha > middle.trail[middle.trail.len() - 1].alpha);
        assert!(middle.trail[0].radius > middle.trail[middle.trail.len() - 1].radius);
        assert!(middle.trail.iter().all(|dot| dot.alpha > 0.0));
        assert!(middle.trail.iter().all(|dot| dot.x >= 0.0 && dot.y >= 0.0));
        assert_eq!(middle.trail_path.len(), 16);
        let path_start = middle.trail_path[0];
        let path_tip = middle.trail_path[middle.trail_path.len() - 1];
        assert!(path_start.x.abs() < 1e-3 && path_start.y.abs() < 1e-3);
        assert!((path_start.radius - 2.5).abs() < 1e-4);
        assert!((path_start.alpha - 0.25).abs() < 1e-4);
        assert!((path_tip.x - mid.x).abs() < 1e-3 && (path_tip.y - mid.y).abs() < 1e-3);
        assert!((path_tip.radius - 8.5).abs() < 1e-3);
        assert!((path_tip.alpha - 0.92).abs() < 1e-3);
        assert!(path_tip.radius > path_start.radius);
        assert!(path_tip.alpha > path_start.alpha);

        let arrived = scene.step(1100);
        let end = arrived.cursor.expect("cursor at arrival");
        assert!((end.x - 960.0).abs() < 1e-3);
        assert!((end.y - 600.0).abs() < 1e-3);
        assert!((end.alpha - 1.0).abs() < 1e-4);
        assert!(!arrived.trail.is_empty());
        assert_eq!(arrived.trail_path.len(), 16);
    }

    #[test]
    fn trail_path_has_16_tapered_points_and_remains_during_hold() {
        let mut scene = OverlayScene::new(VirtualDesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        });
        scene.push_command(
            OverlayCommand::MoveCursor {
                from: Some(PhysicalPoint { x: 100, y: 100 }),
                to: PhysicalPoint { x: 700, y: 100 },
                duration_ms: 360,
                hold_ms: 1300,
            },
            0,
        );
        let during = scene.step(180);
        assert_eq!(during.trail_path.len(), 16);
        let first = during.trail_path[0];
        let last = during.trail_path[during.trail_path.len() - 1];
        assert!((first.x - 100.0).abs() < 1e-3);
        assert!((first.radius - 2.5).abs() < 1e-4);
        assert!((first.alpha - 0.25).abs() < 1e-4);
        assert!((last.radius - 8.5).abs() < 1e-4);
        assert!((last.alpha - 0.92).abs() < 1e-4);
        // Radius/alpha grow monotonically from the start anchor to the tip.
        for pair in during.trail_path.windows(2) {
            assert!(pair[1].radius > pair[0].radius);
            assert!(pair[1].alpha > pair[0].alpha);
        }
        let hold_start = scene.step(360);
        assert_eq!(hold_start.trail_path.len(), 16);
        let hold_end = scene.step(900);
        assert_eq!(hold_end.trail_path.len(), 16);
        assert!((hold_end.trail_path[0].alpha - 0.25).abs() < 1e-4);
        assert!((hold_end.trail_path[15].alpha - 0.92).abs() < 1e-4);
        let fade_start = scene.step(1500);
        assert!(fade_start.trail_path[15].alpha < 0.92);
        assert!(fade_start.trail_path[15].alpha > 0.0);
        let expired = scene.step(1660);
        assert!(expired.trail_path.is_empty());
        assert!(expired.trail.is_empty());
    }

    #[test]
    fn move_cursor_hold_fades_and_then_expires() {
        let mut scene = OverlayScene::new(VirtualDesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        });
        scene.push_command(
            OverlayCommand::MoveCursor {
                from: Some(PhysicalPoint { x: 100, y: 100 }),
                to: PhysicalPoint { x: 500, y: 100 },
                duration_ms: 100,
                hold_ms: 300,
            },
            0,
        );
        // Arrival at 100ms; hold runs until 400ms; last 250ms fades.
        let arrived = scene.step(100);
        assert!(!arrived.trail.is_empty());
        assert_eq!(arrived.trail_path.len(), 16);
        let hold_mid = scene.step(250);
        let mid_alpha = hold_mid.cursor.expect("cursor during fade").alpha;
        assert!((mid_alpha - 0.6).abs() < 0.02);
        assert_eq!(hold_mid.trail_path.len(), 16);
        assert!(hold_mid.trail_path.iter().all(|point| point.alpha > 0.0));
        assert!((hold_mid.trail_path[0].alpha - 0.25 * mid_alpha).abs() < 0.02);
        let almost = scene.step(399);
        let late = almost.cursor.expect("cursor near expiry");
        assert!(late.alpha > 0.0 && late.alpha < 0.02);
        assert!(almost.trail.iter().all(|dot| dot.alpha < 0.03));
        assert!(almost.trail_path.iter().all(|point| point.alpha < 0.03));
        assert!(scene.has_active_animations());

        let expired = scene.step(400);
        assert!(expired.cursor.is_none());
        assert!(expired.trail.is_empty());
        assert!(expired.trail_path.is_empty());
        assert!(!scene.has_active_animations());
    }

    #[test]
    fn move_cursor_without_from_chains_active_position_or_appears_directly() {
        let mut scene = OverlayScene::new(VirtualDesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        });
        scene.push_command(
            OverlayCommand::MoveCursor {
                from: Some(PhysicalPoint { x: 0, y: 0 }),
                to: PhysicalPoint { x: 100, y: 0 },
                duration_ms: 100,
                hold_ms: 500,
            },
            0,
        );
        let first_mid = scene.step(50);
        let pos_x = first_mid.cursor.expect("first cursor").x;
        assert!((pos_x - 87.5).abs() < 1e-3);

        // from=None while cursor is still active: slide from current eased pos.
        scene.push_command(
            OverlayCommand::MoveCursor {
                from: None,
                to: PhysicalPoint { x: 200, y: 0 },
                duration_ms: 100,
                hold_ms: 100,
            },
            50,
        );
        let chained = scene.step(50);
        assert!((chained.cursor.expect("chained cursor").x - pos_x).abs() < 1e-3);
        let chained_mid = scene.step(100);
        let expected = pos_x + (200.0 - pos_x) * 0.875;
        assert!((chained_mid.cursor.expect("chained mid").x - expected).abs() < 1e-3);

        // After expiry, from=None appears directly at target with no trail.
        scene.push_command(
            OverlayCommand::MoveCursor {
                from: None,
                to: PhysicalPoint { x: 300, y: 40 },
                duration_ms: 100,
                hold_ms: 100,
            },
            1000,
        );
        let direct = scene.step(1000);
        let direct_cursor = direct.cursor.expect("direct cursor");
        assert_eq!((direct_cursor.x, direct_cursor.y), (300.0, 40.0));
        assert!(direct.trail.is_empty());
        assert!(direct.trail_path.is_empty());
        scene.step(1100);
        assert!(!scene.has_active_animations());
    }

    #[test]
    fn capacity_limits_evict_oldest_entries() {
        let mut scene = OverlayScene::new(VirtualDesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        });
        for index in 0..(MAX_RIPPLES as i32 + 1) {
            scene.push_command(
                OverlayCommand::ShowClickRipple {
                    point: PhysicalPoint { x: index, y: 0 },
                    duration_ms: 1000,
                    color: OverlayColor::CLICK_RIPPLE_CYAN,
                },
                100,
            );
        }
        for index in 0..(MAX_HIGHLIGHTS as i32 + 1) {
            scene.push_command(
                OverlayCommand::ShowTargetHighlight {
                    bounds: MonitorRect {
                        origin_x: index,
                        origin_y: 0,
                        width: 10,
                        height: 10,
                    },
                    is_high_risk: index % 2 == 0,
                    duration_ms: 1000,
                },
                100,
            );
        }
        let rendered = scene.step(100);
        assert_eq!(rendered.ripples.len(), MAX_RIPPLES);
        assert_eq!(rendered.ripples[0].x, 1.0);
        assert_eq!(rendered.ripples[MAX_RIPPLES - 1].x, MAX_RIPPLES as f32);
        assert_eq!(rendered.highlights.len(), MAX_HIGHLIGHTS);
        assert_eq!(rendered.highlights[0].x, 1.0);
        assert_eq!(
            rendered.highlights[MAX_HIGHLIGHTS - 1].x,
            MAX_HIGHLIGHTS as f32
        );
    }

    #[test]
    fn clear_immediately_removes_all_primitives_cursor_and_trail() {
        let mut scene = OverlayScene::new(desktop());
        scene.push_command(
            OverlayCommand::ShowClickRipple {
                point: PhysicalPoint { x: 0, y: 0 },
                duration_ms: 500,
                color: OverlayColor::CLICK_RIPPLE_CYAN,
            },
            10,
        );
        scene.push_command(
            OverlayCommand::ShowTargetHighlight {
                bounds: MonitorRect {
                    origin_x: 0,
                    origin_y: 0,
                    width: 100,
                    height: 100,
                },
                is_high_risk: true,
                duration_ms: 500,
            },
            10,
        );
        scene.push_command(
            OverlayCommand::MoveCursor {
                from: Some(PhysicalPoint { x: -1920, y: -100 }),
                to: PhysicalPoint { x: 0, y: 100 },
                duration_ms: 100,
                hold_ms: 500,
            },
            10,
        );
        let moving = scene.step(60);
        assert!(moving.cursor.is_some());
        assert!(!moving.trail.is_empty());
        scene.push_command(OverlayCommand::Clear, 60);
        assert!(!scene.has_active_animations());
        let rendered = scene.step(60);
        assert!(rendered.ripples.is_empty());
        assert!(rendered.highlights.is_empty());
        assert!(rendered.cursor.is_none());
        assert!(rendered.trail.is_empty());
        assert!(rendered.trail_path.is_empty());
    }

    #[test]
    fn noop_controller_accepts_commands_and_supports_shutdown() {
        let controller = NoopOverlayController;
        controller
            .send(OverlayCommand::ShowClickRipple {
                point: PhysicalPoint { x: 1, y: 2 },
                duration_ms: 10,
                color: OverlayColor::CLICK_RIPPLE_CYAN,
            })
            .expect("noop send");
        controller
            .send(OverlayCommand::MoveCursor {
                from: None,
                to: PhysicalPoint { x: 10, y: 20 },
                duration_ms: 100,
                hold_ms: 100,
            })
            .expect("noop move cursor");
        controller.send(OverlayCommand::Clear).expect("noop clear");
        controller.shutdown();
        assert!(controller.is_capture_excluded());
    }
}
