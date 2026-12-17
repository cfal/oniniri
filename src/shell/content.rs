//! Pure snapshot-to-bar-view helpers and panel resolution.

use crate::model::{Action, Config, Item, Panel, Row, Screen, Snapshot};
use crate::shell::layout;
use crate::shell::overflow;
use crate::shell::theme;
use std::collections::{BTreeMap, BTreeSet};

/// Panels that the shell renders itself or that Strip owns.
fn is_special_module(name: &str) -> bool {
    matches!(name, "idle" | "workspace" | "refresh_rate")
}

/// Collect actionable error text from the snapshot, de-duplicated and non-empty.
pub fn collect_errors(snapshot: &Snapshot) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut errors = Vec::new();
    for error in snapshot.errors.iter().chain(
        snapshot
            .views
            .values()
            .filter_map(|view| view.error.as_ref()),
    ) {
        let text = error.trim();
        if !text.is_empty() && seen.insert(text.to_string()) {
            errors.push(text.to_string());
        }
    }
    errors
}

/// Items for the right-hand modules listed in config.bar.right.
/// Tray keeps all of its items; workspace/idle/refresh_rate are handled separately.
pub fn visible_modules(snapshot: &Snapshot, config: &Config) -> BTreeMap<String, Vec<Item>> {
    let mut modules = BTreeMap::new();
    for name in &config.bar.right {
        if is_special_module(name) {
            continue;
        }
        modules.insert(name.clone(), snapshot.items(name).to_vec());
    }
    modules
}

/// Resolve a popup key to its current panel content. The dashboard is always
/// built fresh from the snapshot.
pub fn panel_for_key_with_error(
    snapshot: &Snapshot,
    key: &str,
    extra_error: Option<&str>,
) -> Option<Panel> {
    if key == "main" {
        if let Some(error) = extra_error.filter(|error| !error.is_empty()) {
            let mut snapshot = snapshot.clone();
            if !snapshot.errors.iter().any(|existing| existing == error) {
                snapshot.errors.push(error.to_string());
            }
            Some(crate::dashboard::build(&snapshot))
        } else {
            Some(crate::dashboard::build(snapshot))
        }
    } else {
        snapshot.panel(key).cloned()
    }
}

pub fn loading_panel() -> Panel {
    Panel {
        title: "Loading...".to_string(),
        radio: None,
        rows: vec![Row::Text("Loading...".to_string())],
    }
}

/// A bar height change invalidates popup vertical geometry; open and pending
/// popups are dismissed rather than clipped or double-offset after the resize.
pub fn bar_height_changed(old: &Config, new: &Config) -> bool {
    old.bar.height != new.bar.height
}

pub fn idle_module_configured(config: &Config) -> bool {
    config.bar.right.iter().any(|module| module == "idle")
}

/// Window menus are snapshots of live windows, not asynchronously loaded panels.
/// A missing `window-*` panel means the window is empty/gone and must not open a
/// permanent Loading placeholder (or leave a vanished menu open).
pub fn missing_window_menu(key: &str, resolved: Option<&Panel>) -> bool {
    layout::is_window_menu(key) && resolved.is_none()
}

/// Snapshot facts captured when a window context menu opens. Focus-dependent
/// entries in the panel are only valid while the same task is focused on the
/// same compositor epoch and both the target and focused tasks still exist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdleStatus {
    pub active: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowMenuGuard {
    pub key: String,
    pub target_task: Option<u64>,
    /// Global focused window as reported by desktop (including hidden focused
    /// windows and the active-window fallback while an on-demand popup has
    /// temporarily taken compositor focus).
    pub global_focus: Option<u64>,
    pub epoch: u64,
}

impl WindowMenuGuard {
    pub fn capture(key: &str, screen: &Screen) -> Self {
        Self {
            key: key.to_string(),
            target_task: layout::window_menu_key_target(key),
            global_focus: screen.global_focus,
            epoch: screen.epoch,
        }
    }

    pub fn still_valid(&self, screen: &Screen) -> bool {
        if screen.epoch != self.epoch {
            return false;
        }
        // While the popup has on-demand keyboard focus, Niri briefly reports
        // a null window focus. Desktop keeps global_focus stable in that case,
        // so only an actual global focus change invalidates this menu.
        if screen.global_focus != self.global_focus {
            return false;
        }
        if let Some(target) = self.target_task
            && !screen.tasks.iter().any(|task| task.id == target)
        {
            return false;
        }
        true
    }
}

/// Pick the focused output, or the lowest display id when none is marked focused.
pub fn preferred_output(screens: &[(u64, Screen)]) -> Option<u64> {
    screens
        .iter()
        .filter(|(_, screen)| screen.focused)
        .map(|(output, _)| *output)
        .min()
        .or_else(|| screens.iter().map(|(output, _)| *output).min())
}

/// Bar item for the eye module, rendered from the confirmed inhibitor state.
pub fn idle_bar_item(config: &Config, active: bool, error: Option<&str>) -> Item {
    let (background, foreground) = theme::idle_colors(config, active);
    let tooltip = if let Some(error) = error {
        error.to_string()
    } else if active {
        "Idle inhibitor on".to_string()
    } else {
        "Idle inhibitor off".to_string()
    };
    Item {
        id: "idle".to_string(),
        text: if active {
            "\u{f06e}".to_string()
        } else {
            "\u{f070}".to_string()
        },
        tooltip,
        background: Some(background),
        foreground: Some(foreground),
        left: Action::Inhibit,
        ..Default::default()
    }
}

/// Readable item used when the idle module is collapsed into the overflow menu.
pub fn idle_panel_item(config: &Config, status: &IdleStatus) -> Item {
    let (background, foreground) = theme::idle_colors(config, status.active);
    let (text, tooltip) = if let Some(error) = &status.error {
        (
            "Idle inhibitor off (unavailable)".to_string(),
            error.clone(),
        )
    } else if status.active {
        (
            "Idle inhibitor on".to_string(),
            "Turn off the idle inhibitor".to_string(),
        )
    } else {
        (
            "Idle inhibitor off".to_string(),
            "Turn on the idle inhibitor".to_string(),
        )
    };
    Item {
        id: "idle".to_string(),
        text,
        tooltip,
        background: Some(background),
        foreground: Some(foreground),
        left: Action::Inhibit,
        ..Default::default()
    }
}

pub fn overflow_panel(
    collapsed: &[String],
    snapshot: &Snapshot,
    screen: &Screen,
    config: &Config,
    idle_status: &IdleStatus,
) -> Panel {
    let idle_item = collapsed
        .iter()
        .any(|module| module == "idle")
        .then(|| idle_panel_item(config, idle_status));
    let mut panel = overflow::overflow_panel(collapsed, snapshot, screen, idle_item);
    if collapsed.iter().any(|module| module == "idle")
        && let Some(error) = &idle_status.error
    {
        panel.rows.push(Row::Text(error.clone()));
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Row, Service, View};
    use std::sync::Arc;

    fn item(id: &str, text: &str) -> Item {
        Item {
            id: id.to_string(),
            text: text.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn errors_are_trimmed_and_deduplicated() {
        let snapshot = Snapshot {
            errors: vec![" bad config ".into(), String::new(), "other".into()],
            ..Default::default()
        };
        let view = View {
            error: Some("bad config".into()),
            ..Default::default()
        };
        let mut snapshot = snapshot;
        snapshot.views.insert(Service::Desktop, Arc::new(view));
        assert_eq!(collect_errors(&snapshot), vec!["bad config", "other"]);
    }

    #[test]
    fn modules_follow_config_order_and_keep_tray_list() {
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.items.insert("sound".into(), vec![item("sound", "50")]);
        view.items
            .insert("tray".into(), vec![item("tray-a", ""), item("tray-b", "")]);
        view.items
            .insert("clock".into(), vec![item("clock", "12:00")]);
        view.items
            .insert("refresh_rate".into(), vec![item("refresh_rate", "60")]);
        snapshot.views.insert(Service::System, Arc::new(view));

        let mut config = Config::default();
        config.bar.right = vec![
            "idle".into(),
            "sound".into(),
            "workspace".into(),
            "tray".into(),
            "refresh_rate".into(),
            "clock".into(),
            "missing".into(),
        ];
        let modules = visible_modules(&snapshot, &config);
        let keys: Vec<&str> = modules.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["clock", "missing", "sound", "tray"]);
        assert_eq!(modules["tray"].len(), 2);
        assert!(modules["missing"].is_empty());
        assert!(!modules.contains_key("idle"));
        assert!(!modules.contains_key("refresh_rate"));
        assert!(!modules.contains_key("workspace"));
    }

    fn panel_contains_text(panel: &Panel, needle: &str) -> bool {
        panel.rows.iter().any(|row| match row {
            Row::Text(text) | Row::Heading(text) => text.contains(needle),
            _ => false,
        })
    }

    #[test]
    fn panel_resolution_uses_dashboard_for_main_and_snapshot_for_others() {
        let mut snapshot = Snapshot {
            errors: vec!["config problem".into()],
            ..Default::default()
        };
        let main = panel_for_key_with_error(&snapshot, "main", None).unwrap();
        assert_eq!(main.title, "Quick Settings");
        assert!(panel_contains_text(&main, "config problem"));

        let mut view = View::default();
        view.panels.insert(
            "audio".into(),
            Panel {
                title: "Sound".into(),
                radio: None,
                rows: vec![Row::Text("Output".into())],
            },
        );
        snapshot.views.insert(Service::Audio, Arc::new(view));
        assert_eq!(
            panel_for_key_with_error(&snapshot, "audio", None)
                .unwrap()
                .title,
            "Sound"
        );
        assert!(panel_for_key_with_error(&snapshot, "tray-1", None).is_none());
    }

    #[test]
    fn loading_panel_is_visible_text() {
        let panel = loading_panel();
        assert_eq!(panel.title, "Loading...");
        assert_eq!(panel.rows.len(), 1);
        assert!(matches!(&panel.rows[0], Row::Text(text) if text == "Loading..."));
    }

    #[test]
    fn transient_error_is_included_in_dashboard() {
        let snapshot = Snapshot::default();
        let panel = panel_for_key_with_error(&snapshot, "main", Some("busy")).unwrap();
        assert!(panel_contains_text(&panel, "busy"));
        assert!(panel_for_key_with_error(&snapshot, "audio", Some("busy")).is_none());
    }

    #[test]
    fn idle_module_configuration_is_detected() {
        let mut config = Config::default();
        assert!(idle_module_configured(&config));
        config.bar.right.retain(|module| module != "idle");
        assert!(!idle_module_configured(&config));
    }

    #[test]
    fn config_height_change_is_detected() {
        let old = Config::default();
        let mut new = old.clone();
        assert!(!bar_height_changed(&old, &new));
        new.bar.height = 40;
        assert!(bar_height_changed(&old, &new));
        new.bar.height = old.bar.height;
        new.bar.right.clear();
        assert!(!bar_height_changed(&old, &new));
    }

    #[test]
    fn missing_window_menus_are_distinct_from_empty_panels_and_async_panels() {
        let empty = Panel::default();
        let vanished_key = layout::window_menu_key(42);
        assert!(missing_window_menu(&vanished_key, None));
        assert!(!missing_window_menu(&vanished_key, Some(&empty)));
        assert!(!missing_window_menu("tray-1", None));
        assert!(!missing_window_menu("audio", None));
    }

    fn screen_with(epoch: u64, tasks: &[(u64, bool)]) -> Screen {
        let focused = tasks
            .iter()
            .find(|(_, focused)| *focused)
            .map(|(id, _)| *id);
        Screen {
            epoch,
            global_focus: focused,
            tasks: tasks
                .iter()
                .map(|(id, focused)| crate::model::Task {
                    id: *id,
                    focused: *focused,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn window_menu_guard_closes_on_actual_focus_change_task_loss_and_epoch_change() {
        let key = layout::window_menu_key(2);
        let original = screen_with(7, &[(1, true), (2, false), (3, false)]);
        let guard = WindowMenuGuard::capture(&key, &original);
        assert_eq!(guard.target_task, Some(2));
        assert_eq!(guard.global_focus, Some(1));
        assert!(guard.still_valid(&original));

        // Focus moved from A=1 to C=3 while menu on B=2 stays open.
        let refocused = screen_with(7, &[(1, false), (2, false), (3, true)]);
        assert!(!guard.still_valid(&refocused));

        // Global focus changes even while local tasks still show A focused.
        let mut global_changed_only = original.clone();
        global_changed_only.global_focus = Some(3);
        assert!(!guard.still_valid(&global_changed_only));

        // On-demand popup takes keyboard focus: Niri reports WindowFocusChanged
        // null, local focused flags clear, but desktop's global_focus fallback
        // stays at the focused workspace's active window.
        let popup_took_focus = screen_with(7, &[(1, false), (2, false), (3, false)]);
        let mut popup_took_focus = popup_took_focus;
        popup_took_focus.global_focus = Some(1);
        assert!(guard.still_valid(&popup_took_focus));
        // Restoring local focus keeps it valid too.
        assert!(guard.still_valid(&original));

        // Focused global window disappears (no fallback) -> actual change.
        let lost_focus = screen_with(7, &[(2, false), (3, false)]);
        assert!(!guard.still_valid(&lost_focus));

        // Target window disappears.
        let target_gone = screen_with(7, &[(1, true), (3, false)]);
        assert!(!guard.still_valid(&target_gone));

        // Reconnected compositor epoch reuses IDs; menu must close.
        let new_epoch = screen_with(8, &[(1, true), (2, false), (3, false)]);
        assert!(!guard.still_valid(&new_epoch));

        // A menu on an unfocused screen still closes when the global focus
        // (possibly a hidden window on another output) changes.
        let mut unfocused = screen_with(9, &[(2, false)]);
        unfocused.focused = false;
        unfocused.global_focus = Some(77);
        let guard = WindowMenuGuard::capture(&layout::window_menu_key(2), &unfocused);
        assert!(guard.still_valid(&unfocused));
        let mut global_changed = unfocused.clone();
        global_changed.global_focus = Some(88);
        assert!(!guard.still_valid(&global_changed));
        let mut hidden_cleared = unfocused.clone();
        hidden_cleared.global_focus = None;
        assert!(!guard.still_valid(&hidden_cleared));
    }

    #[test]
    fn preferred_output_uses_screen_focus_even_with_no_tasks_or_hidden_terminal() {
        let focused_empty = Screen {
            epoch: 3,
            focused: true,
            name: "HDMI-A-1".into(),
            tasks: Vec::new(),
            ..Default::default()
        };
        let unfocused_busy = Screen {
            epoch: 3,
            focused: false,
            name: "eDP-1".into(),
            tasks: vec![crate::model::Task {
                id: 9,
                focused: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let screens = vec![(1, unfocused_busy.clone()), (2, focused_empty.clone())];
        assert_eq!(preferred_output(&screens), Some(2));

        let screens = vec![(5, unfocused_busy), (3, Screen::default())];
        assert_eq!(preferred_output(&screens), Some(3));
        assert_eq!(preferred_output(&[]), None);
    }

    #[test]
    fn idle_bar_item_reflects_confirmed_state_and_error() {
        let config = Config::default();
        let off = idle_bar_item(&config, false, None);
        let on = idle_bar_item(&config, true, None);
        let failed = idle_bar_item(&config, false, Some("Idle inhibitor unavailable: denied"));
        assert_eq!(off.text, "\u{f070}");
        assert_eq!(on.text, "\u{f06e}");
        assert_eq!(off.tooltip, "Idle inhibitor off");
        assert_eq!(on.tooltip, "Idle inhibitor on");
        assert_eq!(failed.text, "\u{f070}");
        assert_eq!(failed.tooltip, "Idle inhibitor unavailable: denied");
        assert_ne!(off.background, on.background);
        assert_eq!(failed.background, off.background);
        assert!(matches!(off.left, Action::Inhibit));
    }

    #[test]
    fn idle_overflow_item_uses_confirmed_state_and_shows_failure() {
        let config = Config::default();
        let off_status = IdleStatus::default();
        let on_status = IdleStatus {
            active: true,
            error: None,
        };
        let failed_status = IdleStatus {
            active: false,
            error: Some("Idle inhibitor unavailable: denied".into()),
        };
        let off = idle_panel_item(&config, &off_status);
        let on = idle_panel_item(&config, &on_status);
        let failed = idle_panel_item(&config, &failed_status);
        assert!(matches!(off.left, Action::Inhibit));
        assert!(matches!(on.left, Action::Inhibit));
        assert!(off.text.contains("off"));
        assert!(on.text.contains("on"));
        assert_ne!(off.background, on.background);
        assert_eq!(failed.background, off.background);
        assert!(failed.text.contains("off"));
        assert!(failed.text.contains("unavailable"));
        assert_eq!(failed.tooltip, "Idle inhibitor unavailable: denied");

        let panel = overflow_panel(
            &["idle".to_string()],
            &Snapshot::default(),
            &Screen::default(),
            &config,
            &failed_status,
        );
        let text_rows: Vec<&str> = panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            text_rows
                .iter()
                .any(|text| text.contains("Idle inhibitor unavailable: denied"))
        );
        assert!(
            matches!(&panel.rows[0], Row::Buttons(items) if matches!(items[0].left, Action::Inhibit))
        );
    }
}
