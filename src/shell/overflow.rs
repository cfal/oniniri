//! Pure right-side module width planning and overflow-menu grouping.

use crate::model::{Config, Indicator, Item, Panel, Row, Screen, Snapshot};
use crate::shell::layout::{
    BAR_FONT_PX, INDICATOR_DOT_PX, INDICATOR_GAP_PX, INLINE_ICON_GAP_PX, MODULE_PADDING_X,
    OVERFLOW_KEY, SPEED_MODULE_WIDTH, module_icon_width,
};

const EPS: f32 = 0.01;

/// Shared overflow trigger label, used by both the bar button and its width
/// measurement so the two cannot drift apart.
pub const OVERFLOW_BUTTON_TEXT: &str = "\u{2026}";
const STRIP_SCROLL_CONTROL_WIDTH: f32 = 20.0;
const STRIP_WORKSPACE_PADDING_X: f32 = 7.0;
const STRIP_WORKSPACE_ICON_WIDTH: f32 = 16.0;
const STRIP_WORKSPACE_ICON_GAP: f32 = 4.0;

#[derive(Clone, Debug, PartialEq)]
pub struct ModuleEntry {
    pub module: String,
    pub width: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverflowPlan {
    /// Module names rendered directly on the bar, in configuration order.
    pub visible: Vec<String>,
    /// Module names moved into the overflow popup, in configuration order.
    pub collapsed: Vec<String>,
    /// Whether the overflow trigger button is shown.
    pub overflow: bool,
}

pub fn item_is_visible(item: &Item) -> bool {
    !item.text.is_empty() || item.icon.is_some()
}

/// Bar text visibility for one item. Tray items with an icon render as icons
/// only on the bar; their text label is kept in the model for tooltips and the
/// overflow menu. All other modules keep their text.
pub fn bar_item_shows_text(module: &str, item: &Item) -> bool {
    if item.text.is_empty() {
        return false;
    }
    !(module == "tray" && item.icon.is_some())
}

/// Only an explicit enabled indicator appends the 7 px green dot with a 4 px
/// gap to the right of the bar item.
pub fn shows_on_indicator(item: &Item) -> bool {
    item.indicator == Some(Indicator::On)
}

pub fn indicator_extra_width(item: &Item) -> f32 {
    if shows_on_indicator(item) {
        INDICATOR_GAP_PX + INDICATOR_DOT_PX
    } else {
        0.0
    }
}

/// Gap between numeric text and an inline icon for sound, network, brightness
/// and power. It applies only when both text and icon are shown; tray items
/// with icons are icon-only and other modules keep their tight layout.
pub fn inline_icon_gap(module: &str, item: &Item) -> f32 {
    if matches!(module, "sound" | "network" | "brightness" | "power")
        && item.icon.is_some()
        && bar_item_shows_text(module, item)
    {
        INLINE_ICON_GAP_PX
    } else {
        0.0
    }
}

/// Lower rank collapses earlier when space is tight. Clock is protected separately.
pub fn collapse_rank(module: &str) -> u8 {
    match module {
        "speed" => 0,
        "power" => 2,
        "brightness" => 5,
        "bluetooth" => 6,
        "network" => 7,
        "tray" => 8,
        "sound" => 9,
        _ => 6,
    }
}

pub fn is_protected(module: &str) -> bool {
    module == "clock"
}

fn item_width(
    module: &str,
    item: &Item,
    font_size: f32,
    measure: &mut dyn FnMut(&str, f32) -> f32,
) -> f32 {
    if !item_is_visible(item) {
        return 0.0;
    }
    let mut content = 0.0;
    if bar_item_shows_text(module, item) {
        let text_width = item
            .text
            .split('\n')
            .map(|line| measure(line, font_size))
            .fold(0.0f32, f32::max);
        content += text_width;
    }
    if item.icon.is_some() {
        content += inline_icon_gap(module, item) + module_icon_width(module);
    }
    content += indicator_extra_width(item);
    content + MODULE_PADDING_X * 2.0
}

pub fn overflow_button_width(measure: &mut dyn FnMut(&str, f32) -> f32) -> f32 {
    MODULE_PADDING_X * 2.0 + measure(OVERFLOW_BUTTON_TEXT, BAR_FONT_PX).max(BAR_FONT_PX * 0.5)
}

/// Right-side module widths in `config.bar.right` order.
pub fn right_entries(
    snapshot: &Snapshot,
    config: &Config,
    _screen: &Screen,
    measure: &mut dyn FnMut(&str, f32) -> f32,
) -> Vec<ModuleEntry> {
    let mut entries = Vec::new();
    for name in &config.bar.right {
        let width = match name.as_str() {
            // Legacy idle bar module is retired; never allocate bar width.
            "workspace" | "idle" => continue,
            "speed" => {
                let visible = snapshot
                    .items("speed")
                    .iter()
                    .filter(|item| item_is_visible(item))
                    .count();
                // Constant width regardless of the current readings; no
                // per-tick text measurement and identical hit bounds on the bar.
                visible as f32 * SPEED_MODULE_WIDTH
            }
            other => snapshot
                .visible_items(other)
                .filter(|item| item_is_visible(item))
                .map(|item| item_width(other, item, BAR_FONT_PX, measure))
                .sum(),
        };
        if width > 0.0 {
            entries.push(ModuleEntry {
                module: name.clone(),
                width,
            });
        }
    }
    entries
}

fn strip_workspace_width(item: &Item, min_button_width: f32) -> f32 {
    let icon = if item.icon.is_some() {
        STRIP_WORKSPACE_ICON_WIDTH + STRIP_WORKSPACE_ICON_GAP
    } else {
        0.0
    };
    let text = item.text.chars().count() as f32 * 7.5;
    let raw = STRIP_WORKSPACE_PADDING_X * 2.0 + icon + text;
    raw.clamp(28.0_f32.min(min_button_width), 140.0)
}

/// Width the strip must be able to occupy so the active task (and workspace
/// chooser when present) can stay visible. The right side collapses around this.
pub fn minimum_strip_width(screen: &Screen, config: &Config) -> f32 {
    let min_button_width = config.bar.button_min_width.max(1) as f32;
    let mut total = 0.0;
    if let Some(workspace) = &screen.workspace {
        total += strip_workspace_width(workspace, min_button_width);
    }
    if !screen.tasks.is_empty() {
        let task_width = if screen.tasks.len() > 1 {
            min_button_width + 2.0 * STRIP_SCROLL_CONTROL_WIDTH
        } else {
            min_button_width
        };
        total += task_width;
    }
    total
}

pub fn plan_overflow(
    entries: &[ModuleEntry],
    extra_right_width: f32,
    overflow_width: f32,
    bar_width: f32,
    min_strip_width: f32,
) -> OverflowPlan {
    let budget = (bar_width - min_strip_width - extra_right_width).max(0.0);
    let mut collapsed_flags = vec![false; entries.len()];

    let used_width = |flags: &[bool]| -> f32 {
        let visible: f32 = entries
            .iter()
            .zip(flags)
            .filter(|(_, collapsed)| !**collapsed)
            .map(|(entry, _)| entry.width)
            .sum();
        let has_collapsed = flags.iter().any(|collapsed| *collapsed);
        visible + if has_collapsed { overflow_width } else { 0.0 }
    };

    while used_width(&collapsed_flags) > budget + EPS {
        let candidate = entries
            .iter()
            .enumerate()
            .filter(|(index, entry)| !collapsed_flags[*index] && !is_protected(&entry.module))
            .min_by(|(left_index, left), (right_index, right)| {
                collapse_rank(&left.module)
                    .cmp(&collapse_rank(&right.module))
                    .then_with(|| right_index.cmp(left_index))
            })
            .map(|(index, _)| index);
        let Some(index) = candidate else {
            break;
        };
        collapsed_flags[index] = true;
    }

    let mut visible = Vec::new();
    let mut collapsed = Vec::new();
    for (entry, collapsed_flag) in entries.iter().zip(collapsed_flags) {
        if collapsed_flag {
            collapsed.push(entry.module.clone());
        } else {
            visible.push(entry.module.clone());
        }
    }
    let overflow = !collapsed.is_empty();
    OverflowPlan {
        visible,
        collapsed,
        overflow,
    }
}

pub fn items_for_module(snapshot: &Snapshot, _screen: &Screen, module: &str) -> Vec<Item> {
    match module {
        "idle" => Vec::new(),
        other => snapshot
            .bar_items(other)
            .into_iter()
            .filter(item_is_visible)
            .collect(),
    }
}

/// Build the popup shown from the overflow trigger. Collapsed module items keep
/// their original actions so navigation, toggles, tray menus and scrolling work.
pub fn overflow_panel(collapsed: &[String], snapshot: &Snapshot, screen: &Screen) -> Panel {
    let mut rows = Vec::new();
    for module in collapsed {
        let mut items = items_for_module(snapshot, screen, module);
        for item in &mut items {
            if item.text.is_empty() {
                item.text = item
                    .tooltip
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| module.clone());
            }
        }
        if !items.is_empty() {
            rows.push(Row::Buttons(items));
        }
    }
    if rows.is_empty() {
        rows.push(Row::Text("No hidden modules".to_string()));
    }
    Panel {
        title: format!("More modules ({})", collapsed.len()),
        radio: None,
        rows,
    }
}

pub fn is_overflow_key(key: &str) -> bool {
    key == OVERFLOW_KEY
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Action, Command, Service, Task, View};
    use std::sync::Arc;

    fn entry(module: &str, width: f32) -> ModuleEntry {
        ModuleEntry {
            module: module.to_string(),
            width,
        }
    }

    #[test]
    fn collapse_order_frees_low_priority_modules_first_and_keeps_clock() {
        let entries = vec![
            entry("sound", 40.0),
            entry("power", 40.0),
            entry("clock", 50.0),
            entry("speed", 30.0),
        ];
        let plan = plan_overflow(&entries, 0.0, 28.0, 240.0, 120.0);
        assert!(plan.overflow);
        assert_eq!(plan.visible, vec!["sound", "clock"]);
        assert_eq!(plan.collapsed, vec!["power", "speed"]);
    }

    #[test]
    fn wide_bar_keeps_every_module_and_no_overflow() {
        let entries = vec![
            entry("clock", 50.0),
            entry("speed", 30.0),
            entry("power", 40.0),
        ];
        let plan = plan_overflow(&entries, 30.0, 28.0, 800.0, 120.0);
        assert!(!plan.overflow);
        assert!(plan.collapsed.is_empty());
        assert_eq!(plan.visible, vec!["clock", "speed", "power"]);
    }

    #[test]
    fn clock_is_never_collapsed_even_at_extreme_widths() {
        let entries = vec![
            entry("clock", 50.0),
            entry("sound", 40.0),
            entry("tray", 64.0),
        ];
        let plan = plan_overflow(&entries, 0.0, 28.0, 120.0, 60.0);
        assert!(plan.overflow);
        assert_eq!(plan.visible, vec!["clock"]);
        assert_eq!(plan.collapsed, vec!["sound", "tray"]);
    }

    #[test]
    fn minimum_strip_width_reserves_active_task_and_workspace() {
        let config = Config::default();
        let empty = Screen::default();
        assert_eq!(minimum_strip_width(&empty, &config), 0.0);

        let one_task = Screen {
            tasks: vec![Task::default()],
            ..Default::default()
        };
        assert_eq!(minimum_strip_width(&one_task, &config), 80.0);

        let mut two_tasks = one_task.clone();
        two_tasks.tasks.push(Task::default());
        assert_eq!(minimum_strip_width(&two_tasks, &config), 120.0);

        let mut workspace_screen = one_task;
        workspace_screen.workspace = Some(Item {
            id: "workspace".into(),
            text: "2 (3)".into(),
            icon: Some(crate::model::Icon::Name("folder".into())),
            ..Default::default()
        });
        let width = minimum_strip_width(&workspace_screen, &config);
        assert!(width > 80.0 && width <= 220.0);
    }

    #[test]
    fn right_entries_measure_modules_trays_and_power() {
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.items.insert(
            "sound".into(),
            vec![Item {
                id: "sound".into(),
                text: "50".into(),
                icon: Some(crate::model::Icon::Name("volume".into())),
                ..Default::default()
            }],
        );
        view.items.insert(
            "tray".into(),
            vec![
                Item {
                    id: "tray-1".into(),
                    text: "A".into(),
                    ..Default::default()
                },
                Item {
                    id: "tray-2".into(),
                    text: "B".into(),
                    ..Default::default()
                },
            ],
        );
        view.items.insert(
            "speed".into(),
            vec![Item {
                id: "speed".into(),
                text: "1K\n2K".into(),
                ..Default::default()
            }],
        );
        view.items.insert(
            "power".into(),
            vec![Item {
                id: "power".into(),
                text: "85%".into(),
                indicator: Some(Indicator::On),
                ..Default::default()
            }],
        );
        view.items.insert(
            "idle".into(),
            vec![Item {
                id: "idle".into(),
                text: "eye".into(),
                ..Default::default()
            }],
        );
        snapshot.views.insert(Service::Network, Arc::new(view));

        let config = Config {
            bar: crate::model::BarConfig {
                right: vec![
                    "idle".into(),
                    "sound".into(),
                    "tray".into(),
                    "speed".into(),
                    "power".into(),
                    "clock".into(),
                ],
                ..Default::default()
            },
            ..Default::default()
        };
        let mut fonts = Vec::new();
        let mut measure = |text: &str, font: f32| {
            fonts.push((text.to_string(), font));
            text.chars().count() as f32 * 7.0
        };
        let entries = right_entries(&snapshot, &config, &Screen::default(), &mut measure);
        let names: Vec<&str> = entries.iter().map(|e| e.module.as_str()).collect();
        // Retired idle module never gets a bar entry or width.
        assert_eq!(names, vec!["sound", "tray", "speed", "power"]);
        // Sound: 2 chars text + 4px inline icon gap + 16px icon + 14px padding.
        assert_eq!(
            entries[0].width,
            2.0 * 7.0 + INLINE_ICON_GAP_PX + 16.0 + 14.0
        );
        // Tray: two text items.
        assert_eq!(entries[1].width, 2.0 * (7.0 + 14.0));
        // Speed uses a fixed module width and never measures its changing text.
        assert_eq!(entries[2].width, SPEED_MODULE_WIDTH);
        assert!(!fonts.iter().any(|(text, _)| text == "1K" || text == "2K"));
        // Power: 3 chars text + 14px padding + 4px gap + 7px indicator dot.
        assert_eq!(
            entries[3].width,
            3.0 * 7.0 + 14.0 + INDICATOR_GAP_PX + INDICATOR_DOT_PX
        );
    }

    #[test]
    fn inline_icon_gap_applies_to_all_four_modules_only_with_text_and_icon() {
        let icon = Some(crate::model::Icon::Name("profile-balanced-symbolic".into()));
        let mut measure = |text: &str, _font: f32| text.chars().count() as f32 * 7.0;
        for module in ["sound", "network", "brightness", "power"] {
            let item = Item {
                id: module.into(),
                text: "80%".into(),
                icon: icon.clone(),
                ..Default::default()
            };
            assert_eq!(inline_icon_gap(module, &item), INLINE_ICON_GAP_PX);
            let icon_width = module_icon_width(module);
            assert_eq!(
                item_width(module, &item, BAR_FONT_PX, &mut measure),
                3.0 * 7.0 + INLINE_ICON_GAP_PX + icon_width + 14.0
            );

            let mut with_dot = item.clone();
            with_dot.indicator = Some(Indicator::On);
            assert_eq!(
                item_width(module, &with_dot, BAR_FONT_PX, &mut measure),
                3.0 * 7.0
                    + INLINE_ICON_GAP_PX
                    + icon_width
                    + 14.0
                    + INDICATOR_GAP_PX
                    + INDICATOR_DOT_PX
            );

            let text_only = Item {
                id: module.into(),
                text: "80%".into(),
                ..Default::default()
            };
            assert_eq!(inline_icon_gap(module, &text_only), 0.0);
            assert_eq!(
                item_width(module, &text_only, BAR_FONT_PX, &mut measure),
                3.0 * 7.0 + 14.0
            );

            let icon_only = Item {
                id: module.into(),
                icon: icon.clone(),
                ..Default::default()
            };
            assert_eq!(inline_icon_gap(module, &icon_only), 0.0);
            assert_eq!(
                item_width(module, &icon_only, BAR_FONT_PX, &mut measure),
                icon_width + 14.0
            );
        }

        let other = Item {
            id: "clock".into(),
            text: "80%".into(),
            icon: icon.clone(),
            ..Default::default()
        };
        assert_eq!(inline_icon_gap("clock", &other), 0.0);
        assert_eq!(
            item_width("clock", &other, BAR_FONT_PX, &mut measure),
            3.0 * 7.0 + module_icon_width("clock") + 14.0
        );
    }

    #[test]
    fn legacy_idle_is_absent_from_overflow_panel_items() {
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.items.insert(
            "idle".into(),
            vec![Item {
                id: "idle".into(),
                text: "Idle inhibitor off".into(),
                left: Action::Inhibit,
                ..Default::default()
            }],
        );
        snapshot.views.insert(Service::System, Arc::new(view));
        let panel = overflow_panel(&["idle".to_string()], &snapshot, &Screen::default());
        assert!(matches!(&panel.rows[0], Row::Text(text) if text.contains("No hidden")));
    }

    #[test]
    fn power_indicator_dot_is_measured_only_when_on() {
        let base = Item {
            id: "power".into(),
            text: "85%".into(),
            ..Default::default()
        };
        let mut measure = |text: &str, _font: f32| text.chars().count() as f32 * 7.0;
        let without = item_width("power", &base, BAR_FONT_PX, &mut measure);
        assert_eq!(without, 3.0 * 7.0 + 14.0);

        for indicator in [Indicator::Off, Indicator::Unknown] {
            let mut item = base.clone();
            item.indicator = Some(indicator);
            assert!(!shows_on_indicator(&item));
            assert_eq!(
                item_width("power", &item, BAR_FONT_PX, &mut measure),
                without
            );
        }

        let mut on = base.clone();
        on.indicator = Some(Indicator::On);
        assert!(shows_on_indicator(&on));
        assert_eq!(
            item_width("power", &on, BAR_FONT_PX, &mut measure),
            without + INDICATOR_GAP_PX + INDICATOR_DOT_PX
        );
    }

    #[test]
    fn power_icon_and_charging_gap_match_bar_measurements() {
        let item = Item {
            id: "power".into(),
            text: "80%".into(),
            icon: Some(crate::model::Icon::Name(
                "power-profile-balanced-symbolic".into(),
            )),
            indicator: Some(Indicator::On),
            ..Default::default()
        };
        let mut measure = |text: &str, _font: f32| text.chars().count() as f32 * 7.0;
        let width = item_width("power", &item, BAR_FONT_PX, &mut measure);
        assert_eq!(width, 3.0 * 7.0 + 4.0 + 13.0 + 14.0 + 6.0 + 7.0);
        assert_eq!(module_icon_width("power"), 13.0);
        assert_eq!(INDICATOR_GAP_PX, 6.0);

        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.items.insert("power".into(), vec![item]);
        snapshot.views.insert(Service::System, Arc::new(view));
        let config = Config {
            bar: crate::model::BarConfig {
                right: vec!["power".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let entries = right_entries(
            &snapshot,
            &config,
            &Screen::default(),
            &mut |text: &str, _font: f32| text.chars().count() as f32 * 7.0,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].module, "power");
        assert_eq!(entries[0].width, width);
    }

    #[test]
    fn bluetooth_icon_uses_13px_in_width_planner_and_other_modules_keep_16px() {
        let icon = Some(crate::model::Icon::Name("bluetooth-active-symbolic".into()));
        let bluetooth = Item {
            id: "bluetooth".into(),
            text: "2".into(),
            icon: icon.clone(),
            ..Default::default()
        };
        let network = Item {
            id: "network".into(),
            text: "2".into(),
            icon,
            ..Default::default()
        };
        let mut measure = |text: &str, _font: f32| text.chars().count() as f32 * 7.0;
        let bt_width = item_width("bluetooth", &bluetooth, BAR_FONT_PX, &mut measure);
        let net_width = item_width("network", &network, BAR_FONT_PX, &mut measure);
        assert_eq!(bt_width, 7.0 + 13.0 + 14.0);
        assert_eq!(net_width, 7.0 + INLINE_ICON_GAP_PX + 16.0 + 14.0);
        assert_eq!(bt_width, net_width - 3.0 - INLINE_ICON_GAP_PX);
    }

    #[test]
    fn speed_width_and_overflow_plan_do_not_change_across_values() {
        let samples = [
            "0K▾\n0K▴",
            "1K▾\n2K▴",
            "999M▾\n9.9G▴",
            "123M▾\n45K▴",
            "999G▾\n999G▴",
        ];
        let mut reference: Option<(f32, Vec<ModuleEntry>, OverflowPlan)> = None;
        for text in samples {
            let mut snapshot = Snapshot::default();
            let mut view = View::default();
            view.items.insert(
                "speed".into(),
                vec![Item {
                    id: "speed".into(),
                    text: text.into(),
                    ..Default::default()
                }],
            );
            view.items.insert(
                "clock".into(),
                vec![Item {
                    id: "clock".into(),
                    text: "12:00".into(),
                    ..Default::default()
                }],
            );
            snapshot.views.insert(Service::Network, Arc::new(view));
            let config = Config {
                bar: crate::model::BarConfig {
                    right: vec!["speed".into(), "clock".into()],
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut measured = Vec::new();
            let mut measure = |text: &str, font: f32| {
                measured.push((text.to_string(), font));
                text.chars().count() as f32 * 7.0
            };
            let entries = right_entries(&snapshot, &config, &Screen::default(), &mut measure);
            assert_eq!(
                entries
                    .iter()
                    .find(|entry| entry.module == "speed")
                    .map(|entry| entry.width),
                Some(SPEED_MODULE_WIDTH)
            );
            assert!(!measured.iter().any(|(text, font)| text.contains('▾')
                || text.contains('▴')
                || *font == crate::shell::layout::SPEED_FONT_PX));
            let total: f32 = entries.iter().map(|entry| entry.width).sum();
            let plan = plan_overflow(&entries, 0.0, 28.0, 180.0, 120.0);
            if let Some((reference_total, reference_entries, reference_plan)) = &reference {
                assert!((total - *reference_total).abs() < EPS);
                assert_eq!(&entries, reference_entries);
                assert_eq!(&plan, reference_plan);
            } else {
                reference = Some((total, entries, plan));
            }
        }
    }

    #[test]
    fn overflow_panel_preserves_actions_for_collapsed_modules() {
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.items.insert(
            "sound".into(),
            vec![Item {
                id: "sound".into(),
                text: "50".into(),
                tooltip: "Volume".into(),
                left: Action::Panel("audio".into()),
                right: Action::Send(Command::new(Service::Audio, "mute", "sink")),
                ..Default::default()
            }],
        );
        view.items.insert(
            "tray".into(),
            vec![Item {
                id: "tray-1".into(),
                text: String::new(),
                tooltip: "Applet".into(),
                icon: Some(crate::model::Icon::Name("app".into())),
                left: Action::Open(
                    "tray-1".into(),
                    Command::new(Service::Tray, "menu-open", "tray-1"),
                ),
                ..Default::default()
            }],
        );
        snapshot.views.insert(Service::Audio, Arc::new(view));
        let screen = Screen::default();
        let panel = overflow_panel(
            &["sound".to_string(), "tray".to_string()],
            &snapshot,
            &screen,
        );
        assert!(panel.title.contains('2'));
        assert_eq!(panel.rows.len(), 2);
        let Row::Buttons(sound_row) = &panel.rows[0] else {
            panic!("sound row");
        };
        assert!(matches!(&sound_row[0].left, Action::Panel(key) if key == "audio"));
        assert!(matches!(sound_row[0].right, Action::Send(_)));
        let Row::Buttons(tray_row) = &panel.rows[1] else {
            panic!("tray row");
        };
        assert_eq!(tray_row[0].text, "Applet");
        assert!(matches!(tray_row[0].left, Action::Open(_, _)));
    }

    #[test]
    fn overflow_button_uses_single_ellipsis_for_render_and_measurement() {
        assert_eq!(OVERFLOW_BUTTON_TEXT, "\u{2026}");
        assert_eq!(OVERFLOW_BUTTON_TEXT.chars().count(), 1);

        let mut measured = Vec::new();
        let mut measure = |text: &str, _font: f32| {
            measured.push(text.to_string());
            if text == OVERFLOW_BUTTON_TEXT {
                11.0
            } else {
                99.0
            }
        };
        let width = overflow_button_width(&mut measure);
        assert_eq!(measured, vec![OVERFLOW_BUTTON_TEXT.to_string()]);
        assert_eq!(width, MODULE_PADDING_X * 2.0 + 11.0);
    }

    #[test]
    fn tray_items_with_icons_measure_icon_only_while_other_modules_keep_text() {
        let tray_text = "ExampleApp_status_icon_1";
        let icon = Some(crate::model::Icon::Name("example-app".into()));
        let tray_with_icon = Item {
            id: "tray-1".into(),
            text: tray_text.into(),
            icon: icon.clone(),
            ..Default::default()
        };
        let tray_without_icon = Item {
            id: "tray-2".into(),
            text: "Notes".into(),
            icon: None,
            ..Default::default()
        };
        let sound_with_icon = Item {
            id: "sound".into(),
            text: "50".into(),
            icon: icon.clone(),
            ..Default::default()
        };

        assert!(!bar_item_shows_text("tray", &tray_with_icon));
        assert!(bar_item_shows_text("tray", &tray_without_icon));
        assert!(bar_item_shows_text("sound", &sound_with_icon));
        assert!(!bar_item_shows_text("tray", &Item::default()));

        let mut measured_icon = Vec::new();
        let mut measure_icon = |text: &str, _font: f32| {
            measured_icon.push(text.to_string());
            text.chars().count() as f32 * 7.0
        };
        let tray_icon_width = item_width("tray", &tray_with_icon, BAR_FONT_PX, &mut measure_icon);
        assert_eq!(
            tray_icon_width,
            crate::shell::layout::ICON_PX + MODULE_PADDING_X * 2.0
        );
        assert!(!measured_icon.iter().any(|text| text == tray_text));

        let mut measured_text = Vec::new();
        let mut measure_text = |text: &str, _font: f32| {
            measured_text.push(text.to_string());
            text.chars().count() as f32 * 7.0
        };
        let tray_text_width =
            item_width("tray", &tray_without_icon, BAR_FONT_PX, &mut measure_text);
        assert_eq!(tray_text_width, 5.0 * 7.0 + MODULE_PADDING_X * 2.0);
        assert!(measured_text.iter().any(|text| text == "Notes"));

        let mut measured_sound = Vec::new();
        let mut measure_sound = |text: &str, _font: f32| {
            measured_sound.push(text.to_string());
            text.chars().count() as f32 * 7.0
        };
        let sound_width = item_width("sound", &sound_with_icon, BAR_FONT_PX, &mut measure_sound);
        assert_eq!(
            sound_width,
            2.0 * 7.0 + INLINE_ICON_GAP_PX + crate::shell::layout::ICON_PX + MODULE_PADDING_X * 2.0
        );
        assert!(measured_sound.iter().any(|text| text == "50"));
        // Tray icon-only items never get the inline text/icon gap.
        assert_eq!(inline_icon_gap("tray", &tray_with_icon), 0.0);
        assert_eq!(inline_icon_gap("tray", &tray_without_icon), 0.0);

        // The right-side plan uses the same icon-only tray width.
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.items
            .insert("tray".into(), vec![tray_with_icon.clone()]);
        view.items
            .insert("sound".into(), vec![sound_with_icon.clone()]);
        snapshot.views.insert(Service::Tray, Arc::new(view));
        let config = Config {
            bar: crate::model::BarConfig {
                right: vec!["tray".into(), "sound".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let entries = right_entries(
            &snapshot,
            &config,
            &Screen::default(),
            &mut |text: &str, _font: f32| text.chars().count() as f32 * 7.0,
        );
        assert_eq!(entries[0].module, "tray");
        assert_eq!(
            entries[0].width,
            crate::shell::layout::ICON_PX + MODULE_PADDING_X * 2.0
        );
        assert_eq!(
            entries[1].width,
            2.0 * 7.0 + INLINE_ICON_GAP_PX + crate::shell::layout::ICON_PX + MODULE_PADDING_X * 2.0
        );
    }

    #[test]
    fn overflow_tray_items_preserve_labels_tooltip_identity_actions_and_menu_keys() {
        let tray = Item {
            id: "tray-7".into(),
            text: "ExampleApp_status_icon_1".into(),
            tooltip: "Example App".into(),
            icon: Some(crate::model::Icon::Name("example-app".into())),
            left: Action::Open(
                "tray-menu-7".into(),
                Command::new(Service::Tray, "menu-open", "tray-7"),
            ),
            right: Action::Open(
                "tray-menu-7".into(),
                Command::new(Service::Tray, "menu-open", "tray-7"),
            ),
            middle: Action::Send(Command::new(Service::Tray, "secondary", "tray-7")),
            up: Action::Send(Command::new(Service::Tray, "scroll", "tray-7").value(1)),
            down: Action::Send(Command::new(Service::Tray, "scroll", "tray-7").value(-1)),
            ..Default::default()
        };
        let unnamed = Item {
            id: "tray-8".into(),
            text: String::new(),
            tooltip: "\n  Mail\nUnread".into(),
            icon: Some(crate::model::Icon::Name("mail".into())),
            left: Action::Send(Command::new(Service::Tray, "activate", "tray-8")),
            ..Default::default()
        };
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.items
            .insert("tray".into(), vec![tray.clone(), unnamed.clone()]);
        snapshot.views.insert(Service::Tray, Arc::new(view.clone()));
        view.panels.insert(
            "tray-menu-7".into(),
            Panel {
                title: "Example App".into(),
                radio: None,
                rows: vec![Row::Buttons(vec![Item {
                    id: "tray-7-m-root".into(),
                    text: "Lock".into(),
                    ..Default::default()
                }])],
            },
        );
        snapshot.views.insert(Service::Tray, Arc::new(view));

        let panel = overflow_panel(&["tray".to_string()], &snapshot, &Screen::default());
        let Row::Buttons(row) = &panel.rows[0] else {
            panic!("tray overflow row");
        };
        assert_eq!(row.len(), 2);
        assert_eq!(row[0].id, tray.id);
        assert_eq!(row[0].text, tray.text);
        assert_eq!(row[0].tooltip, tray.tooltip);
        assert!(row[0].icon.as_ref() == tray.icon.as_ref());
        assert!(row[0].left == tray.left);
        assert!(row[0].right == tray.right);
        assert!(row[0].middle == tray.middle);
        assert!(row[0].up == tray.up);
        assert!(row[0].down == tray.down);
        assert!(matches!(&row[0].left, Action::Open(key, cmd)
            if key == "tray-menu-7" && cmd.verb == "menu-open" && cmd.target == "tray-7"));
        // Root tray menus remain available under their original keys.
        assert!(snapshot.panel("tray-menu-7").is_some());
        // Empty labels fall back to the first non-empty tooltip line.
        assert_eq!(row[1].text, "Mail");
        assert_eq!(row[1].id, "tray-8");
    }

    #[test]
    fn empty_overflow_panel_is_readable() {
        let panel = overflow_panel(&[], &Snapshot::default(), &Screen::default());
        assert!(matches!(&panel.rows[0], Row::Text(text) if text.contains("No hidden")));
    }
}
