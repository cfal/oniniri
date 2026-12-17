//! Pure snapshot-to-bar-view helpers and panel resolution.

use crate::model::{Action, Config, Icon, Indicator, Item, Panel, Row, Screen, Snapshot};
use crate::shell::layout;
use crate::shell::theme;
use std::collections::{BTreeMap, BTreeSet};

/// Panels that the shell renders itself or that Strip owns. The legacy idle
/// module is retired (its toggle lives in Power) and never returns to the bar.
fn is_special_module(name: &str) -> bool {
    matches!(name, "idle" | "workspace")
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
/// Uses `Snapshot::bar_items`, which also hides applets routed elsewhere (for
/// example nm-applet when the network module takes over its menu); workspace
/// and retired idle are handled separately.
pub fn visible_modules(snapshot: &Snapshot, config: &Config) -> BTreeMap<String, Vec<Item>> {
    let mut modules = BTreeMap::new();
    for name in &config.bar.right {
        if is_special_module(name) {
            continue;
        }
        modules.insert(name.clone(), snapshot.bar_items(name));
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
    panel_for_key_with_error_and_rates(snapshot, key, extra_error, None, None)
}

/// The full-width idle-inhibitor toggle for the Power panel, reflecting the
/// confirmed per-surface Wayland state (never the requested toggle).
pub fn power_idle_item(config: &Config, status: &IdleStatus) -> Item {
    let (background, foreground) = theme::idle_colors(config, status.active);
    let (text, tooltip, indicator) = if status.active {
        (
            "Idle inhibitor: On".to_string(),
            "Turn off the idle inhibitor".to_string(),
            Indicator::On,
        )
    } else if let Some(error) = &status.error {
        (
            "Idle inhibitor: Off".to_string(),
            format!("Idle inhibitor off. {error}"),
            Indicator::Off,
        )
    } else {
        (
            "Idle inhibitor: Off".to_string(),
            "Turn on the idle inhibitor".to_string(),
            Indicator::Off,
        )
    };
    Item {
        id: "power-idle".to_string(),
        text,
        tooltip,
        icon: Some(Icon::Name("view-reveal-symbolic".to_string())),
        indicator: Some(indicator),
        background: Some(background),
        foreground: Some(foreground),
        left: Action::Inhibit,
        ..Default::default()
    }
}

fn is_profile_buttons_row(row: &Row) -> bool {
    matches!(
        row,
        Row::Buttons(items)
            if !items.is_empty() && items.iter().all(|item| item.id.starts_with("profile-"))
    )
}

/// Insert the idle toggle (and any confirmed creation error) immediately after
/// the Power profile buttons and before the refresh-rate section.
pub fn insert_power_idle(panel: &mut Panel, config: &Config, status: &IdleStatus) {
    let profile_end = panel
        .rows
        .iter()
        .position(is_profile_buttons_row)
        .map(|index| index + 1);
    let fallback = panel
        .rows
        .iter()
        .position(|row| matches!(row, Row::Separator))
        .unwrap_or(panel.rows.len());
    let insert_at = profile_end.unwrap_or(fallback);
    let mut rows = vec![Row::Buttons(vec![power_idle_item(config, status)])];
    if let Some(error) = &status.error {
        rows.push(Row::Text(error.clone()));
    }
    panel.rows.splice(insert_at..insert_at, rows);
}

/// Insert the matched output's refresh-rate controls into the Power panel
/// immediately before its first separator. Unmatched outputs and empty rate
/// lists leave the snapshot panel unchanged.
pub fn insert_power_rates(panel: &mut Panel, rates: Option<&[Item]>) {
    let Some(rates) = rates.filter(|rates| !rates.is_empty()) else {
        return;
    };
    let insert_at = panel
        .rows
        .iter()
        .position(|row| matches!(row, Row::Separator))
        .unwrap_or(panel.rows.len());
    panel.rows.splice(
        insert_at..insert_at,
        [
            Row::Heading("Refresh rate".to_string()),
            Row::Buttons(rates.to_vec()),
        ],
    );
}

/// Resolve a popup key for one output. Only the Power panel consumes the
/// matched output's rate list; unmatched outputs pass `None`.
pub fn panel_for_key_with_error_and_rates(
    snapshot: &Snapshot,
    key: &str,
    extra_error: Option<&str>,
    power_rates: Option<&[Item]>,
    idle_status: Option<&IdleStatus>,
) -> Option<Panel> {
    let mut panel = if key == "main" {
        if let Some(error) = extra_error.filter(|error| !error.is_empty()) {
            let mut snapshot = snapshot.clone();
            if !snapshot.errors.iter().any(|existing| existing == error) {
                snapshot.errors.push(error.to_string());
            }
            crate::dashboard::build(&snapshot)
        } else {
            crate::dashboard::build(snapshot)
        }
    } else {
        snapshot.panel(key)?.clone()
    };
    if key == "power" {
        let status = idle_status.cloned().unwrap_or_default();
        insert_power_idle(&mut panel, &snapshot.config, &status);
        insert_power_rates(&mut panel, power_rates);
    }
    Some(panel)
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

fn has_power_module(config: &Config) -> bool {
    config.bar.right.iter().any(|module| module == "power")
}

/// Removing Power from the bar configuration must stop any active inhibitor,
/// but unrelated config changes while Power was never listed must not reset a
/// toggle the user explicitly enabled via ctl or Quick Settings. Adding Power
/// later likewise must not revive an old request.
pub fn power_removed(old: &Config, new: &Config) -> bool {
    has_power_module(old) && !has_power_module(new)
}

/// Settle the outstanding idle-enable request after bars attempted it. If
/// every current bar failed to create an inhibitor, clear the request so a
/// later hotplugged bar cannot inherit it and start inhibiting without a new
/// click; the bars keep their error for display, and an explicit retry is a
/// normal off->on toggle.
pub fn settle_idle_request(requested: bool, statuses: &[IdleStatus]) -> bool {
    if requested
        && !statuses.is_empty()
        && statuses
            .iter()
            .all(|status| !status.active && status.error.is_some())
    {
        false
    } else {
        requested
    }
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
            .insert("power".into(), vec![item("power", "85% \u{f0e7}")]);
        view.items
            .insert("battery".into(), vec![item("battery", "old")]);
        snapshot.views.insert(Service::System, Arc::new(view));

        let mut config = Config::default();
        config.bar.right = vec![
            "idle".into(),
            "sound".into(),
            "workspace".into(),
            "tray".into(),
            "power".into(),
            "clock".into(),
            "missing".into(),
        ];
        let modules = visible_modules(&snapshot, &config);
        let keys: Vec<&str> = modules.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["clock", "missing", "power", "sound", "tray"]);
        assert_eq!(modules["tray"].len(), 2);
        assert_eq!(modules["power"].len(), 1);
        assert!(modules["missing"].is_empty());
        assert!(!modules.contains_key("idle"));
        assert!(!modules.contains_key("workspace"));
        assert!(!modules.contains_key("battery"));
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

    fn rates_panel() -> Panel {
        Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![
                Row::Text("Battery 80%".into()),
                Row::Buttons(vec![item("profile-balanced", "Balanced")]),
                Row::Separator,
                Row::Buttons(vec![item("session-lock", "Lock")]),
            ],
        }
    }

    fn rate(id: &str, text: &str) -> Item {
        Item {
            id: id.into(),
            text: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn power_panel_inserts_matched_output_rates_before_first_separator() {
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.panels.insert("power".into(), rates_panel());
        snapshot.views.insert(Service::System, Arc::new(view));
        let rates = vec![
            rate("rate-eDP-1-60000", "60 Hz"),
            rate("rate-eDP-1-120000", "120 Hz"),
        ];

        let panel = panel_for_key_with_error_and_rates(
            &snapshot,
            "power",
            None,
            Some(&rates),
            Some(&IdleStatus::default()),
        )
        .expect("power panel");
        assert_eq!(panel.rows.len(), 7);
        assert!(matches!(&panel.rows[0], Row::Text(text) if text == "Battery 80%"));
        assert!(matches!(&panel.rows[1], Row::Buttons(items) if items[0].id == "profile-balanced"));
        assert!(matches!(&panel.rows[2], Row::Buttons(items)
            if items.len() == 1 && items[0].id == "power-idle" && matches!(items[0].left, Action::Inhibit)));
        assert!(matches!(&panel.rows[3], Row::Heading(text) if text == "Refresh rate"));
        assert!(matches!(&panel.rows[4], Row::Buttons(items)
            if items.len() == 2 && items[0].id == "rate-eDP-1-60000" && items[1].id == "rate-eDP-1-120000"));
        assert!(matches!(&panel.rows[5], Row::Separator));
        assert!(matches!(&panel.rows[6], Row::Buttons(items) if items[0].id == "session-lock"));

        // The snapshot panel itself is never mutated.
        let original = snapshot.panel("power").unwrap();
        assert_eq!(original.rows.len(), 4);
        assert!(!panel_contains_text(original, "Refresh rate"));

        // With multiple separators, insertion happens before the first one.
        let mut two_separators = Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![
                Row::Text("Battery".into()),
                Row::Separator,
                Row::Text("Middle".into()),
                Row::Separator,
            ],
        };
        insert_power_rates(&mut two_separators, Some(&rates));
        assert!(matches!(&two_separators.rows[1], Row::Heading(text) if text == "Refresh rate"));
        assert!(matches!(&two_separators.rows[2], Row::Buttons(items) if items.len() == 2));
        assert!(matches!(&two_separators.rows[3], Row::Separator));
        assert!(matches!(&two_separators.rows[5], Row::Separator));
    }

    #[test]
    fn power_panel_skips_empty_or_unmatched_rates_and_only_affects_power() {
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.panels.insert("power".into(), rates_panel());
        view.panels.insert(
            "audio".into(),
            Panel {
                title: "Sound".into(),
                radio: None,
                rows: vec![Row::Text("Output".into()), Row::Separator],
            },
        );
        snapshot.views.insert(Service::System, Arc::new(view));
        let rates = vec![rate("rate-eDP-1-60000", "60 Hz")];

        let unmatched = panel_for_key_with_error_and_rates(
            &snapshot,
            "power",
            None,
            None,
            Some(&IdleStatus::default()),
        )
        .unwrap();
        assert_eq!(unmatched.rows.len(), 5);
        assert!(matches!(&unmatched.rows[2], Row::Buttons(items) if items[0].id == "power-idle"));
        assert!(!panel_contains_text(&unmatched, "Refresh rate"));

        let empty = panel_for_key_with_error_and_rates(
            &snapshot,
            "power",
            None,
            Some(&[]),
            Some(&IdleStatus::default()),
        )
        .unwrap();
        assert_eq!(empty.rows.len(), 5);
        assert!(!panel_contains_text(&empty, "Refresh rate"));

        let audio = panel_for_key_with_error_and_rates(
            &snapshot,
            "audio",
            None,
            Some(&rates),
            Some(&IdleStatus::default()),
        )
        .unwrap();
        assert_eq!(audio.rows.len(), 2);
        assert!(!panel_contains_text(&audio, "Refresh rate"));
        assert!(matches!(&audio.rows[1], Row::Separator));

        let mut without_separator = Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![Row::Text("Only row".into())],
        };
        insert_power_rates(&mut without_separator, Some(&rates));
        assert_eq!(without_separator.rows.len(), 3);
        assert!(matches!(&without_separator.rows[1], Row::Heading(text) if text == "Refresh rate"));
        assert!(matches!(&without_separator.rows[2], Row::Buttons(items) if items.len() == 1));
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
    fn power_removal_is_detected_without_resetting_unrelated_config_changes() {
        let mut without = Config::default();
        without.bar.right.retain(|module| module != "power");
        let mut with = without.clone();
        with.bar.right.push("power".into());

        assert!(power_removed(&with, &without));
        assert!(!power_removed(&with, &with));
        assert!(!power_removed(&without, &without));
        // Adding Power later is not a removal; it must not revive a request.
        assert!(!power_removed(&without, &with));
    }

    #[test]
    fn failed_idle_request_is_cleared_and_hotplug_does_not_inherit_it() {
        let failed = IdleStatus {
            active: false,
            error: Some("Idle inhibitor unavailable: denied".into()),
        };
        let active = IdleStatus {
            active: true,
            error: None,
        };
        let idle_off = IdleStatus::default();

        // Enable click fails on every current bar: request is cleared while
        // the confirmed error remains on the bar for display.
        let mut requested = true;
        requested = settle_idle_request(requested, std::slice::from_ref(&failed));
        assert!(!requested);
        // A bar surface hotplugged now receives requested=false, so it does
        // not silently start inhibiting.
        let hotplug_inherits = requested;
        assert!(!hotplug_inherits);
        // Explicit retry toggles off->on and attempts again; if it also fails
        // the request is cleared again and a later hotplug still starts off.
        requested = !requested;
        assert!(requested);
        requested = settle_idle_request(requested, &[failed.clone(), failed.clone()]);
        assert!(!requested);
        let hotplug_after_failed_retry = requested;
        assert!(!hotplug_after_failed_retry);
        // Success keeps the request and mixed states are not treated as all failed.
        assert!(settle_idle_request(true, std::slice::from_ref(&active)));
        assert!(settle_idle_request(true, &[failed.clone(), active]));
        assert!(settle_idle_request(true, &[idle_off]));
        assert!(!settle_idle_request(false, std::slice::from_ref(&failed)));
        assert!(settle_idle_request(true, &[]));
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
    fn power_idle_toggle_uses_confirmed_state_error_icon_and_action() {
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
        let off = power_idle_item(&config, &off_status);
        let on = power_idle_item(&config, &on_status);
        let failed = power_idle_item(&config, &failed_status);

        assert!(matches!(off.left, Action::Inhibit));
        assert!(matches!(on.left, Action::Inhibit));
        assert!(matches!(failed.left, Action::Inhibit));
        assert_eq!(off.id, "power-idle");
        assert!(off.text.contains("Off"));
        assert!(on.text.contains("On"));
        assert!(failed.text.contains("Off"));
        assert_eq!(off.indicator, Some(Indicator::Off));
        assert_eq!(on.indicator, Some(Indicator::On));
        assert_eq!(failed.indicator, Some(Indicator::Off));
        assert!(
            matches!(off.icon.as_ref(), Some(Icon::Name(name)) if name == "view-reveal-symbolic")
        );
        assert!(on.tooltip.contains("Turn off"));
        assert!(off.tooltip.contains("Turn on"));
        assert!(
            failed
                .tooltip
                .contains("Idle inhibitor unavailable: denied")
        );
        assert_ne!(off.background, on.background);
        assert_eq!(failed.background, off.background);
        // Default active item uses the dark teal fill with light text so the
        // light symbolic icon and green indicator remain readable.
        assert_eq!(on.background, Some(theme::IDLE_ACTIVE_BG));
        assert_eq!(on.foreground, Some(theme::IDLE_ACTIVE_FG));
        assert_eq!(off.background, Some(0x2d3436));

        let mut custom = Config::default();
        custom.colors.insert("idle_active".into(), 0x203040);
        custom.colors.insert("idle_active_fg".into(), 0xf0f1f2);
        let custom_on = power_idle_item(&custom, &on_status);
        assert_eq!(custom_on.background, Some(0x203040));
        assert_eq!(custom_on.foreground, Some(0xf0f1f2));
        assert_eq!(custom_on.indicator, Some(Indicator::On));
    }

    #[test]
    fn power_panel_inserts_idle_toggle_after_profiles_and_before_refresh_rates() {
        let mut snapshot = Snapshot::default();
        let mut view = View::default();
        view.panels.insert("power".into(), rates_panel());
        snapshot.views.insert(Service::System, Arc::new(view));
        let rates = vec![rate("rate-eDP-1-60000", "60 Hz")];
        let failed = IdleStatus {
            active: false,
            error: Some("Idle inhibitor unavailable: denied".into()),
        };

        let panel = panel_for_key_with_error_and_rates(
            &snapshot,
            "power",
            None,
            Some(&rates),
            Some(&failed),
        )
        .unwrap();
        assert_eq!(panel.rows.len(), 8);
        assert!(matches!(&panel.rows[1], Row::Buttons(items) if items[0].id == "profile-balanced"));
        let Row::Buttons(idle_row) = &panel.rows[2] else {
            panic!("idle row");
        };
        assert_eq!(idle_row.len(), 1, "single-item row renders full width");
        assert_eq!(idle_row[0].id, "power-idle");
        assert!(matches!(idle_row[0].left, Action::Inhibit));
        assert!(matches!(&panel.rows[3], Row::Text(text)
            if text.contains("Idle inhibitor unavailable: denied")));
        assert!(matches!(&panel.rows[4], Row::Heading(text) if text == "Refresh rate"));
        assert!(matches!(&panel.rows[5], Row::Buttons(items) if items[0].id == "rate-eDP-1-60000"));
        assert!(matches!(&panel.rows[6], Row::Separator));
        // Existing power panel rows are not mutated.
        let original = snapshot.panel("power").unwrap();
        assert_eq!(original.rows.len(), 4);
        assert!(!panel_contains_text(original, "power-idle"));
        assert!(!panel_contains_text(original, "Idle inhibitor"));
    }
}
