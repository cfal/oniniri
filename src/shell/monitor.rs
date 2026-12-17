//! Pure monitor/output matching and placeholder screen construction.

use crate::model::{Item, Screen};
use std::collections::HashMap;

const GEOMETRY_TOLERANCE: f32 = 32.0;
const SIZE_TOLERANCE: f32 = 2.0;
const CONNECTOR_SCORE: u32 = 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u64,
    pub name: Option<String>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Extract the connector name from GPUI's Wayland display debug representation.
pub fn parse_display_name(debug: &str) -> Option<String> {
    let marker = "name: Some(\"";
    let start = debug.find(marker)? + marker.len();
    let rest = &debug[start..];
    let end = rest.find("\")")?;
    let raw = &rest[..end];
    if raw.is_empty() {
        return None;
    }
    let mut name = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => name.push('"'),
                Some('\\') => name.push('\\'),
                Some(other) => {
                    name.push('\\');
                    name.push(other);
                }
                None => name.push('\\'),
            }
        } else {
            name.push(ch);
        }
    }
    Some(name)
}

pub fn placeholder_screen(display: &DisplayInfo) -> Screen {
    Screen {
        epoch: 0,
        focused: false,
        global_focus: None,
        focus_revision: 0,
        name: display.name.clone().unwrap_or_default(),
        x: display.x.round() as i32,
        y: display.y.round() as i32,
        width: display.width.round().max(0.0) as u32,
        height: display.height.round().max(0.0) as u32,
        tasks: Vec::new(),
        workspace: None,
        rate: Item::default(),
    }
}

fn geometry_score(display: &DisplayInfo, screen: &Screen) -> Option<u32> {
    let dx = (display.x - screen.x as f32).abs();
    let dy = (display.y - screen.y as f32).abs();
    if dx > GEOMETRY_TOLERANCE || dy > GEOMETRY_TOLERANCE {
        return None;
    }
    let dw = display.width.max(1.0);
    let dh = display.height.max(1.0);
    let sw = screen.width as f32;
    let sh = screen.height as f32;
    if (dw - sw).abs() <= SIZE_TOLERANCE && (dh - sh).abs() <= SIZE_TOLERANCE {
        return Some(100);
    }
    let ratio_x = sw / dw;
    let ratio_y = sh / dh;
    if (0.4..=4.0).contains(&ratio_x) && (ratio_x - ratio_y).abs() <= 0.05 {
        let closeness = ((ratio_x - 1.0).abs() * 10.0).round() as u32;
        return Some(60u32.saturating_sub(closeness.min(59)));
    }
    None
}

/// Score how well a display and screen identify the same output.
///
/// Conflicting connector names are never overridden by matching geometry.
/// Equal connector names take precedence over geometry because fractional
/// scaling makes GPUI and Niri disagree on logical bounds. When one side lacks
/// a connector name, geometry corroborates the pairing.
fn pair_score(display: &DisplayInfo, screen: &Screen) -> Option<u32> {
    let display_name = display.name.as_deref().filter(|name| !name.is_empty());
    let screen_name = (!screen.name.is_empty()).then_some(screen.name.as_str());
    match (display_name, screen_name) {
        (Some(a), Some(b)) if a == b => Some(CONNECTOR_SCORE),
        (Some(_), Some(_)) => None,
        _ => geometry_score(display, screen),
    }
}

/// Match each display (keyed by [`DisplayInfo::id`]) to at most one Screen.
///
/// A match is accepted only when it is the unique best candidate for both the
/// display and the screen (mutual unique best). This forbids conflicting
/// connector names, avoids sharing a screen between competing displays, and
/// leaves unknown or ambiguous displays unmatched rather than guessing.
pub fn match_screens(displays: &[DisplayInfo], screens: &[Screen]) -> HashMap<u64, Option<Screen>> {
    let mut result: HashMap<u64, Option<Screen>> =
        displays.iter().map(|display| (display.id, None)).collect();
    if displays.is_empty() || screens.is_empty() {
        return result;
    }

    let scores: Vec<Vec<Option<u32>>> = displays
        .iter()
        .map(|display| {
            screens
                .iter()
                .map(|screen| pair_score(display, screen))
                .collect()
        })
        .collect();

    for (display_index, display) in displays.iter().enumerate() {
        let best_display_score = scores[display_index]
            .iter()
            .filter_map(|score| *score)
            .max();
        let Some(best_display_score) = best_display_score else {
            continue;
        };
        let best_screens: Vec<usize> = scores[display_index]
            .iter()
            .enumerate()
            .filter_map(|(screen_index, score)| {
                (*score == Some(best_display_score)).then_some(screen_index)
            })
            .collect();
        if best_screens.len() != 1 {
            continue;
        }
        let screen_index = best_screens[0];

        let best_screen_score = scores.iter().filter_map(|row| row[screen_index]).max();
        let Some(best_screen_score) = best_screen_score else {
            continue;
        };
        let best_displays: Vec<usize> = scores
            .iter()
            .enumerate()
            .filter_map(|(other_display, row)| {
                (row[screen_index] == Some(best_screen_score)).then_some(other_display)
            })
            .collect();
        if best_displays.len() == 1 && best_displays[0] == display_index {
            result.insert(display.id, Some(screens[screen_index].clone()));
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Task;

    fn display(id: u64, name: Option<&str>, x: f32, y: f32, w: f32, h: f32) -> DisplayInfo {
        DisplayInfo {
            id,
            name: name.map(str::to_string),
            x,
            y,
            width: w,
            height: h,
        }
    }

    fn screen(name: &str, x: i32, y: i32, w: u32, h: u32, task: &str) -> Screen {
        Screen {
            name: name.to_string(),
            x,
            y,
            width: w,
            height: h,
            tasks: vec![Task {
                id: 1,
                title: task.to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn parses_wayland_debug_name() {
        let debug = "WaylandDisplay { id: ObjectId(7), name: Some(\"eDP-1\"), bounds: Bounds { origin: Point { x: 0.0, y: 0.0 }, size: Size { width: 1440.0, height: 900.0 } } }";
        assert_eq!(parse_display_name(debug), Some("eDP-1".to_string()));
        assert_eq!(parse_display_name("WaylandDisplay { name: None }"), None);
        assert_eq!(parse_display_name("OtherPlatformDisplay { .. }"), None);
    }

    #[test]
    fn connector_match_wins_over_geometry() {
        let displays = vec![
            display(1, Some("eDP-1"), 0.0, 0.0, 1440.0, 900.0),
            display(2, Some("DP-1"), 1800.0, 0.0, 1920.0, 1080.0),
        ];
        let screens = vec![
            screen("DP-1", 1800, 0, 1920, 1080, "right"),
            screen("eDP-1", 0, 0, 1800, 1125, "left"),
        ];
        let matched = match_screens(&displays, &screens);
        assert_eq!(matched[&1].as_ref().unwrap().name, "eDP-1");
        assert_eq!(matched[&2].as_ref().unwrap().name, "DP-1");
    }

    #[test]
    fn conflicting_connector_names_never_geometry_match() {
        // Display DP-1 and screen DP-2 share identical geometry: must not pair.
        let displays = vec![display(1, Some("DP-1"), 0.0, 0.0, 1920.0, 1080.0)];
        let screens = vec![screen("DP-2", 0, 0, 1920, 1080, "wrong")];
        let matched = match_screens(&displays, &screens);
        assert!(matched[&1].is_none());
    }

    #[test]
    fn competing_displays_do_not_share_a_screen() {
        // Two unnamed displays with the same geometry compete for one screen.
        let displays = vec![
            display(1, None, 0.0, 0.0, 1920.0, 1080.0),
            display(2, None, 0.0, 0.0, 1920.0, 1080.0),
        ];
        let screens = vec![screen("DP-1", 0, 0, 1920, 1080, "only")];
        let matched = match_screens(&displays, &screens);
        assert!(matched[&1].is_none());
        assert!(matched[&2].is_none());

        // A named display wins its own connector; the competing unnamed display
        // cannot fall back to the same screen by geometry.
        let displays = vec![
            display(1, None, 0.0, 0.0, 1920.0, 1080.0),
            display(2, Some("DP-1"), 0.0, 0.0, 1920.0, 1080.0),
        ];
        let screens = vec![screen("DP-1", 0, 0, 1920, 1080, "named")];
        let matched = match_screens(&displays, &screens);
        assert!(matched[&1].is_none());
        assert_eq!(matched[&2].as_ref().unwrap().name, "DP-1");
    }

    #[test]
    fn unknown_display_requires_unique_geometry_match() {
        let displays = vec![display(1, None, 0.0, 0.0, 1920.0, 1080.0)];
        let screens = vec![screen("DP-1", 0, 0, 1920, 1080, "geometry")];
        let matched = match_screens(&displays, &screens);
        assert_eq!(matched[&1].as_ref().unwrap().name, "DP-1");

        // Geometry that does not match stays unmatched even with one output.
        let screens = vec![screen("DP-1", 400, 300, 1920, 1080, "far")];
        let matched = match_screens(&displays, &screens);
        assert!(matched[&1].is_none());
    }

    #[test]
    fn fractional_scale_geometry_fallback_matches_unique_ratio() {
        let displays = vec![display(1, None, 0.0, 0.0, 1440.0, 900.0)];
        let screens = vec![screen("eDP-1", 0, 0, 1800, 1125, "left")];
        let matched = match_screens(&displays, &screens);
        let matched = matched[&1].as_ref().expect("matched by scaled geometry");
        assert_eq!(matched.name, "eDP-1");
        assert_eq!(matched.tasks.len(), 1);
    }

    #[test]
    fn ambiguous_identical_geometry_does_not_guess() {
        let displays = vec![
            display(1, None, 0.0, 0.0, 1920.0, 1080.0),
            display(2, None, 0.0, 0.0, 1920.0, 1080.0),
        ];
        let screens = vec![
            screen("DP-1", 0, 0, 1920, 1080, "a"),
            screen("DP-2", 0, 0, 1920, 1080, "b"),
        ];
        let matched = match_screens(&displays, &screens);
        assert!(matched[&1].is_none());
        assert!(matched[&2].is_none());
    }

    #[test]
    fn unmatched_display_gets_empty_placeholder_without_foreign_tasks() {
        let displays = vec![
            display(1, Some("DP-2"), 1920.0, 0.0, 1920.0, 1080.0),
            display(2, Some("DP-1"), 0.0, 0.0, 1920.0, 1080.0),
        ];
        let screens = vec![screen("DP-1", 0, 0, 1920, 1080, "foreign")];
        let matched = match_screens(&displays, &screens);
        assert!(matched[&1].is_none());
        assert_eq!(matched[&2].as_ref().unwrap().name, "DP-1");
        let placeholder = placeholder_screen(&displays[0]);
        assert!(placeholder.tasks.is_empty());
        assert_eq!(placeholder.name, "DP-2");
        assert_eq!(placeholder.width, 1920);
        assert_eq!(placeholder.height, 1080);
    }

    #[test]
    fn no_single_display_fallback_when_connector_and_geometry_disagree() {
        let displays = vec![display(9, Some("HDMI-A-1"), 100.0, 100.0, 800.0, 600.0)];
        let screens = vec![screen("eDP-1", 500, 300, 1000, 700, "only")];
        let matched = match_screens(&displays, &screens);
        assert!(matched[&9].is_none());
    }
}
