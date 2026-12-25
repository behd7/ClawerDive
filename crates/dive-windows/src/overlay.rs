//! Platform-independent overlay scene model and animation engine.
//!
//! `OverlayScene` is pure logic (no Win32 dependencies) so ripple/highlight
//! timing, capacity limits and negative-origin coordinate conversion can be
//! tested on every platform.

use crate::coords::{MonitorRect, PhysicalPoint, VirtualDesktopRect};
use crate::error::WindowsError;

/// Maximum simultaneous click ripples retained by [`OverlayScene`].
pub const MAX_RIPPLES: usize = 16;
/// Maximum simultaneous target highlights retained by [`OverlayScene`].
pub const MAX_HIGHLIGHTS: usize = 8;
/// Initial click ripple radius in physical/local pixels.
pub const RIPPLE_START_RADIUS: f32 = 8.0;
/// Final click ripple radius before expiry in physical/local pixels.
pub const RIPPLE_END_RADIUS: f32 = 38.0;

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

/// Immutable snapshot consumed by the renderer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayRenderList {
    pub ripples: Vec<RipplePrimitive>,
    pub highlights: Vec<HighlightPrimitive>,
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

/// Bounded animation scene for click ripples and target highlights.
#[derive(Debug, Clone)]
pub struct OverlayScene {
    desktop: VirtualDesktopRect,
    ripples: Vec<RippleState>,
    highlights: Vec<HighlightState>,
}

impl OverlayScene {
    /// Create an empty scene whose local origin is the virtual desktop origin.
    pub fn new(desktop: VirtualDesktopRect) -> Self {
        Self {
            desktop,
            ripples: Vec::new(),
            highlights: Vec::new(),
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
            OverlayCommand::Clear | OverlayCommand::Shutdown => {
                self.ripples.clear();
                self.highlights.clear();
            }
        }
    }

    /// Drop expired primitives and compute the current render list.
    pub fn step(&mut self, now_ms: u64) -> OverlayRenderList {
        self.ripples
            .retain(|ripple| now_ms < ripple.start_ms.saturating_add(ripple.duration_ms));
        self.highlights
            .retain(|highlight| now_ms < highlight.start_ms.saturating_add(highlight.duration_ms));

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
        OverlayRenderList {
            ripples,
            highlights,
        }
    }

    /// Whether any primitive still needs periodic repaints.
    pub fn has_active_animations(&self) -> bool {
        !self.ripples.is_empty() || !self.highlights.is_empty()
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
    fn clear_immediately_removes_all_primitives() {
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
        assert!(scene.has_active_animations());
        scene.push_command(OverlayCommand::Clear, 10);
        assert!(!scene.has_active_animations());
        let rendered = scene.step(10);
        assert!(rendered.ripples.is_empty());
        assert!(rendered.highlights.is_empty());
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
        controller.send(OverlayCommand::Clear).expect("noop clear");
        controller.shutdown();
        assert!(controller.is_capture_excluded());
    }
}
