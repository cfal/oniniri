//! A single navigation surface for the same controls used by the bar.
use chrono::Local;

use crate::model::{Action, Icon, Indicator, Item, Panel, Row, Snapshot};

/// Destinations shown from Quick Settings, in display order.
pub const PAGES: [(&str, &str); 7] = [
    ("wifi", "Wi-Fi"),
    ("bluetooth", "Bluetooth"),
    ("mobile", "Mobile data"),
    ("audio", "Sound"),
    ("power", "Power"),
    ("calendar", "Calendar"),
    ("brightness", "Brightness"),
];

const GRID_ROWS: [[(&str, &str); 2]; 3] = [
    [("wifi", "Wi-Fi"), ("bluetooth", "Bluetooth")],
    [("mobile", "Mobile data"), ("audio", "Sound")],
    [("power", "Power"), ("calendar", "Calendar")],
];

fn page_icon(key: &str) -> Icon {
    let name = match key {
        "wifi" => "network-wireless-symbolic",
        "bluetooth" => "bluetooth-active-symbolic",
        "mobile" => "network-cellular-signal-excellent-symbolic",
        "audio" => "audio-volume-high-symbolic",
        "brightness" => "display-brightness-symbolic",
        "power" => "battery-symbolic",
        "calendar" => "x-office-calendar-symbolic",
        _ => "application-x-executable-symbolic",
    };
    Icon::Name(name.to_string())
}

fn indicator_label(indicator: Indicator) -> &'static str {
    match indicator {
        Indicator::On => "On",
        Indicator::Off => "Off",
        Indicator::Unknown => "Unknown",
    }
}

/// Sound is published under the `sound` module id; every other dashboard item
/// uses the same key as its panel.
fn module_item<'a>(snapshot: &'a Snapshot, key: &str) -> Option<&'a Item> {
    let item_key = if key == "audio" { "sound" } else { key };
    snapshot.items(item_key).first()
}

fn item_detail(snapshot: &Snapshot, key: &str) -> Option<String> {
    module_item(snapshot, key)
        .map(|item| item.detail.trim())
        .filter(|detail| !detail.is_empty())
        .map(str::to_string)
}

fn radio_indicator(snapshot: &Snapshot, key: &str) -> Indicator {
    match snapshot.panel(key).and_then(|panel| panel.radio) {
        Some(true) => Indicator::On,
        Some(false) => Indicator::Off,
        None => Indicator::Unknown,
    }
}

/// Radio panels carry their sanitized dashboard detail on the first button of
/// their first button row (the radio toggle control).
fn radio_control_detail(snapshot: &Snapshot, key: &str) -> Option<String> {
    let panel = snapshot.panel(key)?;
    let items = panel.rows.iter().find_map(|row| match row {
        Row::Buttons(items) => Some(items),
        _ => None,
    })?;
    let detail = items.first()?.detail.trim();
    (!detail.is_empty()).then(|| detail.to_string())
}

fn radio_detail(snapshot: &Snapshot, key: &str) -> String {
    if let Some(detail) = radio_control_detail(snapshot, key) {
        return detail;
    }
    match snapshot.panel(key).and_then(|panel| panel.radio) {
        Some(false) => "Off".to_string(),
        Some(true) => "Not connected".to_string(),
        None => "Unavailable".to_string(),
    }
}

fn brightness_level(snapshot: &Snapshot) -> String {
    item_detail(snapshot, "brightness").unwrap_or_else(|| "Unavailable".to_string())
}

fn calendar_detail() -> String {
    Local::now().format("%a, %-d %b").to_string()
}

fn non_radio_detail(snapshot: &Snapshot, key: &str) -> String {
    match key {
        "audio" => item_detail(snapshot, key).unwrap_or_else(|| "Output and mic".to_string()),
        "power" => item_detail(snapshot, key).unwrap_or_else(|| "Battery and profile".to_string()),
        "brightness" => brightness_level(snapshot),
        "calendar" => calendar_detail(),
        _ => item_detail(snapshot, key).unwrap_or_default(),
    }
}

fn radio_link(snapshot: &Snapshot, key: &str, name: &str) -> Item {
    let indicator = radio_indicator(snapshot, key);
    let detail = radio_detail(snapshot, key);
    let state = indicator_label(indicator);
    let tooltip = if detail.is_empty() || detail == state {
        format!("{name} \u{b7} {state}")
    } else {
        format!("{name} \u{b7} {detail} \u{b7} {state}")
    };
    Item {
        id: format!("link-{key}"),
        text: name.to_owned(),
        detail,
        indicator: Some(indicator),
        icon: Some(page_icon(key)),
        tooltip,
        left: Action::Panel(key.to_owned()),
        ..Item::default()
    }
}

fn link(snapshot: &Snapshot, key: &str, name: &str) -> Item {
    if matches!(key, "wifi" | "bluetooth" | "mobile") {
        return radio_link(snapshot, key, name);
    }
    let detail = non_radio_detail(snapshot, key);
    let indicator = if matches!(key, "brightness" | "calendar") {
        None
    } else {
        module_item(snapshot, key).and_then(|item| item.indicator)
    };
    let tooltip = if detail.is_empty() {
        name.to_owned()
    } else {
        format!("{name} \u{b7} {detail}")
    };
    Item {
        id: format!("link-{key}"),
        text: name.to_owned(),
        detail,
        indicator,
        icon: Some(page_icon(key)),
        tooltip,
        left: Action::Panel(key.to_owned()),
        ..Item::default()
    }
}

fn brightness_button(
    snapshot: &Snapshot,
    id: &str,
    fallback_text: &str,
    fallback_tooltip: &str,
) -> Item {
    let mut item = Item {
        id: id.to_owned(),
        text: fallback_text.to_owned(),
        tooltip: fallback_tooltip.to_owned(),
        left: Action::None,
        ..Item::default()
    };
    let source = snapshot.panel("brightness").and_then(|panel| {
        panel.rows.iter().find_map(|row| match row {
            Row::Buttons(items) => items.iter().find(|item| item.id == id),
            _ => None,
        })
    });
    if let Some(source) = source {
        item.left = source.left.clone();
        if !source.text.is_empty() {
            item.text = source.text.clone();
        }
        if !source.tooltip.is_empty() {
            item.tooltip = source.tooltip.clone();
        }
        item.icon = source.icon.clone();
    }
    item
}

fn brightness_row(snapshot: &Snapshot) -> Vec<Item> {
    let down = brightness_button(
        snapshot,
        "brightness-down",
        "\u{2212}",
        "Brightness unavailable",
    );
    let up = brightness_button(snapshot, "brightness-up", "+", "Brightness unavailable");
    let link = Item {
        id: "link-brightness".to_owned(),
        text: "Brightness".to_owned(),
        detail: brightness_level(snapshot),
        indicator: None,
        tooltip: "Open brightness controls".to_owned(),
        icon: Some(page_icon("brightness")),
        left: Action::Panel("brightness".to_owned()),
        ..Item::default()
    };
    vec![down, link, up]
}

/// The brightness panel places action notices as `Row::Text` entries after
/// its brightness button row. Surface those post-control notices on main
/// without copying status text that precedes the controls.
fn brightness_notices(snapshot: &Snapshot) -> Vec<String> {
    let Some(panel) = snapshot.panel("brightness") else {
        return Vec::new();
    };
    let controls_index = panel.rows.iter().position(|row| match row {
        Row::Buttons(items) => items
            .iter()
            .any(|item| item.id == "brightness-down" || item.id == "brightness-up"),
        _ => false,
    });
    let Some(controls_index) = controls_index else {
        return Vec::new();
    };
    panel
        .rows
        .iter()
        .skip(controls_index + 1)
        .filter_map(|row| match row {
            Row::Text(text) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .collect()
}

pub fn build(snapshot: &Snapshot) -> Panel {
    let mut rows: Vec<Row> = GRID_ROWS
        .iter()
        .map(|pair| {
            Row::Buttons(
                pair.iter()
                    .map(|(key, name)| link(snapshot, key, name))
                    .collect(),
            )
        })
        .collect();
    rows.push(Row::Buttons(brightness_row(snapshot)));
    rows.extend(brightness_notices(snapshot).into_iter().map(Row::Text));
    if !snapshot.errors.is_empty() {
        rows.push(Row::Separator);
        rows.extend(snapshot.errors.iter().cloned().map(Row::Text));
    }
    Panel {
        title: "Quick Settings".into(),
        rows,
        radio: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Command, Service, View};

    fn message_item(id: &str, text: &str, detail: &str) -> Item {
        Item {
            id: id.to_string(),
            text: text.to_string(),
            detail: detail.to_string(),
            left: Action::Send(Command::new(Service::System, "test", id)),
            ..Default::default()
        }
    }

    fn radio_control(id: &str, text: &str, detail: &str) -> Item {
        Item {
            id: id.to_string(),
            text: text.to_string(),
            detail: detail.to_string(),
            left: Action::Close,
            ..Default::default()
        }
    }

    fn link_items(panel: &Panel) -> Vec<&Item> {
        panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.iter()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn buttons_rows(panel: &Panel) -> Vec<&[Item]> {
        panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) => Some(items.as_slice()),
                _ => None,
            })
            .collect()
    }

    fn columns_have_cpu(panel: &Panel) -> bool {
        link_items(panel).iter().any(|item| {
            item.left == Action::Panel("cpu".to_string())
                || item.icon.as_ref().is_some_and(
                    |icon| matches!(icon, Icon::Name(name) if name.contains("system-monitor")),
                )
        })
    }

    #[test]
    fn dashboard_has_balanced_grid_brightness_row_and_no_cpu_link() {
        let state = Snapshot::default();
        let panel = build(&state);
        let rows = buttons_rows(&panel);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[1].len(), 2);
        assert_eq!(rows[2].len(), 2);
        assert_eq!(rows[3].len(), 3);
        assert_eq!(
            rows[0]
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["link-wifi", "link-bluetooth"]
        );
        assert_eq!(
            rows[1]
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["link-mobile", "link-audio"]
        );
        assert_eq!(
            rows[2]
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["link-power", "link-calendar"]
        );
        assert_eq!(
            rows[3]
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["brightness-down", "link-brightness", "brightness-up"]
        );
        for (key, name) in PAGES {
            let item = link_items(&panel)
                .into_iter()
                .find(|item| item.id == format!("link-{key}"))
                .unwrap();
            assert_eq!(item.text, name);
            assert_eq!(item.foreground, None);
            assert!(item.left == Action::Panel(key.to_string()));
            assert!(!item.detail.is_empty(), "detail missing for {key}");
            assert!(matches!(
                &item.icon,
                Some(Icon::Name(icon)) if icon.ends_with("-symbolic")
            ));
        }
        assert!(!columns_have_cpu(&panel));
    }

    #[test]
    fn radio_indicators_and_panel_details_drive_dashboard() {
        let mut state = Snapshot::default();
        let mut net = View::default();
        net.panels.insert(
            "wifi".into(),
            Panel {
                title: "Wi-Fi".into(),
                radio: Some(true),
                rows: vec![Row::Buttons(vec![
                    radio_control("wifi-radio", "Turn Wi-Fi Off", "Home \u{b7} 80%"),
                    radio_control("wifi-settings", "Wi-Fi Settings", "ignored"),
                ])],
            },
        );
        net.panels.insert(
            "bluetooth".into(),
            Panel {
                title: "Bluetooth".into(),
                radio: Some(false),
                rows: vec![Row::Buttons(vec![radio_control(
                    "bt-radio",
                    "Turn Bluetooth On",
                    "Off",
                )])],
            },
        );
        net.panels.insert(
            "mobile".into(),
            Panel {
                title: "Mobile broadband".into(),
                radio: None,
                rows: vec![],
            },
        );
        net.items.insert(
            "network".into(),
            vec![message_item("network", "80", "LTE \u{b7} 90%")],
        );
        state.views.insert(Service::Network, net.into());

        let panel = build(&state);
        let items = link_items(&panel);
        let find = |id: &str| items.iter().copied().find(|item| item.id == id).unwrap();
        let wifi = find("link-wifi");
        assert_eq!(wifi.indicator, Some(Indicator::On));
        assert_eq!(wifi.detail, "Home \u{b7} 80%");
        assert!(wifi.tooltip.contains("On"));

        let bluetooth = find("link-bluetooth");
        assert_eq!(bluetooth.indicator, Some(Indicator::Off));
        assert_eq!(bluetooth.detail, "Off");
        assert!(bluetooth.tooltip.contains("Off"));

        let mobile = find("link-mobile");
        assert_eq!(mobile.indicator, Some(Indicator::Unknown));
        assert_eq!(mobile.detail, "Unavailable");
        assert!(mobile.tooltip.contains("Unknown"));
    }

    #[test]
    fn radio_fallback_uses_radio_only_and_ignores_raw_text() {
        let mut state = Snapshot::default();
        let mut net = View::default();
        net.panels.insert(
            "wifi".into(),
            Panel {
                title: "Wi-Fi".into(),
                radio: Some(true),
                rows: vec![
                    Row::Buttons(vec![radio_control("wifi-radio", "Turn Wi-Fi Off", "")]),
                    Row::Buttons(vec![Item {
                        id: "wifi-network-0".into(),
                        text: "\u{2713} SecretSSID  90%".into(),
                        detail: "SecretSSID".into(),
                        tooltip: "Network: SecretSSID\nSignal: 90%".into(),
                        ..Item::default()
                    }]),
                ],
            },
        );
        net.panels.insert(
            "bluetooth".into(),
            Panel {
                title: "Bluetooth".into(),
                radio: Some(false),
                rows: vec![Row::Buttons(vec![radio_control(
                    "bt-radio",
                    "Turn Bluetooth On",
                    "",
                )])],
            },
        );
        net.panels.insert(
            "mobile".into(),
            Panel {
                title: "Mobile broadband".into(),
                radio: None,
                rows: vec![],
            },
        );
        state.views.insert(Service::Network, net.into());

        let panel = build(&state);
        let items = link_items(&panel);
        let detail = |id: &str| {
            items
                .iter()
                .find(|item| item.id == id)
                .unwrap()
                .detail
                .clone()
        };
        assert_eq!(detail("link-wifi"), "Not connected");
        assert_eq!(detail("link-bluetooth"), "Off");
        assert_eq!(detail("link-mobile"), "Unavailable");
        assert!(!detail("link-wifi").contains("SecretSSID"));
    }

    #[test]
    fn device_item_details_and_unicode_are_used_for_sound_and_power() {
        let mut state = Snapshot::default();
        let mut audio = View::default();
        audio.items.insert(
            "sound".into(),
            vec![message_item(
                "sound",
                "50",
                "50% \u{b7} Caf\u{e9} \u{1f50a}",
            )],
        );
        state.views.insert(Service::Audio, audio.into());
        let mut system = View::default();
        system.items.insert(
            "power".into(),
            vec![Item {
                id: "power".into(),
                text: "85%".into(),
                detail: "85% Charging \u{b7} Balanced".into(),
                indicator: Some(Indicator::On),
                tooltip: "Battery 85% \u{b7} Charging".into(),
                left: Action::Panel("power".into()),
                ..Item::default()
            }],
        );
        system.items.insert(
            "brightness".into(),
            vec![message_item("brightness", "40", "40%")],
        );
        state.views.insert(Service::System, system.into());

        let panel = build(&state);
        let items = link_items(&panel);
        let find = |id: &str| items.iter().copied().find(|item| item.id == id).unwrap();
        assert_eq!(find("link-audio").detail, "50% \u{b7} Caf\u{e9} \u{1f50a}");
        let power = find("link-power");
        assert_eq!(power.detail, "85% Charging \u{b7} Balanced");
        assert_eq!(power.indicator, Some(Indicator::On));
        let calendar = find("link-calendar");
        assert_eq!(
            calendar.detail,
            Local::now().format("%a, %-d %b").to_string()
        );
        let brightness = find("link-brightness");
        assert_eq!(brightness.text, "Brightness");
        assert_eq!(brightness.detail, "40%");
        assert!(brightness.left == Action::Panel("brightness".into()));
        assert!(matches!(
            &brightness.icon,
            Some(Icon::Name(name)) if name.contains("brightness") && name.ends_with("-symbolic")
        ));

        // Missing detail falls back to fixed labels rather than parsing tooltips.
        let empty = build(&Snapshot::default());
        let empty_items = link_items(&empty);
        let empty_find = |id: &str| {
            empty_items
                .iter()
                .copied()
                .find(|item| item.id == id)
                .unwrap()
        };
        assert_eq!(empty_find("link-audio").detail, "Output and mic");
        assert_eq!(empty_find("link-power").detail, "Battery and profile");
        assert_eq!(empty_find("link-brightness").detail, "Unavailable");
    }

    #[test]
    fn brightness_row_reuses_panel_actions_and_stays_disabled_when_absent() {
        let mut state = Snapshot::default();
        let down_action =
            Action::Send(Command::new(Service::System, "brightness", "step").value(-20));
        let up_action = Action::Send(Command::new(Service::System, "brightness", "step").value(20));
        let mut system = View::default();
        system.panels.insert(
            "brightness".into(),
            Panel {
                title: "Brightness".into(),
                radio: None,
                rows: vec![Row::Buttons(vec![
                    Item {
                        id: "brightness-down".into(),
                        text: "\u{2212}".into(),
                        tooltip: "Decrease brightness by 20 percentage points".into(),
                        left: down_action.clone(),
                        ..Item::default()
                    },
                    Item {
                        id: "brightness-up".into(),
                        text: "+".into(),
                        tooltip: "Increase brightness by 20 percentage points".into(),
                        left: up_action.clone(),
                        ..Item::default()
                    },
                ])],
            },
        );
        system.items.insert(
            "brightness".into(),
            vec![message_item("brightness", "50", "50%")],
        );
        state.views.insert(Service::System, system.into());

        let panel = build(&state);
        let rows = buttons_rows(&panel);
        let brightness = rows.last().unwrap();
        assert_eq!(brightness[0].id, "brightness-down");
        assert_eq!(brightness[1].id, "link-brightness");
        assert_eq!(brightness[2].id, "brightness-up");
        assert!(brightness[0].left == down_action);
        assert!(brightness[2].left == up_action);
        assert!(brightness[1].left == Action::Panel("brightness".into()));
        assert_eq!(brightness[1].detail, "50%");

        // No brightness panel: controls stay disabled and no command is invented.
        let empty = build(&Snapshot::default());
        let rows = buttons_rows(&empty);
        let brightness = rows.last().unwrap();
        assert!(brightness[0].left == Action::None);
        assert!(brightness[2].left == Action::None);
        assert!(brightness[1].left == Action::Panel("brightness".into()));
    }

    #[test]
    fn radio_control_details_are_used_without_network_item_alias() {
        let mut state = Snapshot::default();
        let mut network = View::default();
        network.items.insert(
            "network".into(),
            vec![message_item("network", "90", "LTE \u{b7} 90%")],
        );
        network.panels.insert(
            "wifi".into(),
            Panel {
                title: "Wi-Fi".into(),
                radio: Some(true),
                rows: vec![Row::Buttons(vec![radio_control(
                    "wifi-radio",
                    "Turn Wi-Fi Off",
                    "Studio \u{b7} 60%",
                )])],
            },
        );
        network.panels.insert(
            "mobile".into(),
            Panel {
                title: "Mobile broadband".into(),
                radio: Some(true),
                rows: vec![Row::Buttons(vec![radio_control(
                    "mobile-radio",
                    "Turn Mobile Data Off",
                    "Carrier \u{b7} 5G \u{b7} 70%",
                )])],
            },
        );
        state.views.insert(Service::Network, network.into());

        let panel = build(&state);
        let items = link_items(&panel);
        let wifi = items.iter().find(|item| item.id == "link-wifi").unwrap();
        let mobile = items.iter().find(|item| item.id == "link-mobile").unwrap();
        assert_eq!(wifi.detail, "Studio \u{b7} 60%");
        assert_eq!(mobile.detail, "Carrier \u{b7} 5G \u{b7} 70%");
        assert_eq!(wifi.indicator, Some(Indicator::On));
        assert_eq!(mobile.indicator, Some(Indicator::On));
    }

    #[test]
    fn brightness_post_control_notices_propagate_and_clear() {
        fn brightness_snapshot(notice: Option<&str>) -> Snapshot {
            let mut rows = vec![
                Row::Text("No backlight device".into()),
                Row::Buttons(vec![
                    Item {
                        id: "brightness-down".into(),
                        text: "\u{2212}".into(),
                        tooltip: "No backlight device".into(),
                        left: Action::None,
                        ..Item::default()
                    },
                    Item {
                        id: "brightness-up".into(),
                        text: "+".into(),
                        tooltip: "No backlight device".into(),
                        left: Action::None,
                        ..Item::default()
                    },
                ]),
            ];
            if let Some(notice) = notice {
                rows.push(Row::Text(notice.to_string()));
            }
            let mut system = View::default();
            system.panels.insert(
                "brightness".into(),
                Panel {
                    title: "Brightness".into(),
                    radio: None,
                    rows,
                },
            );
            system.items.insert(
                "brightness".into(),
                vec![message_item("brightness", "\u{2014}", "Unavailable")],
            );
            let mut snapshot = Snapshot::default();
            snapshot.views.insert(Service::System, system.into());
            snapshot
        }

        let panel = build(&brightness_snapshot(Some("Could not set brightness")));
        let texts: Vec<&str> = panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&"Could not set brightness"));
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("No backlight device")),
            "pre-control status text must not be copied"
        );
        let brightness_index = panel
            .rows
            .iter()
            .position(|row| {
                matches!(
                    row,
                    Row::Buttons(items)
                        if items.len() == 3 && items[1].id == "link-brightness"
                )
            })
            .unwrap();
        let notice_index = panel
            .rows
            .iter()
            .position(|row| matches!(row, Row::Text(text) if text == "Could not set brightness"))
            .unwrap();
        assert!(notice_index > brightness_index);

        let cleared = build(&brightness_snapshot(None));
        assert!(!cleared.rows.iter().any(|row| matches!(
            row,
            Row::Text(text) if text == "Could not set brightness"
        )));
        assert!(!cleared.rows.iter().any(|row| matches!(
            row,
            Row::Text(text) if text.contains("No backlight device")
        )));
    }
}
