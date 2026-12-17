//! Constants and pure geometry/action-key helpers for the shell.

pub const BAR_NAMESPACE: &str = "oniniri-bar";
pub const POPUP_NAMESPACE: &str = "oniniri-popup";
pub const TOOLTIP_NAMESPACE: &str = "oniniri-tooltip";
pub const APP_ID: &str = "oniniri";
pub const OVERFLOW_KEY: &str = "overflow";

pub const BAR_FONT_PX: f32 = 14.0;
pub const ICON_PX: f32 = 16.0;
pub const BLUETOOTH_ICON_PX: f32 = 13.0;
pub const POWER_ICON_PX: f32 = 13.0;
pub const MODULE_PADDING_X: f32 = 7.0;
pub const INDICATOR_DOT_PX: f32 = 7.0;
pub const INDICATOR_GAP_PX: f32 = 6.0;
/// Gap between numeric text and an inline icon for sound, network,
/// brightness and power.
pub const INLINE_ICON_GAP_PX: f32 = 4.0;
pub const SPEED_FONT_PX: f32 = 10.0;
pub const SPEED_LINE_HEIGHT_PX: f32 = 12.0;
/// Fixed text column for both network-speed lines. Five tabular columns at
/// 8 px cover every `format_speed` output (the widest, `999M▾`, is ~32.2 px
/// in Noto Sans at 10 px) without measuring the changing value each tick.
pub const SPEED_TEXT_WIDTH_PX: f32 = 40.0;
/// Fixed outer width of the speed button, matching the overflow planner's
/// hit bounds: text column plus 7 px horizontal padding on both sides.
pub const SPEED_MODULE_WIDTH: f32 = SPEED_TEXT_WIDTH_PX + MODULE_PADDING_X * 2.0;

/// Icon width used by both the bar renderer and the overflow width planner.
pub fn module_icon_width(module: &str) -> f32 {
    match module {
        "bluetooth" => BLUETOOTH_ICON_PX,
        "power" => POWER_ICON_PX,
        _ => ICON_PX,
    }
}

/// Vertical/horizontal edge gap from the design.
pub const PANEL_GAP: f32 = 6.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

/// The maximum height a popup can occupy between the bar and a small bottom margin.
pub fn popup_max_height(screen_height: f32, bar_height: f32) -> f32 {
    (screen_height - popup_top(bar_height)).max(0.0)
}

pub fn popup_top(bar_height: f32) -> f32 {
    bar_height + PANEL_GAP
}

/// Center the popup on the anchor and clamp it inside the output with a small edge margin.
pub fn popup_left(anchor_x: f32, screen_width: f32, width: f32) -> f32 {
    let end = (screen_width - width - PANEL_GAP).max(0.0);
    let start = PANEL_GAP.min(end);
    (anchor_x - width / 2.0).clamp(start, end)
}

/// Align a popup's left edge to the anchor, clamping inside the display edges.
pub fn popup_left_aligned(anchor_x: f32, screen_width: f32, width: f32) -> f32 {
    let end = (screen_width - width - PANEL_GAP).max(0.0);
    let start = PANEL_GAP.min(end);
    anchor_x.clamp(start, end)
}

/// Horizontal origin for a popup keyed as a window context menu (left at the
/// click point) or an ordinary panel (centered on its anchor).
pub fn popup_left_for(key: &str, anchor_x: f32, screen_width: f32, width: f32) -> f32 {
    if is_window_menu(key) {
        popup_left_aligned(anchor_x, screen_width, width)
    } else {
        popup_left(anchor_x, screen_width, width)
    }
}

/// Geometry for a popup of explicit width/height below the bar. Window menus
/// open left-aligned at the click x; ordinary panels stay centered.
#[allow(clippy::too_many_arguments)]
pub fn popup_rect_for(
    key: &str,
    screen_width: f32,
    screen_height: f32,
    bar_height: f32,
    anchor_x: f32,
    width: f32,
    panel_height: f32,
) -> PopupRect {
    let width = width.max(1.0);
    let max_height = popup_max_height(screen_height, bar_height);
    let height = panel_height.clamp(1.0, max_height.max(1.0));
    let top = popup_top(bar_height).min((screen_height - height).max(0.0));
    PopupRect {
        left: popup_left_for(key, anchor_x, screen_width, width),
        top,
        width,
        height,
    }
}

/// A reused popup window keeps its layer margins and width; only its height
/// can be resized in place. Size/anchor/position changes require a new window.
pub fn popup_geometry_compatible(existing: PopupRect, next: PopupRect) -> bool {
    const EPS: f32 = 0.01;
    (existing.left - next.left).abs() <= EPS
        && (existing.top - next.top).abs() <= EPS
        && (existing.width - next.width).abs() <= EPS
}

pub const TOOLTIP_FONT_PX: f32 = 12.0;
pub const TOOLTIP_LINE_HEIGHT_PX: f32 = 16.0;
pub const TOOLTIP_PADDING_X: f32 = 8.0;
pub const TOOLTIP_PADDING_Y: f32 = 4.0;
pub const TOOLTIP_MAX_TEXT_WIDTH: f32 = 360.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TooltipRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

/// Wrap tooltip text for sizing. Returns (line count, widest line width).
fn push_tooltip_line(
    line: &str,
    max_width: f32,
    lines: &mut usize,
    widest: &mut f32,
    measure: &mut dyn FnMut(&str) -> f32,
) {
    if !line.is_empty() {
        *lines += 1;
        *widest = widest.max(measure(line).min(max_width));
    }
}

/// Wrap tooltip text for sizing. Returns (line count, widest line width).
pub fn measure_tooltip_text(
    text: &str,
    max_width: f32,
    measure: &mut dyn FnMut(&str) -> f32,
) -> (usize, f32) {
    let max_width = max_width.max(1.0);
    let mut lines = 0usize;
    let mut widest = 0.0f32;
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            lines += 1;
            continue;
        }
        let full_width = measure(paragraph);
        if full_width <= max_width {
            lines += 1;
            widest = widest.max(full_width);
            continue;
        }
        let mut current = String::new();
        for word in paragraph.split_whitespace() {
            if current.is_empty() {
                let word_width = measure(word);
                if word_width > max_width {
                    push_tooltip_line(word, max_width, &mut lines, &mut widest, measure);
                } else {
                    current.push_str(word);
                }
                continue;
            }
            let candidate = format!("{current} {word}");
            if measure(&candidate) <= max_width {
                current = candidate;
            } else {
                push_tooltip_line(&current, max_width, &mut lines, &mut widest, measure);
                current.clear();
                if measure(word) > max_width {
                    push_tooltip_line(word, max_width, &mut lines, &mut widest, measure);
                } else {
                    current.push_str(word);
                }
            }
        }
        if !current.is_empty() {
            push_tooltip_line(&current, max_width, &mut lines, &mut widest, measure);
        }
        if lines == 0 {
            lines = 1;
        }
    }
    if lines == 0 {
        lines = 1;
    }
    (lines, widest.min(max_width))
}

/// Place a tooltip layer below the bar, clamped horizontally and vertically.
pub fn tooltip_rect(
    screen_width: f32,
    screen_height: f32,
    bar_height: f32,
    anchor_x: f32,
    text: &str,
    measure: &mut dyn FnMut(&str) -> f32,
) -> Option<TooltipRect> {
    if text.is_empty() {
        return None;
    }
    let margin = PANEL_GAP;
    let max_text_width =
        (screen_width - 2.0 * margin - 2.0 * TOOLTIP_PADDING_X).clamp(1.0, TOOLTIP_MAX_TEXT_WIDTH);
    let (lines, line_width) = measure_tooltip_text(text, max_text_width, measure);
    let width = (line_width + 2.0 * TOOLTIP_PADDING_X).max(1.0);
    let height = (lines.max(1) as f32 * TOOLTIP_LINE_HEIGHT_PX + 2.0 * TOOLTIP_PADDING_Y).max(1.0);
    let end = (screen_width - width - margin).max(0.0);
    let start = margin.min(end);
    let left = (anchor_x - width / 2.0).clamp(start, end);
    let top = (bar_height + PANEL_GAP).min((screen_height - height).max(0.0));
    Some(TooltipRect {
        left,
        top: top.max(0.0),
        width,
        height,
    })
}

#[cfg(test)]
pub fn window_menu_key(id: u64) -> String {
    format!("window-{id}")
}

pub fn is_window_menu(key: &str) -> bool {
    key.starts_with("window-")
}

pub fn window_menu_key_target(key: &str) -> Option<u64> {
    let rest = key.strip_prefix("window-")?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

#[cfg(test)]
pub fn is_tray_key(key: &str) -> bool {
    key.starts_with("tray-")
}

/// Tray DBusMenu panels are keyed `tray-menu-<slot>` (submenus append path).
pub fn is_tray_menu(key: &str) -> bool {
    key.starts_with("tray-menu-")
}

/// Map a panel key (from a module or `oniniri ctl panel`) to the module whose center anchors it.
pub fn panel_anchor_module(key: &str) -> Option<&'static str> {
    match key {
        "audio" | "sound" => Some("sound"),
        "wifi" | "mobile" | "network" => Some("network"),
        "bluetooth" => Some("bluetooth"),
        "brightness" => Some("brightness"),
        "power" => Some("power"),
        "calendar" | "clock" => Some("clock"),
        _ => None,
    }
}

pub fn is_escape_key(key: &str) -> bool {
    key == "escape" || key == "esc"
}

/// Held/repeating Escape after a popup closed belongs to the old keyboard grab
/// and must not dismiss a panel opened immediately afterwards.
pub fn suppress_repeating_escape(key: &str, is_held: bool) -> bool {
    is_held && is_escape_key(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_width_is_fixed_and_covers_longest_formatted_values() {
        assert_eq!(
            SPEED_MODULE_WIDTH,
            SPEED_TEXT_WIDTH_PX + 2.0 * MODULE_PADDING_X
        );
        // Conservative per-character check for all format_speed shapes.
        let width = |line: &str| line.chars().count() as f32 * 7.0;
        for value in ["999M▾", "9.9G▴", "999K▾", "999G▾", "0K▾"] {
            assert!(
                width(value) <= SPEED_TEXT_WIDTH_PX,
                "{value} should fit the fixed speed column"
            );
        }
        // 7px left + 40px text + 7px right.
        assert_eq!(SPEED_MODULE_WIDTH, 54.0);
    }

    #[test]
    fn popup_left_centers_and_clamps() {
        assert_eq!(popup_left(1200.0, 1800.0, 380.0), 1010.0);
        assert_eq!(popup_left(5.0, 1800.0, 380.0), 6.0);
        assert_eq!(popup_left(1798.0, 1800.0, 380.0), 1414.0);
        assert_eq!(popup_left(4.0, 320.0, 380.0), 0.0);
    }

    #[test]
    fn popup_starts_below_bar_and_clamps_vertical_extent() {
        let max_h = popup_max_height(1125.0, 30.0);
        assert_eq!(max_h, 1089.0);

        let rect = popup_rect_for("main", 1800.0, 1125.0, 30.0, 900.0, 380.0, 240.0);
        assert_eq!(
            rect,
            PopupRect {
                left: 710.0,
                top: 36.0,
                width: 380.0,
                height: 240.0,
            }
        );

        let tall = popup_rect_for("main", 1800.0, 1125.0, 30.0, 900.0, 380.0, 5000.0);
        assert_eq!(tall.height, 1089.0);
        assert_eq!(tall.top, 36.0);
        assert!(tall.top + tall.height <= 1125.0 + 0.001);
    }

    #[test]
    fn popup_on_tiny_screen_stays_in_work_area() {
        let rect = popup_rect_for("main", 320.0, 40.0, 30.0, 100.0, 380.0, 500.0);
        assert_eq!(rect.width, 380.0);
        assert_eq!(rect.left, 0.0);
        assert_eq!(rect.top, 36.0);
        assert_eq!(rect.height, 4.0);
        assert!(rect.top + rect.height <= 40.0);
    }

    #[test]
    fn bluetooth_and_power_icon_widths_are_reduced_and_indicator_gap_is_wider() {
        assert_eq!(module_icon_width("bluetooth"), 13.0);
        assert_eq!(module_icon_width("power"), 13.0);
        assert_eq!(module_icon_width("network"), ICON_PX);
        assert_eq!(module_icon_width("sound"), ICON_PX);
        assert_eq!(BLUETOOTH_ICON_PX, 13.0);
        assert_eq!(POWER_ICON_PX, 13.0);
        assert_eq!(INDICATOR_DOT_PX, 7.0);
        assert_eq!(INDICATOR_GAP_PX, 6.0);
        assert_eq!(INLINE_ICON_GAP_PX, 4.0);
    }

    #[test]
    fn window_menu_popup_is_compact_and_left_aligned_to_click() {
        let rect = popup_rect_for("window-42", 1800.0, 1125.0, 30.0, 900.0, 232.0, 240.0);
        assert_eq!(
            rect,
            PopupRect {
                left: 900.0,
                top: 36.0,
                width: 232.0,
                height: 240.0,
            }
        );

        // Ordinary panel remains centered with its own width.
        let normal = popup_rect_for("main", 1800.0, 1125.0, 30.0, 900.0, 380.0, 240.0);
        assert_eq!(normal.left, 710.0);
        assert_eq!(normal.width, 380.0);

        // Left alignment clamps at both display edges.
        let right = popup_rect_for("window-42", 1800.0, 1125.0, 30.0, 1790.0, 232.0, 240.0);
        assert_eq!(right.left, 1800.0 - 232.0 - PANEL_GAP);
        let left = popup_rect_for("window-42", 1800.0, 1125.0, 30.0, 1.0, 232.0, 240.0);
        assert_eq!(left.left, PANEL_GAP);
        assert_eq!(left.left + left.width, PANEL_GAP + 232.0);

        // Available height is capped below the bar; tiny screens stay onscreen.
        let tall = popup_rect_for("window-42", 1800.0, 1125.0, 30.0, 900.0, 232.0, 5000.0);
        assert_eq!(tall.height, popup_max_height(1125.0, 30.0));
        assert!(tall.top + tall.height <= 1125.0 + 0.001);
        let tiny = popup_rect_for("window-42", 200.0, 100.0, 30.0, 150.0, 232.0, 500.0);
        assert_eq!(tiny.left, 0.0);
        assert_eq!(tiny.height, popup_max_height(100.0, 30.0));
        assert_eq!(tiny.top, 36.0);
    }

    #[test]
    fn popup_geometry_reuse_requires_same_width_top_and_position() {
        let existing = popup_rect_for("window-42", 1800.0, 1125.0, 30.0, 900.0, 232.0, 240.0);
        let taller = popup_rect_for("window-42", 1800.0, 1125.0, 30.0, 900.0, 232.0, 400.0);
        assert!(popup_geometry_compatible(existing, taller));

        let ordinary = popup_rect_for("main", 1800.0, 1125.0, 30.0, 900.0, 380.0, 240.0);
        assert!(!popup_geometry_compatible(existing, ordinary));
        let moved = popup_rect_for("window-42", 1800.0, 1125.0, 30.0, 100.0, 232.0, 240.0);
        assert!(!popup_geometry_compatible(existing, moved));
        let mut different_top = taller;
        different_top.top += 10.0;
        assert!(!popup_geometry_compatible(existing, different_top));
    }

    #[test]
    fn action_keys_use_window_and_tray_prefixes() {
        assert_eq!(window_menu_key(42), "window-42");
        assert!(is_window_menu("window-42"));
        assert!(!is_window_menu("tray-42"));
        assert!(is_tray_key("tray-42"));
        assert!(!is_tray_key("window-42"));
        assert!(is_tray_menu("tray-menu-7"));
        assert!(is_tray_menu("tray-menu-7-1_2"));
        assert!(!is_tray_menu("tray-7"));
        assert!(!is_tray_menu("window-7"));
    }

    #[test]
    fn panel_keys_map_to_module_centers() {
        assert_eq!(panel_anchor_module("audio"), Some("sound"));
        assert_eq!(panel_anchor_module("wifi"), Some("network"));
        assert_eq!(panel_anchor_module("mobile"), Some("network"));
        assert_eq!(panel_anchor_module("power"), Some("power"));
        assert_eq!(panel_anchor_module("calendar"), Some("clock"));
        assert_eq!(panel_anchor_module("main"), None);
        assert_eq!(panel_anchor_module("cpu"), None);
        assert_eq!(panel_anchor_module("profile"), None);
    }

    #[test]
    fn escape_aliases_and_held_suppression() {
        assert!(is_escape_key("escape"));
        assert!(is_escape_key("esc"));
        assert!(!is_escape_key("enter"));
        assert!(suppress_repeating_escape("escape", true));
        assert!(suppress_repeating_escape("esc", true));
        assert!(!suppress_repeating_escape("escape", false));
        assert!(!suppress_repeating_escape("enter", true));
    }

    #[test]
    fn tooltip_rect_is_below_bar_and_clamps_edges() {
        let mut measure = |line: &str| line.chars().count() as f32 * 7.0;
        let rect = tooltip_rect(1800.0, 1125.0, 30.0, 900.0, "tooltip", &mut measure).unwrap();
        assert_eq!(rect.top, 36.0);
        assert_eq!(rect.width, 7.0 * 7.0 + 16.0);
        assert_eq!(rect.height, 16.0 + 8.0);
        assert!((rect.left + rect.width / 2.0 - 900.0).abs() < 0.001);

        let left = tooltip_rect(1800.0, 1125.0, 30.0, 0.0, "tooltip", &mut measure).unwrap();
        assert_eq!(left.left, PANEL_GAP);
        let right = tooltip_rect(1800.0, 1125.0, 30.0, 1800.0, "tooltip", &mut measure).unwrap();
        assert!((right.left + right.width - (1800.0 - PANEL_GAP)).abs() < 0.001);
    }

    #[test]
    fn multiline_and_long_tooltips_grow_beyond_bar_height() {
        let mut measure = |line: &str| line.chars().count() as f32 * 7.0;
        let rect = tooltip_rect(
            1800.0,
            1125.0,
            30.0,
            900.0,
            "first line\nsecond line",
            &mut measure,
        )
        .unwrap();
        assert_eq!(rect.height, 2.0 * 16.0 + 8.0);
        assert!(rect.height > 30.0);

        let long = "word ".repeat(120);
        let rect = tooltip_rect(800.0, 600.0, 30.0, 400.0, &long, &mut measure).unwrap();
        assert!(rect.width <= 800.0 - 2.0 * PANEL_GAP + 0.001);
        assert!(rect.height > 16.0);
        assert!(rect.left >= PANEL_GAP - 0.001);
        assert!(rect.left + rect.width <= 800.0 - PANEL_GAP + 0.001);
    }

    #[test]
    fn tooltip_vertical_clamp_keeps_tiny_screens_inside() {
        let mut measure = |line: &str| line.chars().count() as f32 * 7.0;
        let rect = tooltip_rect(400.0, 50.0, 30.0, 200.0, "a\nb\nc", &mut measure).unwrap();
        assert_eq!(rect.height, 3.0 * 16.0 + 8.0);
        assert_eq!(rect.top, 0.0);
        assert!(tooltip_rect(400.0, 50.0, 30.0, 200.0, "", &mut measure).is_none());
    }
}
