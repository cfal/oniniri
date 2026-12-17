//! Compact single-column list model for `tray-menu-...` popups.
//!
//! Unlike window context menus, tray menus preserve headings, disabled
//! noninteractive rows, toggle/chevron text markers and separators supplied by
//! the tray agent.

use crate::model::{Item, Panel, Row};

use super::item_enabled;

/// Compact width for single-column tray context menus.
pub const TRAY_MENU_WIDTH: f32 = 320.0;
pub(crate) const TRAY_MENU_ROW_HEIGHT: f32 = 30.0;
pub(crate) const TRAY_MENU_SEPARATOR_HEIGHT: f32 = 1.0;
pub(crate) const TRAY_MENU_SEPARATOR_MARGIN: f32 = 4.0;
pub(crate) const TRAY_MENU_PADDING: f32 = 4.0;

pub(crate) fn is_tray_menu_key(key: &str) -> bool {
    key.strip_prefix("tray-menu-")
        .is_some_and(|rest| !rest.is_empty())
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum TrayMenuRow {
    Separator,
    Label { text: String, heading: bool },
    Item { item: Box<Item>, enabled: bool },
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TrayMenuModel {
    pub rows: Vec<TrayMenuRow>,
    pub placeholder: Option<String>,
}

impl TrayMenuModel {
    #[cfg(test)]
    pub fn enabled_count(&self) -> usize {
        self.rows
            .iter()
            .filter(|row| matches!(row, TrayMenuRow::Item { enabled: true, .. }))
            .count()
    }
}

pub(crate) fn build_tray_menu(panel: &Panel) -> TrayMenuModel {
    let mut rows = Vec::new();
    let mut pending_separator = false;
    let mut any_content = false;
    for row in &panel.rows {
        match row {
            Row::Separator => {
                if any_content {
                    pending_separator = true;
                }
            }
            Row::Heading(text) => {
                if pending_separator {
                    rows.push(TrayMenuRow::Separator);
                    pending_separator = false;
                }
                any_content = true;
                rows.push(TrayMenuRow::Label {
                    text: text.clone(),
                    heading: true,
                });
            }
            Row::Text(text) => {
                if pending_separator {
                    rows.push(TrayMenuRow::Separator);
                    pending_separator = false;
                }
                any_content = true;
                rows.push(TrayMenuRow::Label {
                    text: text.clone(),
                    heading: false,
                });
            }
            Row::Buttons(items) => {
                for item in items {
                    if pending_separator {
                        rows.push(TrayMenuRow::Separator);
                        pending_separator = false;
                    }
                    any_content = true;
                    rows.push(TrayMenuRow::Item {
                        item: Box::new(item.clone()),
                        enabled: item_enabled(item),
                    });
                }
            }
            Row::Slider { .. }
            | Row::Password { .. }
            | Row::Calendar
            | Row::NetworkLink { .. }
            | Row::CpuGrid(_) => {}
        }
    }
    let placeholder = if rows.is_empty() {
        Some("No menu items".to_string())
    } else {
        None
    };
    TrayMenuModel { rows, placeholder }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TrayMenuLayoutRow {
    pub row: usize,
    pub child_index: usize,
    pub top: f32,
    pub height: f32,
    pub focusable: bool,
}

pub(crate) fn tray_menu_layout(model: &TrayMenuModel) -> Vec<TrayMenuLayoutRow> {
    let mut layout = Vec::with_capacity(model.rows.len());
    let mut child_index = 0usize;
    let mut top = 0.0f32;
    if model.placeholder.is_some() {
        child_index += 1;
        top += TRAY_MENU_ROW_HEIGHT;
    }
    for (row_index, row) in model.rows.iter().enumerate() {
        let (height, focusable) = match row {
            TrayMenuRow::Separator => (
                TRAY_MENU_SEPARATOR_HEIGHT + 2.0 * TRAY_MENU_SEPARATOR_MARGIN,
                false,
            ),
            TrayMenuRow::Label { .. } => (TRAY_MENU_ROW_HEIGHT, false),
            TrayMenuRow::Item { enabled, .. } => (TRAY_MENU_ROW_HEIGHT, *enabled),
        };
        layout.push(TrayMenuLayoutRow {
            row: row_index,
            child_index,
            top,
            height,
            focusable,
        });
        child_index += 1;
        top += height;
    }
    layout
}

pub(crate) fn tray_menu_natural_height(model: &TrayMenuModel) -> f32 {
    let mut content = 0.0f32;
    if model.placeholder.is_some() {
        content += TRAY_MENU_ROW_HEIGHT;
    }
    content += tray_menu_layout(model)
        .iter()
        .map(|row| row.height)
        .sum::<f32>();
    TRAY_MENU_PADDING * 2.0 + content
}

pub(crate) fn tray_menu_height(panel: &Panel, max_height: f32) -> f32 {
    tray_menu_natural_height(&build_tray_menu(panel))
        .min(max_height.max(0.0))
        .max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Action, Command, Service};

    fn action(verb: &str, value: i32) -> Action {
        Action::Send(Command::new(Service::Tray, verb, "tray-7").value(value))
    }

    fn item(id: &str, text: &str, left: Action) -> Item {
        Item {
            id: id.to_string(),
            text: text.to_string(),
            left,
            ..Default::default()
        }
    }

    #[test]
    fn tray_menu_key_prefix_is_distinct_from_window_menus() {
        assert!(is_tray_menu_key("tray-menu-7"));
        assert!(is_tray_menu_key("tray-menu-7-3_4"));
        assert!(!is_tray_menu_key("tray-menu-"));
        assert!(!is_tray_menu_key("tray-7"));
        assert!(!is_tray_menu_key("window-7"));
        assert!(!is_tray_menu_key("audio"));
    }

    #[test]
    fn tray_menu_preserves_headings_disabled_rows_markers_and_separators() {
        let panel = Panel {
            title: "Example App".into(),
            radio: None,
            rows: vec![
                Row::Separator,
                Row::Heading("Section".into()),
                Row::Buttons(vec![item("lock", "\u{2713} Lock", action("menu-click", 1))]),
                Row::Buttons(vec![item("disabled", "Unavailable", Action::None)]),
                Row::Separator,
                Row::Separator,
                Row::Buttons(vec![item("more", "More \u{203a}", action("menu-open", 2))]),
                Row::Text("Loading menu\u{2026}".into()),
                Row::Buttons(vec![item("back", "\u{2190} Back", action("back", 0))]),
                Row::Separator,
            ],
        };
        let model = build_tray_menu(&panel);
        assert!(model.placeholder.is_none());
        assert_eq!(model.rows.len(), 7);
        assert!(
            matches!(&model.rows[0], TrayMenuRow::Label { text, heading: true } if text == "Section")
        );
        match &model.rows[1] {
            TrayMenuRow::Item { item, enabled } => {
                assert!(matches!(item.as_ref(), Item { text, .. } if text == "\u{2713} Lock"));
                assert!(*enabled);
            }
            _ => panic!("expected enabled toggle row"),
        }
        match &model.rows[2] {
            TrayMenuRow::Item { item, enabled } => {
                assert_eq!(item.id, "disabled");
                assert!(!*enabled);
                assert!(item.left == Action::None);
            }
            _ => panic!("expected preserved disabled row"),
        }
        assert!(matches!(&model.rows[3], TrayMenuRow::Separator));
        match &model.rows[4] {
            TrayMenuRow::Item { item, enabled } => {
                assert_eq!(item.text, "More \u{203a}");
                assert!(*enabled);
            }
            _ => panic!("expected submenu chevron row"),
        }
        assert!(
            matches!(&model.rows[5], TrayMenuRow::Label { text, heading: false } if text == "Loading menu\u{2026}")
        );
        match &model.rows[6] {
            TrayMenuRow::Item { item, enabled } => {
                assert_eq!(item.text, "\u{2190} Back");
                assert!(*enabled);
            }
            _ => panic!("expected back entry"),
        }
        assert_eq!(model.enabled_count(), 3);

        let layout = tray_menu_layout(&model);
        assert_eq!(layout.len(), 7);
        assert_eq!(layout[0].child_index, 0);
        assert!(!layout[0].focusable);
        assert!(layout[1].focusable);
        assert!(!layout[2].focusable);
        assert!(!layout[3].focusable);
        let expected = TRAY_MENU_PADDING * 2.0
            + 6.0 * TRAY_MENU_ROW_HEIGHT
            + 1.0 * (TRAY_MENU_SEPARATOR_HEIGHT + 2.0 * TRAY_MENU_SEPARATOR_MARGIN);
        assert_eq!(tray_menu_natural_height(&model), expected);
        assert_eq!(tray_menu_height(&panel, 1000.0), expected);
        assert_eq!(tray_menu_height(&panel, 40.0), 40.0);
        assert_eq!(tray_menu_height(&panel, 0.0), 0.0);
    }

    #[test]
    fn empty_or_loading_tray_menu_is_compact() {
        let loading = Panel {
            title: "Tray".into(),
            radio: None,
            rows: vec![Row::Text("Loading menu\u{2026}".into())],
        };
        let model = build_tray_menu(&loading);
        assert_eq!(model.rows.len(), 1);
        assert_eq!(
            tray_menu_natural_height(&model),
            TRAY_MENU_PADDING * 2.0 + TRAY_MENU_ROW_HEIGHT
        );

        let empty = Panel {
            title: "Tray".into(),
            radio: None,
            rows: Vec::new(),
        };
        let model = build_tray_menu(&empty);
        assert!(model.rows.is_empty());
        assert_eq!(model.placeholder.as_deref(), Some("No menu items"));
        assert_eq!(
            tray_menu_natural_height(&model),
            TRAY_MENU_PADDING * 2.0 + TRAY_MENU_ROW_HEIGHT
        );
    }
}
