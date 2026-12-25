/// Absolute screen pixel coordinate clamped to the active display bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScreenPx {
    pub x: i32,
    pub y: i32,
}

/// Full-screen coordinate target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CoordTarget {
    FullScreen,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CoordError {
    #[error("coordinate must be finite, got ({x}, {y})")]
    NonFinite { x: f64, y: f64 },
}

/// Rectangle in pixel coordinates (used for accessibility bounds in `image_pixels` space).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct RectPx {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Computes the encoded screenshot dimensions for `screen_size` given `max_width_px`,
/// matching `diff::encode_frame` scaling.
pub fn encoded_size_for_screen(screen_size: (u32, u32), max_width_px: u32) -> (u32, u32) {
    let (sw, sh) = (screen_size.0.max(1), screen_size.1.max(1));
    if max_width_px == 0 || sw <= max_width_px {
        return (sw, sh);
    }
    let scale = max_width_px as f64 / sw as f64;
    let eh = (sh as f64 * scale).round().max(1.0) as u32;
    (max_width_px, eh)
}

/// Projects an absolute screen rectangle `(x, y, width, height)` into encoded
/// `image_pixels` coordinates, clipping to the captured primary display
/// `[0, screen_size)` (matching `resolve_point`).
///
/// Returns `None` if `rect` has non-positive area, either size is zero, or the
/// rectangle lies completely outside `[0, screen_size)`.
pub fn screen_rect_to_image(
    rect: RectPx,
    screen_size: (u32, u32),
    encoded_size: (u32, u32),
) -> Option<RectPx> {
    if rect.width <= 0
        || rect.height <= 0
        || screen_size.0 == 0
        || screen_size.1 == 0
        || encoded_size.0 == 0
        || encoded_size.1 == 0
        || encoded_size.0 > i32::MAX as u32
        || encoded_size.1 > i32::MAX as u32
    {
        return None;
    }
    let sw = screen_size.0 as f64;
    let sh = screen_size.1 as f64;
    let ew = encoded_size.0 as f64;
    let eh = encoded_size.1 as f64;
    let ew_i32 = encoded_size.0 as i32;
    let eh_i32 = encoded_size.1 as i32;

    let x0 = (rect.x as f64).max(0.0);
    let y0 = (rect.y as f64).max(0.0);
    let x1 = ((rect.x as f64) + (rect.width as f64)).min(sw);
    let y1 = ((rect.y as f64) + (rect.height as f64)).min(sh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    let ix0 = ((x0 / sw * ew).round() as i32).clamp(0, ew_i32 - 1);
    let iy0 = ((y0 / sh * eh).round() as i32).clamp(0, eh_i32 - 1);
    let ix1 = ((x1 / sw * ew).round() as i32).clamp(ix0 + 1, ew_i32);
    let iy1 = ((y1 / sh * eh).round() as i32).clamp(iy0 + 1, eh_i32);
    Some(RectPx {
        x: ix0,
        y: iy0,
        width: ix1 - ix0,
        height: iy1 - iy0,
    })
}

/// Resolves a model-supplied `(x, y)` coordinate in `image_pixels` against
/// `encoded_size` into clamped absolute `ScreenPx`.
///
/// Rejects non-finite coordinates instead of silently clamping `NaN` to `(0, 0)`.
pub fn resolve_point(
    x: f64,
    y: f64,
    encoded_size: (u32, u32),
    screen_size: (u32, u32),
    target: CoordTarget,
) -> Result<ScreenPx, CoordError> {
    if !x.is_finite() || !y.is_finite() {
        return Err(CoordError::NonFinite { x, y });
    }
    let grid_w = encoded_size.0.max(1) as f64;
    let grid_h = encoded_size.1.max(1) as f64;
    let nx = x.clamp(0.0, grid_w) / grid_w;
    let ny = y.clamp(0.0, grid_h) / grid_h;

    let (sx, sy) = match target {
        CoordTarget::FullScreen => {
            let max_x = screen_size.0.saturating_sub(1) as f64;
            let max_y = screen_size.1.saturating_sub(1) as f64;
            (
                (nx * screen_size.0 as f64).round().clamp(0.0, max_x) as i32,
                (ny * screen_size.1 as f64).round().clamp(0.0, max_y) as i32,
            )
        }
    };
    Ok(ScreenPx { x: sx, y: sy })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_pixels_maps_corners_and_clamps() {
        let p0 = resolve_point(0.0, 0.0, (1280, 720), (1920, 1080), CoordTarget::FullScreen)
            .unwrap();
        assert_eq!(p0, ScreenPx { x: 0, y: 0 });

        let p1 = resolve_point(
            1280.0,
            720.0,
            (1280, 720),
            (1920, 1080),
            CoordTarget::FullScreen,
        )
        .unwrap();
        assert_eq!(p1, ScreenPx { x: 1919, y: 1079 });

        let clamped = resolve_point(
            -10.0,
            9999.0,
            (1280, 720),
            (1920, 1080),
            CoordTarget::FullScreen,
        )
        .unwrap();
        assert_eq!(clamped, ScreenPx { x: 0, y: 1079 });
    }

    #[test]
    fn image_pixels_scales_encoded_to_screen() {
        let p = resolve_point(
            640.0,
            360.0,
            (1280, 720),
            (1920, 1080),
            CoordTarget::FullScreen,
        )
        .unwrap();
        assert_eq!(p, ScreenPx { x: 960, y: 540 });
    }

    #[test]
    fn rejects_non_finite_coords() {
        assert!(matches!(
            resolve_point(
                f64::NAN,
                100.0,
                (1280, 720),
                (1920, 1080),
                CoordTarget::FullScreen,
            ),
            Err(CoordError::NonFinite { .. })
        ));
        assert!(matches!(
            resolve_point(
                100.0,
                f64::INFINITY,
                (1280, 720),
                (1920, 1080),
                CoordTarget::FullScreen,
            ),
            Err(CoordError::NonFinite { .. })
        ));
    }

    #[test]
    fn screen_rect_to_image_scales_clips_and_rejects_empty() {
        assert_eq!(encoded_size_for_screen((1920, 1080), 1280), (1280, 720));
        assert_eq!(encoded_size_for_screen((1000, 600), 1280), (1000, 600));

        let projected = screen_rect_to_image(
            RectPx {
                x: 960,
                y: 540,
                width: 150,
                height: 60,
            },
            (1920, 1080),
            (1280, 720),
        )
        .unwrap();
        assert_eq!(
            projected,
            RectPx {
                x: 640,
                y: 360,
                width: 100,
                height: 40,
            }
        );

        let clipped = screen_rect_to_image(
            RectPx {
                x: -30,
                y: 0,
                width: 90,
                height: 60,
            },
            (1920, 1080),
            (1280, 720),
        )
        .unwrap();
        assert_eq!(
            clipped,
            RectPx {
                x: 0,
                y: 0,
                width: 40,
                height: 40,
            }
        );

        assert!(
            screen_rect_to_image(
                RectPx {
                    x: 10,
                    y: 10,
                    width: 0,
                    height: 20,
                },
                (1920, 1080),
                (1280, 720),
            )
            .is_none()
        );
        assert!(
            screen_rect_to_image(
                RectPx {
                    x: 2000,
                    y: 10,
                    width: 100,
                    height: 20,
                },
                (1920, 1080),
                (1280, 720),
            )
            .is_none()
        );
        // Zero encoded_size returns None instead of coercing to (1, 1).
        assert!(
            screen_rect_to_image(
                RectPx {
                    x: 10,
                    y: 10,
                    width: 100,
                    height: 20,
                },
                (1920, 1080),
                (0, 0),
            )
            .is_none()
        );
        // Edge 1px rect clamps strictly inside [0, encoded_size).
        let edge = screen_rect_to_image(
            RectPx {
                x: 999,
                y: 999,
                width: 1,
                height: 1,
            },
            (1000, 1000),
            (100, 100),
        )
        .unwrap();
        assert_eq!(
            edge,
            RectPx {
                x: 99,
                y: 99,
                width: 1,
                height: 1,
            }
        );
        assert!(edge.x + edge.width <= 100);
        assert!(edge.y + edge.height <= 100);
        // Oversized encoded_size (> i32::MAX) returns None instead of panicking.
        assert!(
            screen_rect_to_image(
                RectPx {
                    x: 10,
                    y: 10,
                    width: 100,
                    height: 20,
                },
                (1920, 1080),
                (u32::MAX, 100),
            )
            .is_none()
        );
    }
}
