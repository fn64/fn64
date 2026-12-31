//! Pure window partitioning for the in-game view, in physical pixels.

/// Integer pixel rectangle, directly usable as a wgpu viewport/scissor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl ViewportRect {
    pub const fn right(self) -> u32 {
        self.x + self.width
    }

    pub const fn bottom(self) -> u32 {
        self.y + self.height
    }
}

/// Legacy physical-pixel drawer gutter helper retained for
/// [`compute_game_viewport_rect`] unit geometry only. All live overlaid
/// Command Rail paths use the scale-aware [`compute_command_rail_rect`].
pub fn compute_drawer_rect(window_size: (u32, u32)) -> ViewportRect {
    let width = (window_size.0 / 4).max(300).min(window_size.0 / 2);
    ViewportRect {
        x: window_size.0 - width,
        y: 0,
        width,
        height: window_size.1,
    }
}

/// Target logical width of the overlaid right-edge `Esc` Command Rail.
pub const COMMAND_RAIL_WIDTH_PT: f32 = 320.0;

/// Overlaid right-edge `Esc` Command Rail geometry, in physical pixels.
///
/// Anchored flush to the right edge at full window height (`y = 0`) so the live
/// gameplay viewport on the left is never resized or re-letterboxed. On narrow
/// windows, caps to half the window width so gameplay always keeps at least 50%.
pub fn compute_command_rail_rect(window_size: (u32, u32), scale_factor: f32) -> ViewportRect {
    let (win_w, win_h) = window_size;
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let desired_w = (COMMAND_RAIL_WIDTH_PT * scale).round() as u32;
    let max_w = (win_w / 2).max(1);
    let width = desired_w.min(max_w).min(win_w);
    ViewportRect {
        x: win_w.saturating_sub(width),
        y: 0,
        width,
        height: win_h,
    }
}

/// The overlaid right-edge `Esc` Command Rail, in physical pixels.
///
/// Always overlays the right edge of the full-bleed gameplay viewport without
/// resizing or re-letterboxing the game.
pub fn compute_floating_drawer_rect(
    window_size: (u32, u32),
    scale_factor: f32,
    _docked_open: bool,
) -> ViewportRect {
    compute_command_rail_rect(window_size, scale_factor)
}

/// Where the game frame goes: the largest 4:3 (or 16:9) rectangle centred in
/// the window, or in the space left of the drawer when it is open.
///
/// A 16:9 window at least 1200 pixels wide with the dock open and 4:3 selected fills exactly. Other
/// window shapes cannot keep the aspect ratio without bars.
pub fn compute_game_viewport_rect(
    window_size: (u32, u32),
    drawer_open: bool,
    aspect_4_3: bool,
) -> ViewportRect {
    let (window_width, window_height) = window_size;
    let area_width = if drawer_open {
        compute_drawer_rect(window_size).x
    } else {
        window_width
    };
    let (num, den): (u64, u64) = if aspect_4_3 { (4, 3) } else { (16, 9) };
    let (area_w, area_h) = (u64::from(area_width), u64::from(window_height));
    let (width, height) = if area_w * den > area_h * num {
        ((area_h * num / den) as u32, window_height)
    } else {
        (area_width, (area_w * den / num) as u32)
    };
    let spare = area_width - width;
    ViewportRect {
        // The odd pixel goes to the left so the frame stays flush with the drawer.
        x: spare - spare / 2,
        y: (window_height - height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u32, y: u32, width: u32, height: u32) -> ViewportRect {
        ViewportRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn narrow_dock_reserves_space_without_overlapping_the_game() {
        for width in [640, 900, 1024, 1199] {
            let window = (width, 720);
            let dock = compute_drawer_rect(window);
            assert_eq!(dock.width, 300);
            assert_eq!(dock.right(), width);
            assert!(compute_game_viewport_rect(window, true, true).right() <= dock.x);
            let rail = compute_command_rail_rect(window, 1.0);
            assert_eq!(rail.right(), width);
            assert_eq!(rail.y, 0);
            assert_eq!(rail.height, 720);
            assert!(rail.width <= width / 2);
        }
    }

    #[test]
    fn open_drawer_on_16_9_fills_the_window_with_no_bars_or_overlap() {
        for window in [
            (1280, 720),
            (1600, 900),
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
        ] {
            let game = compute_game_viewport_rect(window, true, true);
            let drawer = compute_drawer_rect(window);
            assert_eq!(game, rect(0, 0, window.0 / 4 * 3, window.1));
            assert_eq!(game.right(), drawer.x);
            assert_eq!(drawer.width, window.0 / 4);
            assert_eq!(drawer.right(), window.0);
        }
    }

    #[test]
    fn command_rail_overlays_right_edge_at_desktop_and_couch_tv_720p() {
        // Compact 1280x760 at 1.0x: exact 320px right-edge rail, full height.
        let compact = compute_command_rail_rect((1280, 760), 1.0);
        assert_eq!(compact, rect(960, 0, 320, 760));
        assert_eq!(compact.right(), 1280);

        // Couch 1280x720 at 1.25x (1024x576 logical): 320pt = 400px wide, full height.
        let couch = compute_command_rail_rect((1280, 720), 1.25);
        assert_eq!(couch, rect(880, 0, 400, 720));
        assert_eq!(couch.right(), 1280);
        assert!(couch.x >= 640, "game keeps at least half the width on Couch");

        // TV 1280x720 at 1.5x (853x480 logical): 320pt = 480px wide, full height.
        let tv = compute_command_rail_rect((1280, 720), 1.5);
        assert_eq!(tv, rect(800, 0, 480, 720));
        assert_eq!(tv.right(), 1280);
        assert!(tv.x >= 640, "game keeps at least half the width on TV");

        // 1920x1080 and 2560x1440 across all three scale stops.
        for (win, scale, expected_w) in [
            ((1920, 1080), 1.0, 320),
            ((1920, 1080), 1.25, 400),
            ((1920, 1080), 1.5, 480),
            ((2560, 1440), 1.0, 320),
            ((2560, 1440), 1.25, 400),
            ((2560, 1440), 1.5, 480),
        ] {
            let rail = compute_command_rail_rect(win, scale);
            assert_eq!(rail, rect(win.0 - expected_w, 0, expected_w, win.1));
            assert_eq!(compute_floating_drawer_rect(win, scale, false), rail);
            assert_eq!(compute_floating_drawer_rect(win, scale, true), rail);
        }
    }

    #[test]
    fn closed_drawer_centres_the_game() {
        assert_eq!(
            compute_game_viewport_rect((1920, 1080), false, true),
            rect(240, 0, 1440, 1080)
        );
        assert_eq!(
            compute_game_viewport_rect((1920, 1080), false, false),
            rect(0, 0, 1920, 1080)
        );
    }

    #[test]
    fn other_shapes_keep_aspect_inside_the_game_area() {
        assert_eq!(
            compute_game_viewport_rect((1600, 1000), true, true),
            rect(0, 50, 1200, 900)
        );
        assert_eq!(
            compute_game_viewport_rect((1920, 1080), true, false),
            rect(0, 135, 1440, 810)
        );
        for window in [(0, 0), (1, 1), (333, 2000), (5120, 1440), (1366, 768)] {
            for open in [false, true] {
                for four_three in [false, true] {
                    let game = compute_game_viewport_rect(window, open, four_three);
                    let limit = if open {
                        compute_drawer_rect(window).x
                    } else {
                        window.0
                    };
                    assert!(game.right() <= limit && game.bottom() <= window.1);
                }
            }
        }
    }
}
