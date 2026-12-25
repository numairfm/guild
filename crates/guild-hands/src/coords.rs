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
}
