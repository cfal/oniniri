//! A single navigation surface for the same controls used by the bar.
use crate::model::{Action, Item, Panel, Row, Snapshot};
use crate::panels::{StatusMarker, status_marker_icon};

pub const PAGES: [(&str, &str); 8] = [
    ("wifi", "Wi-Fi"),
    ("bluetooth", "Bluetooth"),
    ("mobile", "Mobile data"),
    ("audio", "Sound"),
    ("brightness", "Brightness"),
    ("power", "Power"),
    ("cpu", "Processor"),
    ("calendar", "Calendar"),
];

fn link(snapshot: &Snapshot, key: &str, name: &str) -> Item {
    let mut item = Item {
        id: format!("link-{key}"),
        text: name.to_owned(),
        left: Action::Panel(key.to_owned()),
        ..Item::default()
    };
    if matches!(key, "wifi" | "bluetooth" | "mobile") {
        let (marker, state) = match snapshot.panel(key).and_then(|p| p.radio) {
            Some(true) => (StatusMarker::Enabled, "On"),
            Some(false) => (StatusMarker::Disabled, "Off"),
            None => (StatusMarker::Unknown, "Unknown"),
        };
        item.icon = Some(status_marker_icon(marker));
        item.tooltip = format!("{name} · {state}");
    }
    item
}

pub fn build(snapshot: &Snapshot) -> Panel {
    let mut rows: Vec<_> = PAGES
        .chunks(2)
        .map(|pair| Row::Buttons(pair.iter().map(|(k, n)| link(snapshot, k, n)).collect()))
        .collect();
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
    use crate::model::{Service, View};
    use crate::panels::decode_status_marker;
    #[test]
    fn indicator_uses_radio_power_even_without_a_connection() {
        let mut state = Snapshot::default();
        let mut net = View::default();
        net.panels.insert(
            "wifi".into(),
            Panel {
                radio: Some(true),
                ..Panel::default()
            },
        );
        net.panels.insert(
            "bluetooth".into(),
            Panel {
                radio: Some(false),
                ..Panel::default()
            },
        );
        state.views.insert(Service::Network, net.into());
        let items: Vec<_> = build(&state)
            .rows
            .into_iter()
            .filter_map(|r| {
                if let Row::Buttons(b) = r {
                    Some(b)
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        assert_eq!(items.len(), 8);
        // Labels stay readable normal text; state lives in a filled marker icon.
        for (item, (_, name)) in items.iter().zip(PAGES) {
            assert_eq!(item.text, name);
            assert_eq!(item.foreground, None);
        }
        assert_eq!(
            decode_status_marker(items[0].icon.as_ref().unwrap()),
            Some(StatusMarker::Enabled)
        );
        assert_eq!(
            decode_status_marker(items[1].icon.as_ref().unwrap()),
            Some(StatusMarker::Disabled)
        );
        assert_eq!(
            decode_status_marker(items[2].icon.as_ref().unwrap()),
            Some(StatusMarker::Unknown)
        );
        assert!(items[0].tooltip.contains("On"));
        assert!(items[1].tooltip.contains("Off"));
        assert!(items[2].tooltip.contains("Unknown"));
        assert!(items[3].icon.is_none());
        assert!(
            items
                .iter()
                .all(|item| !item.text.chars().any(|ch| matches!(ch, '●' | '○' | '?')))
        );
        for (item, (key, _)) in items.iter().zip(PAGES) {
            assert!(item.left == Action::Panel(key.into()));
        }
    }
}
