//! Compact context-menu model for `window-<decimal>` popups.

use crate::model::{Action, Command, Item, Panel, Row, Service};

use super::{BUTTON_HOVER, TEXT, item_enabled};

/// Width of a window context menu popup.
pub const WINDOW_MENU_WIDTH: f32 = 232.0;
pub(crate) const MENU_PADDING: f32 = 4.0;
pub(crate) const MENU_ROW_HEIGHT: f32 = 28.0;
pub(crate) const MENU_SEPARATOR_HEIGHT: f32 = 1.0;
pub(crate) const MENU_SEPARATOR_MARGIN: f32 = 4.0;
pub(crate) const MENU_DANGER_HOVER_BG: u32 = 0x6b2f37;
pub(crate) const MENU_DANGER_HOVER_FG: u32 = 0xffc1b9;
pub(crate) const MENU_ROW_PADDING_X: f32 = 10.0;
pub(crate) const MENU_ROW_BORDER: f32 = 1.0;
/// Step sent by the compact window Width/Height controls, in percent.
pub(crate) const STEPPER_STEP: i32 = 5;
pub(crate) const STEPPER_GAP: f32 = 4.0;
pub(crate) const STEPPER_BUTTON_WIDTH: f32 = 24.0;
pub(crate) const STEPPER_BUTTON_HEIGHT: f32 = 22.0;
pub(crate) const STEPPER_VALUE_WIDTH: f32 = 44.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepperDirection {
    Decrease,
    Increase,
}

impl StepperDirection {
    pub(crate) const fn delta(self) -> i32 {
        match self {
            Self::Decrease => -STEPPER_STEP,
            Self::Increase => STEPPER_STEP,
        }
    }

    /// Clone the row command for one step, preserving target, epoch and input.
    pub(crate) fn command(self, command: &Command) -> Command {
        let mut next = command.clone();
        next.value = self.delta();
        next
    }
}

pub(crate) fn stepper_key_direction(key: &str) -> Option<StepperDirection> {
    match key {
        "left" => Some(StepperDirection::Decrease),
        "right" => Some(StepperDirection::Increase),
        _ => None,
    }
}

pub(crate) fn stepper_can_step(
    value: i32,
    min: i32,
    max: i32,
    direction: StepperDirection,
) -> bool {
    match direction {
        StepperDirection::Decrease => value > min,
        StepperDirection::Increase => value < max,
    }
}

/// One of the compact window Width/Height controls supplied as `Row::Slider`
/// rows in a window context menu. They are rendered as menu rows rather than
/// regular slider state.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WindowStepper {
    pub label: String,
    pub value: i32,
    pub min: i32,
    pub max: i32,
    pub command: Command,
    pub row_index: usize,
}

pub(crate) fn is_window_stepper(row: &Row) -> bool {
    matches!(
        row,
        Row::Slider { command, .. }
            if command.service == Service::Desktop
                && matches!(command.verb.as_str(), "width-step" | "height-step")
    )
}

pub(crate) fn window_stepper(row: &Row, row_index: usize) -> Option<WindowStepper> {
    let Row::Slider {
        label,
        value,
        min,
        max,
        command,
    } = row
    else {
        return None;
    };
    if !is_window_stepper(row) {
        return None;
    }
    Some(WindowStepper {
        label: label.clone(),
        value: *value,
        min: *min,
        max: *max,
        command: command.clone(),
        row_index,
    })
}

pub(crate) fn is_window_menu_key(key: &str) -> bool {
    key.strip_prefix("window-")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct MenuItem {
    pub item: Item,
    pub danger: bool,
    pub stepper: Option<WindowStepper>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WindowMenuModel {
    /// Non-empty groups of enabled menu items. Separators are rendered between
    /// adjacent sections only.
    pub sections: Vec<Vec<MenuItem>>,
    /// Compact loading/no-actions placeholder text for a menu without rows.
    pub placeholder: Option<String>,
}

impl WindowMenuModel {
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty() && self.placeholder.is_none()
    }
}

fn is_close_item(item: &Item) -> bool {
    item.id == "close"
        || item.id.ends_with("-close")
        || item.text.eq_ignore_ascii_case("Close")
        || matches!(&item.left, Action::Send(command) if command.verb == "close")
}

fn menu_item(item: &Item, danger: bool) -> MenuItem {
    let mut item = item.clone();
    // Menu rows are self-describing; GPUI hover tooltips/descriptions are
    // redundant and suppressed.
    item.tooltip.clear();
    MenuItem {
        item,
        danger,
        stepper: None,
    }
}

pub(crate) fn build_window_menu(panel: &Panel) -> WindowMenuModel {
    let mut sections: Vec<Vec<MenuItem>> = Vec::new();
    let mut close_items: Vec<MenuItem> = Vec::new();
    let mut has_structural_rows = false;
    let mut text_fallback: Option<String> = None;
    let mut stepper_section_open = false;

    for (row_index, row) in panel.rows.iter().enumerate() {
        if let Some(stepper) = window_stepper(row, row_index) {
            has_structural_rows = true;
            if !stepper_section_open {
                sections.push(Vec::new());
                stepper_section_open = true;
            }
            let item = Item {
                id: format!(
                    "window-stepper-{}-{}",
                    stepper.command.verb, stepper.command.target
                ),
                text: stepper.label.clone(),
                left: Action::Send(stepper.command.clone()),
                ..Default::default()
            };
            if let Some(section) = sections.last_mut() {
                section.push(MenuItem {
                    item,
                    danger: false,
                    stepper: Some(stepper),
                });
            }
            continue;
        }
        stepper_section_open = false;
        match row {
            Row::Buttons(items) => {
                has_structural_rows = true;
                let mut section = Vec::new();
                for item in items {
                    if !item_enabled(item) {
                        continue;
                    }
                    if is_close_item(item) {
                        close_items.push(menu_item(item, true));
                    } else {
                        section.push(menu_item(item, false));
                    }
                }
                if !section.is_empty() {
                    sections.push(section);
                }
            }
            Row::Separator => {
                has_structural_rows = true;
            }
            Row::Text(text) => {
                if text_fallback.is_none() && !text.trim().is_empty() {
                    text_fallback = Some(text.clone());
                }
            }
            Row::Heading(_) => {}
            Row::Slider { .. }
            | Row::Password { .. }
            | Row::Calendar
            | Row::NetworkLink { .. }
            | Row::CpuGrid(_) => {
                has_structural_rows = true;
            }
        }
    }

    if !close_items.is_empty() {
        sections.push(close_items);
    }

    let placeholder = if sections.is_empty() && !has_structural_rows {
        Some(text_fallback.unwrap_or_else(|| "Loading...".to_string()))
    } else {
        None
    };

    WindowMenuModel {
        sections,
        placeholder,
    }
}

pub(crate) fn menu_natural_height(model: &WindowMenuModel) -> f32 {
    let mut content = 0.0;
    if model.placeholder.is_some() {
        content += MENU_ROW_HEIGHT;
    }
    for (index, section) in model.sections.iter().enumerate() {
        if index > 0 {
            content += MENU_SEPARATOR_HEIGHT + 2.0 * MENU_SEPARATOR_MARGIN;
        }
        content += section.len() as f32 * MENU_ROW_HEIGHT;
    }
    MENU_PADDING * 2.0 + content
}

pub(crate) fn menu_height(panel: &Panel, max_height: f32) -> f32 {
    menu_natural_height(&build_window_menu(panel))
        .min(max_height.max(0.0))
        .max(0.0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MenuHoverStyle {
    pub background: u32,
    pub foreground: u32,
}

pub(crate) fn menu_hover_style(danger: bool) -> MenuHoverStyle {
    if danger {
        MenuHoverStyle {
            background: MENU_DANGER_HOVER_BG,
            foreground: MENU_DANGER_HOVER_FG,
        }
    } else {
        MenuHoverStyle {
            background: BUTTON_HOVER,
            foreground: TEXT,
        }
    }
}

/// Layout of each focusable menu row among the direct children of the menu
/// scroll container. Separators and a loading placeholder consume child
/// indices, so this mapping keeps `ScrollHandle::scroll_to_item` accurate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MenuRowLayout {
    pub row: usize,
    pub child_index: usize,
    pub top: f32,
    pub height: f32,
    pub danger: bool,
}

pub(crate) fn menu_row_layout(model: &WindowMenuModel) -> Vec<MenuRowLayout> {
    let mut rows = Vec::new();
    let mut child_index = 0usize;
    let mut top = 0.0f32;
    let mut row = 0usize;
    if model.placeholder.is_some() {
        child_index += 1;
        top += MENU_ROW_HEIGHT;
    }
    for (section_index, section) in model.sections.iter().enumerate() {
        if section_index > 0 {
            child_index += 1;
            top += MENU_SEPARATOR_HEIGHT + 2.0 * MENU_SEPARATOR_MARGIN;
        }
        for entry in section {
            rows.push(MenuRowLayout {
                row,
                child_index,
                top,
                height: MENU_ROW_HEIGHT,
                danger: entry.danger,
            });
            row += 1;
            child_index += 1;
            top += MENU_ROW_HEIGHT;
        }
    }
    rows
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuArrow {
    Previous,
    Next,
}

pub(crate) fn menu_arrow_direction(key: &str) -> Option<MenuArrow> {
    match key {
        "up" => Some(MenuArrow::Previous),
        "down" => Some(MenuArrow::Next),
        _ => None,
    }
}

/// Keyboard menu selection wraps across all enabled rows; from no selection,
/// Next starts at the first row and Previous starts at the last row.
pub(crate) fn menu_selection_target(
    current: Option<usize>,
    row_count: usize,
    direction: MenuArrow,
) -> Option<usize> {
    if row_count == 0 {
        return None;
    }
    Some(match (current, direction) {
        (Some(index), MenuArrow::Next) => (index + 1) % row_count,
        (Some(index), MenuArrow::Previous) => (index + row_count - 1) % row_count,
        (None, MenuArrow::Next) => 0,
        (None, MenuArrow::Previous) => row_count - 1,
    })
}

/// Minimal vertical scroll offset that fully reveals a child row in a
/// viewport, matching GPUI's `ScrollStrategy::FirstVisible`. A row taller than
/// the viewport aligns its top edge.
#[cfg(test)]
pub(crate) fn reveal_scroll_offset(
    current_offset: f32,
    viewport_height: f32,
    child_top: f32,
    child_height: f32,
) -> f32 {
    if child_height > viewport_height {
        return -child_top;
    }
    let visible_top = child_top + current_offset;
    let visible_bottom = visible_top + child_height;
    if visible_top < 0.0 {
        -child_top
    } else if visible_bottom > viewport_height {
        viewport_height - (child_top + child_height)
    } else {
        current_offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Command, Service};

    fn command(verb: &str, target: &str) -> Action {
        Action::Send(Command::new(Service::Desktop, verb, target))
    }

    fn button(id: &str, text: &str, left: Action) -> Item {
        Item {
            id: id.to_string(),
            text: text.to_string(),
            tooltip: format!("{text} tooltip"),
            left,
            ..Default::default()
        }
    }

    fn panel(rows: Vec<Row>) -> Panel {
        Panel {
            title: "Window 2".to_string(),
            radio: None,
            rows,
        }
    }

    #[test]
    fn only_decimal_window_keys_are_menu_keys() {
        assert!(is_window_menu_key("window-0"));
        assert!(is_window_menu_key("window-42"));
        assert!(is_window_menu_key("window-007"));
        assert!(!is_window_menu_key("window-"));
        assert!(!is_window_menu_key("window-42x"));
        assert!(!is_window_menu_key("window-menu"));
        assert!(!is_window_menu_key("audio"));
        assert!(!is_window_menu_key("main"));
        assert!(!is_window_menu_key("tray-1"));
    }

    #[test]
    fn menu_filters_disabled_metadata_and_places_close_last_separately() {
        let focus = button("window-2-focus", "Focus", command("focus", "2"));
        let close = button("window-2-close", "Close", command("close", "2"));
        let maximize = button("window-2-maximize", "Maximize", command("maximize", "2"));
        let cycle = button("window-2-cycle", "Cycle width", Action::None);
        let detach = button("window-2-detach", "Detach", Action::None);
        let tab = button("window-2-tab", "Tab column", command("tab", "2"));
        let undo = button("window-2-undo", "Undo", command("undo", ""));
        let meta = button("window-2-meta", "metadata", Action::None);

        let model = build_window_menu(&panel(vec![
            Row::Heading("Window 2 title".into()),
            Row::Text("app M-BM-7 Floating M-BM-7 Urgent".into()),
            Row::Buttons(vec![focus.clone(), close.clone()]),
            Row::Buttons(vec![maximize.clone(), cycle]),
            Row::Buttons(vec![detach]),
            Row::Buttons(vec![tab.clone()]),
            Row::Separator,
            Row::Buttons(vec![undo.clone()]),
            Row::Buttons(vec![meta]),
        ]));

        let ids: Vec<Vec<&str>> = model
            .sections
            .iter()
            .map(|section| section.iter().map(|item| item.item.id.as_str()).collect())
            .collect();
        assert_eq!(
            ids,
            vec![
                vec!["window-2-focus"],
                vec!["window-2-maximize"],
                vec!["window-2-tab"],
                vec!["window-2-undo"],
                vec!["window-2-close"],
            ]
        );
        assert!(model.placeholder.is_none());
        // Close is separated and marked dangerous; all menu tooltips cleared.
        let close_section = model.sections.last().unwrap();
        assert_eq!(close_section.len(), 1);
        assert!(close_section[0].danger);
        assert_eq!(close_section[0].item.id, close.id);
        assert!(close_section[0].item.left == close.left);
        for item in model.sections.iter().flatten() {
            assert!(!item.danger || item.item.id == close.id);
            assert!(item.item.tooltip.is_empty());
            assert!(!matches!(&item.item.left, Action::None));
        }
        for original in [&focus, &maximize, &tab, &undo, &close] {
            let found = model
                .sections
                .iter()
                .flatten()
                .find(|entry| entry.item.id == original.id)
                .unwrap();
            assert!(found.item.left == original.left);
            assert_eq!(found.item.text, original.text);
        }
    }

    #[test]
    fn menu_removes_empty_sections_and_deduplicates_separators() {
        let enabled = button("window-9-focus", "Focus", command("focus", "9"));
        let model = build_window_menu(&panel(vec![
            Row::Separator,
            Row::Buttons(vec![button("disabled-a", "A", Action::None)]),
            Row::Separator,
            Row::Separator,
            Row::Buttons(vec![enabled]),
            Row::Separator,
            Row::Buttons(vec![button("disabled-b", "B", Action::None)]),
            Row::Separator,
        ]));
        assert_eq!(model.sections.len(), 1);
        assert_eq!(model.sections[0].len(), 1);
        assert_eq!(model.sections[0][0].item.id, "window-9-focus");

        let all_disabled = build_window_menu(&panel(vec![
            Row::Heading("Window 2".into()),
            Row::Text("metadata".into()),
            Row::Buttons(vec![
                button("a", "A", Action::None),
                button("b", "B", Action::None),
            ]),
        ]));
        assert!(all_disabled.is_empty());
        assert!(all_disabled.placeholder.is_none());
        assert_eq!(menu_natural_height(&all_disabled), MENU_PADDING * 2.0);
    }

    #[test]
    fn menu_height_counts_rows_separators_and_loading_placeholder() {
        let close = button("window-2-close", "Close", command("close", "2"));
        let panel = panel(vec![
            Row::Heading("Window 2".into()),
            Row::Text("meta".into()),
            Row::Buttons(vec![button("focus", "Focus", command("focus", "2")), close]),
            Row::Buttons(vec![button("max", "Maximize", command("maximize", "2"))]),
        ]);
        let model = build_window_menu(&panel);
        assert_eq!(model.sections.len(), 3);
        let expected = MENU_PADDING * 2.0
            + 3.0 * MENU_ROW_HEIGHT
            + 2.0 * (MENU_SEPARATOR_HEIGHT + 2.0 * MENU_SEPARATOR_MARGIN);
        assert_eq!(menu_natural_height(&model), expected);
        assert_eq!(menu_height(&panel, 1000.0), expected);
        assert_eq!(menu_height(&panel, 50.0), 50.0);
        assert_eq!(menu_height(&panel, 0.0), 0.0);
        assert_eq!(menu_height(&panel, -10.0), 0.0);

        let loading = Panel {
            title: "Loading...".into(),
            radio: None,
            rows: vec![Row::Text("Loading...".into())],
        };
        let loading_model = build_window_menu(&loading);
        assert!(loading_model.sections.is_empty());
        assert_eq!(loading_model.placeholder.as_deref(), Some("Loading..."));
        assert_eq!(
            menu_natural_height(&loading_model),
            MENU_PADDING * 2.0 + MENU_ROW_HEIGHT
        );
        assert_eq!(
            menu_height(&loading, 1000.0),
            MENU_PADDING * 2.0 + MENU_ROW_HEIGHT
        );

        let empty = Panel {
            title: "Window 7".into(),
            radio: None,
            rows: Vec::new(),
        };
        let empty_model = build_window_menu(&empty);
        assert_eq!(empty_model.placeholder.as_deref(), Some("Loading..."));
        assert_eq!(
            menu_height(&empty, 1000.0),
            MENU_PADDING * 2.0 + MENU_ROW_HEIGHT
        );
    }

    #[test]
    fn close_hover_is_red_and_normal_rows_use_standard_hover() {
        let normal = menu_hover_style(false);
        let danger = menu_hover_style(true);
        assert_eq!(normal.background, BUTTON_HOVER);
        assert_eq!(normal.foreground, TEXT);
        assert_eq!(danger.background, MENU_DANGER_HOVER_BG);
        assert_eq!(danger.foreground, MENU_DANGER_HOVER_FG);
        assert_ne!(danger.background, normal.background);
        let background_red = (danger.background >> 16) & 0xff;
        let background_green = (danger.background >> 8) & 0xff;
        let background_blue = danger.background & 0xff;
        assert!(background_red > background_green && background_red > background_blue);
    }

    #[test]
    fn arrow_keys_map_to_previous_and_next() {
        assert_eq!(menu_arrow_direction("up"), Some(MenuArrow::Previous));
        assert_eq!(menu_arrow_direction("down"), Some(MenuArrow::Next));
        assert_eq!(menu_arrow_direction("left"), None);
        assert_eq!(menu_arrow_direction("escape"), None);
    }

    #[test]
    fn capped_height_keyboard_selection_reveals_wrapped_rows() {
        let mut rows = Vec::new();
        for group in 0..7 {
            let items = (0..4)
                .map(|index| {
                    button(
                        &format!("window-2-action-{group}-{index}"),
                        &format!("Action {group}-{index}"),
                        command("focus", "2"),
                    )
                })
                .collect();
            rows.push(Row::Buttons(items));
        }
        rows.push(Row::Buttons(vec![button(
            "window-2-close",
            "Close",
            command("close", "2"),
        )]));
        let panel = panel(rows);
        let model = build_window_menu(&panel);
        let layout = menu_row_layout(&model);
        assert_eq!(layout.len(), 29);
        assert!(menu_natural_height(&model) > 600.0);

        let max_height = 600.0;
        let height = menu_height(&panel, max_height);
        assert_eq!(height, max_height);
        let viewport_height = height - MENU_PADDING * 2.0;

        // Up from root wraps to the final separated Close row, which starts
        // below the capped viewport before scrolling.
        let close_index = menu_selection_target(None, layout.len(), MenuArrow::Previous).unwrap();
        assert_eq!(close_index, layout.len() - 1);
        let close = layout[close_index];
        assert_eq!(close.row, close_index);
        assert!(close.danger);
        assert!(close.top + close.height > viewport_height);

        let offset = reveal_scroll_offset(0.0, viewport_height, close.top, close.height);
        assert!(close.top + offset >= -0.001);
        assert!(close.top + offset + close.height <= viewport_height + 0.001);

        // Down from Close wraps to the first row and scrolls it fully into view.
        let first_index =
            menu_selection_target(Some(close_index), layout.len(), MenuArrow::Next).unwrap();
        assert_eq!(first_index, 0);
        let first = layout[first_index];
        let offset = reveal_scroll_offset(offset, viewport_height, first.top, first.height);
        assert!(first.top + offset >= -0.001);
        assert!(first.top + offset + first.height <= viewport_height + 0.001);

        // Previous from first wraps back to Close and reveals it again.
        let wrapped =
            menu_selection_target(Some(first_index), layout.len(), MenuArrow::Previous).unwrap();
        assert_eq!(wrapped, close_index);
        let offset = reveal_scroll_offset(offset, viewport_height, close.top, close.height);
        assert!(close.top + offset >= -0.001);
        assert!(close.top + offset + close.height <= viewport_height + 0.001);

        // Direct-child indices account for all section separators: 29 rows
        // across 8 sections plus 7 separators gives 36 direct children.
        assert_eq!(layout.len(), 29);
        assert_eq!(layout[0].child_index, 0);
        assert_eq!(layout[4].child_index, 5);
        assert_eq!(layout.last().unwrap().child_index, 35);
        for pair in layout.windows(2) {
            assert!(pair[1].child_index > pair[0].child_index);
        }
    }

    fn stepper_row(label: &str, verb: &str, value: i32) -> Row {
        let mut command = Command::new(Service::Desktop, verb, "2");
        command.epoch = 7;
        Row::Slider {
            label: label.into(),
            value,
            min: 5,
            max: 100,
            command,
        }
    }

    #[test]
    fn window_steppers_group_consecutively_as_two_compact_rows() {
        let focus = button("window-2-focus", "Focus", command("focus", "2"));
        let maximize = button("window-2-maximize", "Maximize", command("maximize", "2"));
        let close = button("window-2-close", "Close", command("close", "2"));
        let panel = panel(vec![
            Row::Buttons(vec![focus, close]),
            stepper_row("Width", "width-step", 50),
            stepper_row("Height", "height-step", 100),
            Row::Buttons(vec![maximize]),
        ]);
        let model = build_window_menu(&panel);
        assert_eq!(model.sections.len(), 4);
        assert_eq!(model.sections[0][0].item.id, "window-2-focus");
        assert_eq!(model.sections[1].len(), 2);
        assert!(model.sections[1][0].item.left != Action::None);
        let width = model.sections[1][0].stepper.as_ref().unwrap();
        assert_eq!(width.label, "Width");
        assert_eq!(width.value, 50);
        assert_eq!((width.min, width.max), (5, 100));
        assert_eq!(width.row_index, 1);
        assert_eq!(width.command.verb, "width-step");
        assert_eq!(width.command.target, "2");
        assert_eq!(width.command.epoch, 7);
        let height = model.sections[1][1].stepper.as_ref().unwrap();
        assert_eq!(height.label, "Height");
        assert_eq!(height.value, 100);
        assert_eq!(height.row_index, 2);
        assert_eq!(height.command.verb, "height-step");
        assert_eq!(model.sections[2][0].item.id, "window-2-maximize");
        assert_eq!(model.sections[3][0].item.id, "window-2-close");
        assert!(model.sections[3][0].danger);
        assert!(model.sections[1][0].stepper.is_some());
        assert!(model.sections[0][0].stepper.is_none());

        let layout = menu_row_layout(&model);
        assert_eq!(layout.len(), 5);
        assert_eq!(
            layout.iter().map(|row| row.child_index).collect::<Vec<_>>(),
            vec![0, 2, 3, 5, 7]
        );
        assert_eq!(
            layout[1].top,
            MENU_ROW_HEIGHT + MENU_SEPARATOR_HEIGHT + 2.0 * MENU_SEPARATOR_MARGIN
        );
        assert_eq!(layout[2].top, layout[1].top + MENU_ROW_HEIGHT);
        assert_eq!(layout[1].height, MENU_ROW_HEIGHT);
        assert_eq!(layout[2].height, MENU_ROW_HEIGHT);
        let expected = MENU_PADDING * 2.0
            + 5.0 * MENU_ROW_HEIGHT
            + 3.0 * (MENU_SEPARATOR_HEIGHT + 2.0 * MENU_SEPARATOR_MARGIN);
        assert_eq!(menu_natural_height(&model), expected);
        assert_eq!(menu_height(&panel, 1000.0), expected);
    }

    #[test]
    fn non_step_slider_rows_keep_previous_structural_behavior() {
        let ordinary = Row::Slider {
            label: "Volume".into(),
            value: 50,
            min: 0,
            max: 100,
            command: Command::new(Service::Audio, "set-volume", "sink"),
        };
        let system_step = Row::Slider {
            label: "Width".into(),
            value: 50,
            min: 5,
            max: 100,
            command: Command::new(Service::System, "width-step", "2"),
        };
        assert!(!is_window_stepper(&ordinary));
        assert!(!is_window_stepper(&system_step));
        assert!(window_stepper(&ordinary, 0).is_none());
        let model = build_window_menu(&panel(vec![ordinary, system_step]));
        assert!(model.sections.is_empty());
        assert!(model.placeholder.is_none());
        assert_eq!(menu_natural_height(&model), MENU_PADDING * 2.0);
    }

    #[test]
    fn stepper_steps_preserve_command_and_respect_bounds() {
        let mut base = Command::new(Service::Desktop, "width-step", "42");
        base.epoch = 9;
        base.input = "extra".into();
        let down = StepperDirection::Decrease.command(&base);
        assert_eq!(down.value, -5);
        assert_eq!(down.epoch, 9);
        assert_eq!(down.service, Service::Desktop);
        assert_eq!(down.verb, "width-step");
        assert_eq!(down.target, "42");
        assert_eq!(down.input, "extra");
        assert_eq!(base.value, 0);
        let up = StepperDirection::Increase.command(&base);
        assert_eq!(up.value, 5);
        assert_eq!(up.epoch, 9);
        assert_eq!(up.target, "42");
        assert_eq!(StepperDirection::Decrease.delta(), -5);
        assert_eq!(StepperDirection::Increase.delta(), 5);
        assert!(stepper_can_step(50, 5, 100, StepperDirection::Decrease));
        assert!(stepper_can_step(50, 5, 100, StepperDirection::Increase));
        assert!(!stepper_can_step(5, 5, 100, StepperDirection::Decrease));
        assert!(stepper_can_step(5, 5, 100, StepperDirection::Increase));
        assert!(stepper_can_step(100, 5, 100, StepperDirection::Decrease));
        assert!(!stepper_can_step(100, 5, 100, StepperDirection::Increase));
        assert_eq!(
            stepper_key_direction("left"),
            Some(StepperDirection::Decrease)
        );
        assert_eq!(
            stepper_key_direction("right"),
            Some(StepperDirection::Increase)
        );
        assert_eq!(stepper_key_direction("up"), None);
        assert_eq!(stepper_key_direction("down"), None);
    }

    #[test]
    fn stepper_columns_match_compact_menu_geometry() {
        let content =
            WINDOW_MENU_WIDTH - 2.0 * MENU_PADDING - 2.0 * (MENU_ROW_BORDER + MENU_ROW_PADDING_X);
        let label_width =
            content - (2.0 * STEPPER_BUTTON_WIDTH + STEPPER_VALUE_WIDTH + 3.0 * STEPPER_GAP);
        assert_eq!(label_width, 98.0);
        let start = MENU_PADDING + MENU_ROW_BORDER + MENU_ROW_PADDING_X;
        let minus_left = start + label_width + STEPPER_GAP;
        let value_left = minus_left + STEPPER_BUTTON_WIDTH + STEPPER_GAP;
        let plus_left = value_left + STEPPER_VALUE_WIDTH + STEPPER_GAP;
        assert_eq!(minus_left + STEPPER_BUTTON_WIDTH / 2.0, 129.0);
        assert_eq!(value_left + STEPPER_VALUE_WIDTH / 2.0, 167.0);
        assert_eq!(plus_left + STEPPER_BUTTON_WIDTH / 2.0, 205.0);
        assert_eq!(
            plus_left + STEPPER_BUTTON_WIDTH + MENU_ROW_PADDING_X + MENU_ROW_BORDER,
            WINDOW_MENU_WIDTH - MENU_PADDING
        );
        assert_eq!(STEPPER_BUTTON_HEIGHT, 22.0);
    }
}
