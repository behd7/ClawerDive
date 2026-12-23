use crate::error::WindowsError;

/// Physical pixel rectangle of a monitor in virtual desktop coordinates.
///
/// `origin_x` and `origin_y` may be negative when a secondary monitor sits to
/// the left of or above the primary monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
}

/// Absolute physical pixel position on the virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalPoint {
    pub x: i32,
    pub y: i32,
}

/// Point in normalized model coordinates, expected in `[0, coord_scale]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedPoint {
    pub x: f64,
    pub y: f64,
}

/// Bounding box in normalized model coordinates, expected in `[0, coord_scale]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedBBox {
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
}

/// Bounding rectangle of the whole virtual desktop in physical pixels.
///
/// `left` / `top` may be negative when secondary monitors are arranged to the
/// left of or above the primary monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// Clamp a physical point into the inclusive pixel range of `monitor`.
///
/// The legal pixel range is `[origin, origin + size - 1]` on each axis, so a
/// point that landed on the exclusive right/bottom edge is pulled back inside.
pub fn clamp_point_to_monitor(
    point: PhysicalPoint,
    monitor: MonitorRect,
) -> Result<PhysicalPoint, WindowsError> {
    validate_monitor(monitor)?;
    let min_x = i64::from(monitor.origin_x);
    let min_y = i64::from(monitor.origin_y);
    let max_x = min_x + i64::from(monitor.width) - 1;
    let max_y = min_y + i64::from(monitor.height) - 1;
    if max_x > i64::from(i32::MAX) || max_y > i64::from(i32::MAX) {
        return Err(WindowsError::InvalidMonitorBounds(format!(
            "monitor max pixel exceeds i32 range: origin=({}, {}), size={}x{}",
            monitor.origin_x, monitor.origin_y, monitor.width, monitor.height
        )));
    }
    let clamped_x = i64::from(point.x).clamp(min_x, max_x);
    let clamped_y = i64::from(point.y).clamp(min_y, max_y);
    Ok(PhysicalPoint {
        x: i32::try_from(clamped_x).map_err(|_| {
            WindowsError::InvalidMonitorBounds("clamped x exceeds i32 range".to_owned())
        })?,
        y: i32::try_from(clamped_y).map_err(|_| {
            WindowsError::InvalidMonitorBounds("clamped y exceeds i32 range".to_owned())
        })?,
    })
}

/// Map a virtual-desktop physical pixel point to the `SendInput` absolute
/// coordinate space `[0, 65535]` (with `MOUSEEVENTF_VIRTUALDESK`).
///
/// Points outside the desktop are clamped to the desktop bounds first, and
/// single-pixel axes map to `0`. Returns `InvalidMonitorBounds` for zero-sized
/// desktops.
pub fn physical_to_sendinput_absolute(
    point: PhysicalPoint,
    desktop: VirtualDesktopRect,
) -> Result<(i32, i32), WindowsError> {
    if desktop.width == 0 || desktop.height == 0 {
        return Err(WindowsError::InvalidMonitorBounds(format!(
            "virtual desktop must have non-zero size, got {}x{}",
            desktop.width, desktop.height
        )));
    }
    let left = i64::from(desktop.left);
    let top = i64::from(desktop.top);
    let right = left + i64::from(desktop.width) - 1;
    let bottom = top + i64::from(desktop.height) - 1;
    if right > i64::from(i32::MAX) || bottom > i64::from(i32::MAX) {
        return Err(WindowsError::InvalidMonitorBounds(format!(
            "virtual desktop extends beyond i32 range: left={left}, top={top}, width={}, height={}",
            desktop.width, desktop.height
        )));
    }

    let clamped_x = i64::from(point.x).clamp(left, right);
    let clamped_y = i64::from(point.y).clamp(top, bottom);
    let axis = |offset: i64, extent: u32| -> i32 {
        if extent <= 1 {
            0
        } else {
            let scaled = (offset as f64 * 65535.0 / f64::from(extent - 1)).round();
            scaled.clamp(0.0, 65535.0) as i32
        }
    };
    Ok((
        axis(clamped_x - left, desktop.width),
        axis(clamped_y - top, desktop.height),
    ))
}

/// Map a normalized point in `[0, coord_scale]` to a virtual-desktop physical
/// pixel coordinate for the given monitor.
///
/// Formula (PLAN.md §4.2):
/// `phys = origin + round(norm * size / coord_scale)`.
/// Negative monitor origins and non-100% DPI physical resolutions are handled
/// by using the supplied physical bounds directly.
pub fn normalized_to_physical(
    point: NormalizedPoint,
    monitor: MonitorRect,
    coord_scale: f64,
) -> Result<PhysicalPoint, WindowsError> {
    validate_monitor(monitor)?;
    validate_coord_scale(coord_scale)?;
    validate_normalized(point.x, "x", coord_scale)?;
    validate_normalized(point.y, "y", coord_scale)?;

    let x = map_axis(point.x, monitor.origin_x, monitor.width, coord_scale, "x")?;
    let y = map_axis(point.y, monitor.origin_y, monitor.height, coord_scale, "y")?;

    Ok(PhysicalPoint { x, y })
}

/// Map a normalized bounding box to physical `(top_left, bottom_right)` points.
pub fn normalized_bbox_to_physical(
    bbox: NormalizedBBox,
    monitor: MonitorRect,
    coord_scale: f64,
) -> Result<(PhysicalPoint, PhysicalPoint), WindowsError> {
    validate_monitor(monitor)?;
    validate_coord_scale(coord_scale)?;

    if bbox.x_min > bbox.x_max || bbox.y_min > bbox.y_max {
        return Err(WindowsError::InvalidNormalizedCoordinate(
            "bounding box minimum must not exceed maximum".to_owned(),
        ));
    }

    let top_left = normalized_to_physical(
        NormalizedPoint {
            x: bbox.x_min,
            y: bbox.y_min,
        },
        monitor,
        coord_scale,
    )?;
    let bottom_right = normalized_to_physical(
        NormalizedPoint {
            x: bbox.x_max,
            y: bbox.y_max,
        },
        monitor,
        coord_scale,
    )?;

    Ok((top_left, bottom_right))
}

fn validate_monitor(monitor: MonitorRect) -> Result<(), WindowsError> {
    if monitor.width == 0 || monitor.height == 0 {
        return Err(WindowsError::InvalidMonitorBounds(format!(
            "width and height must be non-zero, got {}x{}",
            monitor.width, monitor.height
        )));
    }
    Ok(())
}

fn validate_coord_scale(coord_scale: f64) -> Result<(), WindowsError> {
    if !coord_scale.is_finite() || coord_scale <= 0.0 {
        return Err(WindowsError::InvalidNormalizedCoordinate(format!(
            "coord_scale must be a finite number greater than 0, got {coord_scale}"
        )));
    }
    Ok(())
}

fn validate_normalized(value: f64, axis: &str, coord_scale: f64) -> Result<(), WindowsError> {
    if !value.is_finite() || value < 0.0 || value > coord_scale {
        return Err(WindowsError::InvalidNormalizedCoordinate(format!(
            "normalized {axis} must be within [0, {coord_scale}], got {value}"
        )));
    }
    Ok(())
}

fn map_axis(
    normalized: f64,
    origin: i32,
    size: u32,
    coord_scale: f64,
    axis: &str,
) -> Result<i32, WindowsError> {
    let mapped = f64::from(origin) + (normalized * f64::from(size) / coord_scale).round();
    if !mapped.is_finite() || mapped < f64::from(i32::MIN) || mapped > f64::from(i32::MAX) {
        return Err(WindowsError::InvalidNormalizedCoordinate(format!(
            "mapped {axis} coordinate is out of range: {mapped}"
        )));
    }
    Ok(mapped as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_point(actual: PhysicalPoint, expected_x: i32, expected_y: i32) {
        assert_eq!(
            actual,
            PhysicalPoint {
                x: expected_x,
                y: expected_y
            }
        );
    }

    #[test]
    fn maps_primary_1080p_center_and_corners() {
        let monitor = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        };

        let center =
            normalized_to_physical(NormalizedPoint { x: 500.0, y: 500.0 }, monitor, 1000.0)
                .expect("center should map");
        assert_point(center, 960, 540);

        let top_left = normalized_to_physical(NormalizedPoint { x: 0.0, y: 0.0 }, monitor, 1000.0)
            .expect("top-left should map");
        assert_point(top_left, 0, 0);

        let top_right =
            normalized_to_physical(NormalizedPoint { x: 1000.0, y: 0.0 }, monitor, 1000.0)
                .expect("top-right should map");
        assert_point(top_right, 1920, 0);

        let bottom_left =
            normalized_to_physical(NormalizedPoint { x: 0.0, y: 1000.0 }, monitor, 1000.0)
                .expect("bottom-left should map");
        assert_point(bottom_left, 0, 1080);

        let bottom_right = normalized_to_physical(
            NormalizedPoint {
                x: 1000.0,
                y: 1000.0,
            },
            monitor,
            1000.0,
        )
        .expect("bottom-right should map");
        assert_point(bottom_right, 1920, 1080);
    }

    #[test]
    fn maps_high_dpi_physical_resolutions() {
        let qhd = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 2560,
            height: 1440,
        };
        let center = normalized_to_physical(NormalizedPoint { x: 500.0, y: 500.0 }, qhd, 1000.0)
            .expect("center should map");
        assert_point(center, 1280, 720);

        let uhd = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 3840,
            height: 2160,
        };
        let center = normalized_to_physical(NormalizedPoint { x: 500.0, y: 500.0 }, uhd, 1000.0)
            .expect("center should map");
        assert_point(center, 1920, 1080);

        let quarter = normalized_to_physical(NormalizedPoint { x: 250.0, y: 750.0 }, uhd, 1000.0)
            .expect("quarter point should map");
        assert_point(quarter, 960, 1620);
    }

    #[test]
    fn maps_negative_origin_secondary_monitor() {
        let left_above = MonitorRect {
            origin_x: -1920,
            origin_y: -200,
            width: 1920,
            height: 1080,
        };

        let center =
            normalized_to_physical(NormalizedPoint { x: 500.0, y: 500.0 }, left_above, 1000.0)
                .expect("center should map");
        assert_point(center, -960, 340);

        let top_left =
            normalized_to_physical(NormalizedPoint { x: 0.0, y: 0.0 }, left_above, 1000.0)
                .expect("top-left should map");
        assert_point(top_left, -1920, -200);

        let bottom_right = normalized_to_physical(
            NormalizedPoint {
                x: 1000.0,
                y: 1000.0,
            },
            left_above,
            1000.0,
        )
        .expect("bottom-right should map");
        assert_point(bottom_right, 0, 880);
    }

    #[test]
    fn rounds_half_values_away_from_zero() {
        let monitor = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 1001,
            height: 1001,
        };
        let center =
            normalized_to_physical(NormalizedPoint { x: 500.0, y: 500.0 }, monitor, 1000.0)
                .expect("center should map");
        // 500 * 1001 / 1000 = 500.5 -> rounded to 501.
        assert_point(center, 501, 501);
    }

    #[test]
    fn rejects_zero_sized_monitors() {
        let zero_width = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 0,
            height: 1080,
        };
        let error =
            normalized_to_physical(NormalizedPoint { x: 500.0, y: 500.0 }, zero_width, 1000.0)
                .expect_err("zero width must be rejected");
        assert!(matches!(error, WindowsError::InvalidMonitorBounds(_)));

        let zero_height = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 0,
        };
        let error =
            normalized_to_physical(NormalizedPoint { x: 500.0, y: 500.0 }, zero_height, 1000.0)
                .expect_err("zero height must be rejected");
        assert!(matches!(error, WindowsError::InvalidMonitorBounds(_)));
    }

    #[test]
    fn rejects_out_of_range_or_non_finite_coordinates() {
        let monitor = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        };

        let invalid_points = [
            NormalizedPoint { x: -0.1, y: 500.0 },
            NormalizedPoint {
                x: 1000.1,
                y: 500.0,
            },
            NormalizedPoint { x: 500.0, y: -0.1 },
            NormalizedPoint {
                x: 500.0,
                y: 1000.1,
            },
            NormalizedPoint {
                x: f64::NAN,
                y: 500.0,
            },
            NormalizedPoint {
                x: 500.0,
                y: f64::INFINITY,
            },
        ];

        for point in invalid_points {
            let error = normalized_to_physical(point, monitor, 1000.0)
                .expect_err("invalid point must be rejected");
            assert!(matches!(
                error,
                WindowsError::InvalidNormalizedCoordinate(_)
            ));
        }

        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let error =
                normalized_to_physical(NormalizedPoint { x: 500.0, y: 500.0 }, monitor, scale)
                    .expect_err("invalid coord_scale must be rejected");
            assert!(matches!(
                error,
                WindowsError::InvalidNormalizedCoordinate(_)
            ));
        }
    }

    #[test]
    fn maps_bounding_boxes_and_rejects_invalid_boxes() {
        let monitor = MonitorRect {
            origin_x: -100,
            origin_y: 50,
            width: 1000,
            height: 500,
        };
        let bbox = NormalizedBBox {
            x_min: 100.0,
            y_min: 200.0,
            x_max: 900.0,
            y_max: 800.0,
        };
        let (top_left, bottom_right) =
            normalized_bbox_to_physical(bbox, monitor, 1000.0).expect("bbox should map");
        assert_point(top_left, 0, 150);
        assert_point(bottom_right, 800, 450);

        let inverted = NormalizedBBox {
            x_min: 900.0,
            y_min: 200.0,
            x_max: 100.0,
            y_max: 800.0,
        };
        let error = normalized_bbox_to_physical(inverted, monitor, 1000.0)
            .expect_err("inverted bbox must be rejected");
        assert!(matches!(
            error,
            WindowsError::InvalidNormalizedCoordinate(_)
        ));

        let out_of_range = NormalizedBBox {
            x_min: 0.0,
            y_min: 0.0,
            x_max: 1001.0,
            y_max: 800.0,
        };
        let error = normalized_bbox_to_physical(out_of_range, monitor, 1000.0)
            .expect_err("out-of-range bbox must be rejected");
        assert!(matches!(
            error,
            WindowsError::InvalidNormalizedCoordinate(_)
        ));
    }

    #[test]
    fn maps_sendinput_absolute_for_primary_desktop() {
        let desktop = VirtualDesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let cases = [
            (PhysicalPoint { x: 0, y: 0 }, (0, 0)),
            (PhysicalPoint { x: 1919, y: 0 }, (65535, 0)),
            (PhysicalPoint { x: 0, y: 1079 }, (0, 65535)),
            (PhysicalPoint { x: 1919, y: 1079 }, (65535, 65535)),
            (PhysicalPoint { x: 960, y: 540 }, (32785, 32798)),
        ];
        for (point, expected) in cases {
            let mapped = physical_to_sendinput_absolute(point, desktop)
                .expect("primary desktop point should map");
            assert_eq!(mapped, expected, "point {point:?}");
        }
    }

    #[test]
    fn maps_sendinput_absolute_for_negative_desktop_origin() {
        let desktop = VirtualDesktopRect {
            left: -100,
            top: -50,
            width: 201,
            height: 101,
        };
        assert_eq!(
            physical_to_sendinput_absolute(PhysicalPoint { x: -100, y: -50 }, desktop)
                .expect("top-left should map"),
            (0, 0)
        );
        assert_eq!(
            physical_to_sendinput_absolute(PhysicalPoint { x: 100, y: 50 }, desktop)
                .expect("bottom-right should map"),
            (65535, 65535)
        );
        // Center maps to the midpoint with half-away-from-zero rounding.
        assert_eq!(
            physical_to_sendinput_absolute(PhysicalPoint { x: 0, y: 0 }, desktop)
                .expect("center should map"),
            (32768, 32768)
        );
        // Out-of-desktop points are clamped to the edges.
        assert_eq!(
            physical_to_sendinput_absolute(PhysicalPoint { x: -999, y: 999 }, desktop)
                .expect("out-of-range point should clamp"),
            (0, 65535)
        );
    }

    #[test]
    fn rejects_zero_sized_virtual_desktop_for_sendinput() {
        for desktop in [
            VirtualDesktopRect {
                left: 0,
                top: 0,
                width: 0,
                height: 1080,
            },
            VirtualDesktopRect {
                left: 0,
                top: 0,
                width: 1920,
                height: 0,
            },
        ] {
            let error = physical_to_sendinput_absolute(PhysicalPoint { x: 0, y: 0 }, desktop)
                .expect_err("zero-sized desktop must be rejected");
            assert!(matches!(error, WindowsError::InvalidMonitorBounds(_)));
        }
    }

    #[test]
    fn clamps_points_to_monitor_inclusive_pixel_bounds() {
        let primary = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            clamp_point_to_monitor(PhysicalPoint { x: 1920, y: 1080 }, primary)
                .expect("point should clamp"),
            PhysicalPoint { x: 1919, y: 1079 }
        );
        assert_eq!(
            clamp_point_to_monitor(PhysicalPoint { x: -10, y: -1 }, primary)
                .expect("point should clamp"),
            PhysicalPoint { x: 0, y: 0 }
        );

        let negative = MonitorRect {
            origin_x: -1920,
            origin_y: -200,
            width: 1920,
            height: 1080,
        };
        assert_eq!(
            clamp_point_to_monitor(PhysicalPoint { x: -2500, y: 2000 }, negative)
                .expect("point should clamp"),
            PhysicalPoint { x: -1920, y: 879 }
        );
        assert_eq!(
            clamp_point_to_monitor(PhysicalPoint { x: -100, y: 900 }, negative)
                .expect("point should clamp"),
            PhysicalPoint { x: -100, y: 879 }
        );
    }

    #[test]
    fn rejects_zero_sized_monitor_for_clamp() {
        let zero = MonitorRect {
            origin_x: 0,
            origin_y: 0,
            width: 0,
            height: 1080,
        };
        let error = clamp_point_to_monitor(PhysicalPoint { x: 0, y: 0 }, zero)
            .expect_err("zero-sized monitor must be rejected");
        assert!(matches!(error, WindowsError::InvalidMonitorBounds(_)));
    }
}
