//! Generic popup panel renderer used by the shell's popup controller.
//!
//! The [`Popup`] entity renders a [`Panel`] from the shared view model:
//! header with optional radio status, dashboard/close controls, headings,
//! wrapping text, button grids, sliders, password fields with real GPUI text
//! input/IME handling, separators and an interactive month calendar.

use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::Instant;

use chrono::Datelike;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Div, Entity, FocusHandle, Focusable, KeyBinding,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render, Role,
    ScrollDelta, ScrollEvent, ScrollHandle, SharedString, Stateful, Task, Window, actions, canvas,
    div, point, prelude::*, px, quad, relative, rgb, size,
};

use crate::model::*;

mod calendar;
mod menu;
mod password;
mod slider;
mod tray_menu;

use calendar::{CalendarMode, CalendarState, WEEKDAYS, format_full_date};
use menu::{
    MenuArrow, WindowMenuModel, build_window_menu, is_window_menu_key, menu_arrow_direction,
    menu_hover_style, menu_row_layout, menu_selection_target,
};
use password::PasswordField;
use slider::{
    SliderDragWrite, SliderIdentity, SliderModel, SliderRelease, active_drag_matches,
    command_with_value, fraction_from_value, normalize_range, value_from_x,
};
use tray_menu::{
    TRAY_MENU_PADDING, TRAY_MENU_ROW_HEIGHT, TRAY_MENU_SEPARATOR_HEIGHT,
    TRAY_MENU_SEPARATOR_MARGIN, TRAY_MENU_WIDTH, TrayMenuRow, build_tray_menu, is_tray_menu_key,
    tray_menu_height, tray_menu_layout,
};

actions!(
    oniniri_panels,
    [
        PanelBackspace,
        PanelDelete,
        PanelLeft,
        PanelRight,
        PanelSelectLeft,
        PanelSelectRight,
        PanelSelectAll,
        PanelHome,
        PanelEnd,
        PanelPaste,
        PanelSubmit,
    ]
);

/// Logical width of every popup panel.
pub const WIDTH: f32 = 380.0;

pub(crate) const PADDING: f32 = 14.0;
const CONTENT_WIDTH: f32 = WIDTH - 2.0 * PADDING;
const ROW_GAP: f32 = 8.0;
const HEADER_HEIGHT: f32 = 32.0;
const HEADER_GAP: f32 = 12.0;
const TEXT_LINE_HEIGHT: f32 = 20.0;
const HEADING_LINE_HEIGHT: f32 = 22.0;
const TITLE_FONT_SIZE: f32 = 16.0;
const BODY_FONT_SIZE: f32 = 14.0;
const BUTTON_HEIGHT: f32 = 44.0;
const BUTTON_GAP: f32 = 8.0;
const SLIDER_HEIGHT: f32 = 50.0;
const PASSWORD_HEIGHT: f32 = 58.0;
const CALENDAR_HEIGHT: f32 = 296.0;
const SEPARATOR_HEIGHT: f32 = 1.0;
const CALENDAR_PADDING: f32 = 10.0;
const TILE_HEIGHT: f32 = 60.0;
const TILE_ICON_SIZE: f32 = 20.0;
const TILE_BG: u32 = 0x222b37;
const TILE_HOVER: u32 = 0x314156;
const TILE_BORDER: u32 = 0x334150;
const CPU_CARD_HEIGHT: f32 = 52.0;
const CPU_GRID_GAP: f32 = 8.0;

pub(crate) const BACKGROUND: u32 = 0x191f29;
pub(crate) const SURFACE: u32 = 0x222b37;
pub(crate) const BUTTON_BG: u32 = 0x2b3645;
pub(crate) const BUTTON_HOVER: u32 = 0x415369;
pub(crate) const INPUT_BG: u32 = 0x161b23;
pub(crate) const TEXT: u32 = 0xf3f6fb;
pub(crate) const MUTED: u32 = 0xa9bbcf;
pub(crate) const BORDER: u32 = 0x414b59;
pub(crate) const ACCENT: u32 = 0x63e1a2;
pub(crate) const ACCENT_TEXT: u32 = 0x10151c;
pub(crate) const DISABLED: u32 = 0x7b899e;
pub(crate) const TRACK: u32 = 0x39485c;
const BOOST: u32 = 0xf6c85f;

const POPUP_KEY_CONTEXT: &str = "OniniriPopup";
const PASSWORD_KEY_CONTEXT: &str = "PanelPasswordInput";

// ---------------------------------------------------------------------------
// Height & pure layout helpers
// ---------------------------------------------------------------------------

fn char_width(ch: char, font_size: f32) -> f32 {
    let ratio = match ch {
        ' ' | '\t' => 0.30,
        'i' | 'l' | 'I' | '.' | ',' | '\'' | '!' | '|' | ':' | ';' => 0.30,
        c if c.is_ascii_uppercase() => 0.68,
        c if c.is_ascii_digit() => 0.58,
        c if c.is_ascii() => 0.55,
        _ => 1.0,
    };
    font_size * ratio
}

fn wrap_paragraph(paragraph: &str, width: f32, font_size: f32) -> usize {
    if paragraph.trim().is_empty() {
        return 1;
    }
    let space_width = char_width(' ', font_size);
    let mut lines = 1usize;
    let mut line_width = 0.0f32;
    for word in paragraph.split_whitespace() {
        let word_width: f32 = word.chars().map(|c| char_width(c, font_size)).sum();
        if word_width > width {
            if line_width > 0.0 {
                lines += 1;
                line_width = 0.0;
            }
            for ch in word.chars() {
                let cw = char_width(ch, font_size);
                if line_width > 0.0 && line_width + cw > width {
                    lines += 1;
                    line_width = 0.0;
                }
                line_width += cw;
            }
        } else if line_width == 0.0 {
            line_width = word_width;
        } else if line_width + space_width + word_width <= width {
            line_width += space_width + word_width;
        } else {
            lines += 1;
            line_width = word_width;
        }
    }
    lines
}

/// Estimated number of wrapped lines for a text string at a font size.
pub(crate) fn wrapped_line_count(text: &str, width: f32, font_size: f32) -> usize {
    let width = width.max(1.0);
    text.split('\n')
        .map(|paragraph| wrap_paragraph(paragraph, width, font_size))
        .sum::<usize>()
        .max(1)
}

fn button_columns(item_count: usize) -> usize {
    if item_count <= 1 { 1 } else { 2 }
}

fn buttons_row_height_kind(item_count: usize, tall: bool) -> f32 {
    if item_count == 0 {
        return 0.0;
    }
    let cols = button_columns(item_count);
    let rows = item_count.div_ceil(cols);
    let height = if tall { TILE_HEIGHT } else { BUTTON_HEIGHT };
    rows as f32 * height + (rows.saturating_sub(1)) as f32 * BUTTON_GAP
}

#[cfg(test)]
fn buttons_row_height(item_count: usize) -> f32 {
    buttons_row_height_kind(item_count, false)
}

fn is_tile_row(items: &[Item]) -> bool {
    items.iter().any(item_shows_detail)
}

fn is_brightness_stepper(items: &[Item]) -> bool {
    items.len() == 3 && items.iter().any(|item| item.id == "link-brightness")
}

fn is_output_limit_row(items: &[Item]) -> bool {
    items.len() == 3
        && items
            .iter()
            .all(|item| item.id.starts_with("output-limit-"))
}

fn is_profile_row(items: &[Item]) -> bool {
    items.len() == 3 && items.iter().all(|item| item.id.starts_with("profile-"))
}

fn is_rate_button(item: &Item) -> bool {
    item.id.starts_with("rate-")
}

fn profile_row_tile_width() -> f32 {
    (CONTENT_WIDTH - 2.0 * BUTTON_GAP) / 3.0
}

fn buttons_row_height_for_items(items: &[Item]) -> f32 {
    if is_brightness_stepper(items) || is_output_limit_row(items) {
        BUTTON_HEIGHT
    } else if is_profile_row(items) {
        TILE_HEIGHT
    } else {
        buttons_row_height_kind(items.len(), is_tile_row(items))
    }
}

fn cpu_grid_height(cells: &[(usize, Option<u32>)]) -> f32 {
    if cells.is_empty() {
        return TEXT_LINE_HEIGHT;
    }
    let rows = cells.len().div_ceil(2);
    rows as f32 * CPU_CARD_HEIGHT + (rows.saturating_sub(1)) as f32 * CPU_GRID_GAP
}

fn row_natural_height(row: &Row) -> f32 {
    match row {
        Row::Text(text) => {
            wrapped_line_count(text, CONTENT_WIDTH, BODY_FONT_SIZE) as f32 * TEXT_LINE_HEIGHT
        }
        Row::Heading(text) => {
            wrapped_line_count(text, CONTENT_WIDTH, TITLE_FONT_SIZE) as f32 * HEADING_LINE_HEIGHT
        }
        Row::Buttons(items) => buttons_row_height_for_items(items),
        Row::NetworkLink { .. } => TILE_HEIGHT,
        Row::CpuGrid(cells) => cpu_grid_height(cells),
        Row::Slider { .. } => SLIDER_HEIGHT,
        Row::Password { .. } => PASSWORD_HEIGHT,
        Row::Separator => SEPARATOR_HEIGHT,
        Row::Calendar => CALENDAR_HEIGHT,
    }
}

/// Natural content height of a panel before clamping.
pub fn natural_height(panel: &Panel) -> f32 {
    let mut total = PADDING * 2.0 + HEADER_HEIGHT;
    let heights: Vec<f32> = panel
        .rows
        .iter()
        .map(row_natural_height)
        .filter(|height| *height > 0.0)
        .collect();
    if !heights.is_empty() {
        total += HEADER_GAP;
        total += heights.iter().sum::<f32>();
        total += ROW_GAP * (heights.len().saturating_sub(1)) as f32;
    }
    total
}

/// Height of the popup for `panel`, capped to the available `max_height`.
pub fn height(panel: &Panel, max_height: f32) -> f32 {
    natural_height(panel).min(max_height.max(0.0)).max(0.0)
}

/// Logical width for a popup key. Decimal `window-<id>` context menus are
/// compact; all regular panels keep the 380 px width.
pub fn popup_width(key: &str) -> f32 {
    if is_window_menu_key(key) {
        menu::WINDOW_MENU_WIDTH
    } else if is_tray_menu_key(key) {
        TRAY_MENU_WIDTH
    } else {
        WIDTH
    }
}

/// Height for a popup key, capped to `max_height`. Regular panels reuse
/// [`height`]; window context menus use the compact menu layout and include a
/// compact loading placeholder when the panel has no rows yet.
pub fn popup_height(key: &str, panel: &Panel, max_height: f32) -> f32 {
    if is_window_menu_key(key) {
        menu::menu_height(panel, max_height)
    } else if is_tray_menu_key(key) {
        tray_menu_height(panel, max_height)
    } else {
        height(panel, max_height)
    }
}

// ---------------------------------------------------------------------------
// Pure action / dispatch helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerButton {
    Left,
    Right,
    Middle,
}

/// Buttons with no primary action are disabled.
pub(crate) fn item_enabled(item: &Item) -> bool {
    !matches!(item.left, Action::None)
}

pub(crate) fn item_primary_action(item: &Item, button: PointerButton) -> Option<Action> {
    if !item_enabled(item) {
        return None;
    }
    let action = match button {
        PointerButton::Left => &item.left,
        PointerButton::Right => &item.right,
        PointerButton::Middle => &item.middle,
    };
    (!matches!(action, Action::None)).then(|| action.clone())
}

/// Wheel over an item: positive dy (scrolling up) uses `up`, negative `down`.
pub(crate) fn item_scroll_action(item: &Item, delta_y: f32) -> Option<Action> {
    if !item_enabled(item) {
        return None;
    }
    let action = if delta_y > 0.0 {
        &item.up
    } else if delta_y < 0.0 {
        &item.down
    } else {
        return None;
    };
    (!matches!(action, Action::None)).then(|| action.clone())
}

pub(crate) fn scroll_delta_y(delta: &ScrollDelta) -> f32 {
    match delta {
        ScrollDelta::Pixels(p) => f32::from(p.y),
        ScrollDelta::Lines(p) => p.y * 20.0,
    }
}

/// Accessible description shown to assistive technology. Disabled rows keep
/// their state/tooltip text alongside the disabled status instead of losing
/// it to a generic overwrite.
fn indicator_label(indicator: Indicator) -> &'static str {
    match indicator {
        Indicator::On => "On",
        Indicator::Off => "Off",
        Indicator::Unknown => "Unknown",
    }
}

pub(crate) fn accessible_description(item: &Item) -> Option<String> {
    let detail = if item_shows_detail(item) {
        item.detail.trim()
    } else {
        ""
    };
    let tooltip = item.tooltip.trim();
    let mut state = match (detail.is_empty(), tooltip.is_empty()) {
        (true, true) => None,
        (false, true) => Some(detail.to_string()),
        (true, false) => Some(tooltip.to_string()),
        (false, false) if tooltip == detail || tooltip.contains(detail) => {
            Some(tooltip.to_string())
        }
        (false, false) if detail.contains(tooltip) => Some(detail.to_string()),
        (false, false) => Some(format!("{detail}. {tooltip}")),
    };
    if let Some(indicator) = item.indicator {
        let label = indicator_label(indicator);
        match state.as_mut() {
            Some(text) => {
                let mentioned = text
                    .split(|ch: char| !ch.is_alphanumeric())
                    .any(|word| word.eq_ignore_ascii_case(label));
                if !mentioned {
                    text.push_str("; ");
                    text.push_str(label);
                }
            }
            None => state = Some(label.to_string()),
        }
    }
    match (state, item_enabled(item)) {
        (Some(status), true) => Some(status),
        (Some(status), false) => Some(format!("{status}. Disabled")),
        (None, true) => None,
        (None, false) => Some("Disabled".to_string()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ButtonIdentity {
    pub generation: u64,
    pub action_hash: u64,
}

fn hash_service(service: Service, state: &mut DefaultHasher) {
    let tag = match service {
        Service::Desktop => 0u8,
        Service::System => 1,
        Service::Network => 2,
        Service::Tray => 3,
        Service::Audio => 4,
    };
    tag.hash(state);
}

fn hash_command(command: &Command, state: &mut DefaultHasher) {
    hash_service(command.service, state);
    command.epoch.hash(state);
    command.verb.hash(state);
    command.target.hash(state);
    command.value.hash(state);
    command.input.hash(state);
}

fn hash_action(action: &Action, state: &mut DefaultHasher) {
    match action {
        Action::None => 0u8.hash(state),
        Action::Send(command) => {
            1u8.hash(state);
            hash_command(command, state);
        }
        Action::Panel(key) => {
            2u8.hash(state);
            key.hash(state);
        }
        Action::Open(key, command) => {
            3u8.hash(state);
            key.hash(state);
            hash_command(command, state);
        }
        Action::Close => 4u8.hash(state),
        Action::Inhibit => 5u8.hash(state),
    }
}

/// Hash of button/control layout and actions, excluding live values such as
/// CPU grid percentages, slider values and text updates. A stable signature
/// keeps unrelated pointer gestures alive across periodic state refreshes.
pub(crate) fn panel_button_layout_signature(panel: &Panel) -> u64 {
    let mut state = DefaultHasher::new();
    for row in &panel.rows {
        match row {
            Row::Text(_) => 0u8.hash(&mut state),
            Row::Heading(_) => 1u8.hash(&mut state),
            Row::Buttons(items) => {
                2u8.hash(&mut state);
                items.len().hash(&mut state);
                for item in items {
                    item.id.hash(&mut state);
                    item_semantic_hash(item).hash(&mut state);
                }
            }
            Row::Slider {
                label,
                min,
                max,
                command,
                ..
            } => {
                3u8.hash(&mut state);
                label.hash(&mut state);
                hash_command(command, &mut state);
                min.hash(&mut state);
                max.hash(&mut state);
            }
            Row::Password { label, submit } => {
                4u8.hash(&mut state);
                label.hash(&mut state);
                hash_command(submit, &mut state);
            }
            Row::Separator => 5u8.hash(&mut state),
            Row::Calendar => 6u8.hash(&mut state),
            Row::CpuGrid(_) => 7u8.hash(&mut state),
            Row::NetworkLink { button, .. } => {
                8u8.hash(&mut state);
                item_semantic_hash(button).hash(&mut state);
            }
        }
    }
    state.finish()
}

/// Semantic hash of a button item's identity and all of its gesture actions.
pub(crate) fn item_semantic_hash(item: &Item) -> u64 {
    let mut state = DefaultHasher::new();
    item.id.hash(&mut state);
    hash_action(&item.left, &mut state);
    hash_action(&item.right, &mut state);
    hash_action(&item.middle, &mut state);
    hash_action(&item.up, &mut state);
    hash_action(&item.down, &mut state);
    state.finish()
}

/// Tie an interactive button's identity to the panel state generation and its
/// semantic actions, so reordering or replacing rows invalidates stale
/// press/release gestures instead of activating the new occupant.
pub(crate) fn button_identity(generation: u64, item: &Item) -> ButtonIdentity {
    ButtonIdentity {
        generation,
        action_hash: item_semantic_hash(item),
    }
}

pub(crate) fn button_activation_is_current(
    current_generation: u64,
    captured: ButtonIdentity,
) -> bool {
    captured.generation == current_generation
}

/// Semantic identity of a compact Width/Height stepper row. The live row value
/// is deliberately excluded so percentage updates keep keyboard selection and
/// repeated clicks alive; command target/epoch/range and label changes alter it.
fn stepper_semantic_hash(stepper: &menu::WindowStepper) -> u64 {
    let mut state = DefaultHasher::new();
    9u8.hash(&mut state);
    stepper.label.hash(&mut state);
    hash_command(&stepper.command, &mut state);
    stepper.min.hash(&mut state);
    stepper.max.hash(&mut state);
    state.finish()
}

fn menu_entry_action_hash(entry: &menu::MenuItem) -> u64 {
    match &entry.stepper {
        Some(stepper) => stepper_semantic_hash(stepper),
        None => item_semantic_hash(&entry.item),
    }
}

/// Compact Width/Height steppers are menu-only controls for `window-<id>`
/// popups. Everywhere else `Row::Slider` keeps regular slider state.
fn is_window_menu_stepper(key: &str, row: &Row) -> bool {
    is_window_menu_key(key) && menu::is_window_stepper(row)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StepperGesture {
    row_index: usize,
    action_hash: u64,
    generation: u64,
}

/// Validate a stepper gesture against the current panel row and bounds.
/// Percentage changes keep the same semantic hash and layout generation, so
/// repeated quick clicks survive value updates. Identity, target, epoch, range
/// or layout changes replace the hash/generation and reject stale presses.
fn stepper_step_action(
    current_generation: u64,
    expected_generation: u64,
    row: Option<&Row>,
    row_index: usize,
    expected_hash: u64,
    direction: menu::StepperDirection,
) -> Option<Action> {
    if current_generation != expected_generation {
        return None;
    }
    let row = row?;
    let current = menu::window_stepper(row, row_index)?;
    if stepper_semantic_hash(&current) != expected_hash {
        return None;
    }
    if !menu::stepper_can_step(current.value, current.min, current.max, direction) {
        return None;
    }
    Some(Action::Send(direction.command(&current.command)))
}

/// Stable identity of a menu row across panel refreshes: semantic action hash
/// (without the stale-click generation) plus duplicate occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MenuSemanticKey {
    pub action_hash: u64,
    pub occurrence: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MenuRowSpec {
    key: MenuSemanticKey,
    child_index: usize,
}

fn menu_row_specs(generation: u64, model: &WindowMenuModel) -> Vec<MenuRowSpec> {
    let layout = menu_row_layout(model);
    let mut occurrences: BTreeMap<u64, usize> = BTreeMap::new();
    let mut specs = Vec::new();
    let mut row_ordinal = 0usize;
    for section in &model.sections {
        for entry in section {
            let identity = ButtonIdentity {
                generation,
                action_hash: menu_entry_action_hash(entry),
            };
            let occurrence = *occurrences.entry(identity.action_hash).or_insert(0);
            occurrences.insert(identity.action_hash, occurrence + 1);
            let child_index = layout
                .get(row_ordinal)
                .map_or(row_ordinal, |row| row.child_index);
            specs.push(MenuRowSpec {
                key: MenuSemanticKey {
                    action_hash: identity.action_hash,
                    occurrence,
                },
                child_index,
            });
            row_ordinal += 1;
        }
    }
    specs
}

fn tray_menu_row_specs(generation: u64, model: &tray_menu::TrayMenuModel) -> Vec<MenuRowSpec> {
    let layout = tray_menu_layout(model);
    let mut occurrences: BTreeMap<u64, usize> = BTreeMap::new();
    let mut specs = Vec::new();
    for (row_index, row) in model.rows.iter().enumerate() {
        if let TrayMenuRow::Item {
            item,
            enabled: true,
        } = row
        {
            let identity = button_identity(generation, item.as_ref());
            let occurrence = *occurrences.entry(identity.action_hash).or_insert(0);
            occurrences.insert(identity.action_hash, occurrence + 1);
            let child_index = layout
                .get(row_index)
                .map_or(row_index, |row| row.child_index);
            specs.push(MenuRowSpec {
                key: MenuSemanticKey {
                    action_hash: identity.action_hash,
                    occurrence,
                },
                child_index,
            });
        }
    }
    specs
}

struct MenuFocusRebind<T> {
    handles: Vec<Option<T>>,
    selected: Option<MenuSemanticKey>,
    restore_to_root: bool,
}

fn plan_menu_focus_rebind<T: Clone>(
    old: &[(MenuSemanticKey, T)],
    new_keys: &[MenuSemanticKey],
    selected: Option<MenuSemanticKey>,
) -> MenuFocusRebind<T> {
    let handles = new_keys
        .iter()
        .map(|key| {
            old.iter()
                .find(|(old_key, _)| old_key == key)
                .map(|(_, handle)| handle.clone())
        })
        .collect();
    let (selected, restore_to_root) = match selected {
        Some(key) if new_keys.contains(&key) => (Some(key), false),
        Some(_) => (None, true),
        None => (None, false),
    };
    MenuFocusRebind {
        handles,
        selected,
        restore_to_root,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RadioDisplay {
    On,
    Off,
    Unknown,
}

/// Radio indicator state for the header. Panels without a radio (audio,
/// calendar, etc.) omit it; radio-capable panels show `?` while state is
/// unknown.
pub(crate) fn radio_display(key: &str, radio: Option<bool>) -> Option<RadioDisplay> {
    match radio {
        Some(true) => Some(RadioDisplay::On),
        Some(false) => Some(RadioDisplay::Off),
        None if matches!(key, "wifi" | "mobile" | "bluetooth") => Some(RadioDisplay::Unknown),
        None => None,
    }
}

pub(crate) const STATUS_ENABLED_COLOR: u32 = 0x63e1a2;
pub(crate) const STATUS_DISABLED_COLOR: u32 = 0x98a3b3;
const STATUS_ICON_PREFIX: &str = "oniniri:status:";

/// State marker shared by dashboard links, radio headers and sound rows.
/// Enabled/disabled markers render as filled GPUI circles; unknown keeps "?".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusMarker {
    Enabled,
    Disabled,
    Unknown,
}

impl StatusMarker {
    pub(crate) fn color(self) -> Option<u32> {
        match self {
            Self::Enabled => Some(STATUS_ENABLED_COLOR),
            Self::Disabled => Some(STATUS_DISABLED_COLOR),
            Self::Unknown => None,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Unknown => "unknown",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key {
            "enabled" => Some(Self::Enabled),
            "disabled" => Some(Self::Disabled),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

pub(crate) fn radio_status_marker(display: RadioDisplay) -> StatusMarker {
    match display {
        RadioDisplay::On => StatusMarker::Enabled,
        RadioDisplay::Off => StatusMarker::Disabled,
        RadioDisplay::Unknown => StatusMarker::Unknown,
    }
}

/// Encode a status marker in the existing `Item.icon` field for renderers
/// that draw actual GPUI shapes instead of font glyphs.
pub(crate) fn status_marker_icon(marker: StatusMarker) -> Icon {
    Icon::Name(format!("{STATUS_ICON_PREFIX}{}", marker.key()))
}

pub(crate) fn decode_status_marker(icon: &Icon) -> Option<StatusMarker> {
    match icon {
        Icon::Name(name) => name
            .strip_prefix(STATUS_ICON_PREFIX)
            .and_then(StatusMarker::from_key),
        Icon::Rgba { .. } => None,
    }
}

fn status_marker_element(marker: StatusMarker) -> AnyElement {
    match marker.color() {
        Some(color) => div()
            .size(px(8.))
            .rounded_full()
            .bg(rgb(color))
            .flex_shrink_0()
            .into_any_element(),
        None => div()
            .flex_shrink_0()
            .text_size(px(12.))
            .line_height(px(14.))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(rgb(MUTED))
            .child("?")
            .into_any_element(),
    }
}

pub(crate) fn indicator_marker(indicator: Indicator) -> StatusMarker {
    match indicator {
        Indicator::On => StatusMarker::Enabled,
        Indicator::Off => StatusMarker::Disabled,
        Indicator::Unknown => StatusMarker::Unknown,
    }
}

fn indicator_element(indicator: Indicator) -> AnyElement {
    status_marker_element(indicator_marker(indicator))
}

/// Bluetooth already lists its connected devices below the toggle.
fn item_shows_detail(item: &Item) -> bool {
    !item.detail.is_empty() && item.id != "bt-radio"
}

pub(crate) fn clipped_bounds_contains(
    bounds: Bounds<gpui::Pixels>,
    clip: Bounds<gpui::Pixels>,
    position: gpui::Point<gpui::Pixels>,
) -> bool {
    bounds.intersect(&clip).contains(&position)
}

/// Actions that discard any typed sensitive input before being dispatched.
pub(crate) fn action_clears_sensitive(current_key: &str, action: &Action) -> bool {
    match action {
        Action::Close | Action::Open(_, _) => true,
        Action::Panel(target) => target != current_key,
        _ => false,
    }
}

/// Actions that leave the current panel and should reset non-sensitive
/// transient controls (sliders, calendar navigation, scroll offset).
pub(crate) fn action_navigates_away(current_key: &str, action: &Action) -> bool {
    match action {
        Action::Close | Action::Open(_, _) => true,
        Action::Panel(target) => target != current_key,
        _ => false,
    }
}

fn password_row_identity(label: &str, submit: &Command) -> PasswordRowIdentity {
    PasswordRowIdentity {
        label: label.to_string(),
        service: submit.service,
        verb: submit.verb.clone(),
        target: submit.target.clone(),
        value: submit.value,
        input: submit.input.clone(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PasswordRowIdentity {
    label: String,
    service: Service,
    verb: String,
    target: String,
    value: i32,
    input: String,
}

// ---------------------------------------------------------------------------
// Popup entity
// ---------------------------------------------------------------------------

struct SliderControl {
    model: SliderModel,
    focus_handle: FocusHandle,
    trailing_task: Option<(Instant, Task<()>)>,
    pointer_x: f32,
}

struct MenuRowFocus {
    key: MenuSemanticKey,
    child_index: usize,
    focus_handle: FocusHandle,
}

#[derive(Clone, Copy)]
enum ButtonSpan {
    Full,
    Half,
    Fixed(f32),
    Flex,
}

#[derive(Clone, Copy)]
struct ButtonPresentation {
    span: ButtonSpan,
    tall: bool,
    inline_detail: bool,
    vertical: bool,
    identity: ButtonIdentity,
    occurrence: usize,
    hover_enabled: bool,
}

/// Persistent popup view. The shell creates one per popup surface and calls
/// [`Popup::sync`] whenever the active panel key or content changes.
pub struct Popup {
    key: String,
    panel: Panel,
    dispatch: Dispatch,
    icons: IconView,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    calendar: CalendarState,
    sliders: BTreeMap<usize, SliderControl>,
    active_slider: Option<(usize, SliderIdentity)>,
    passwords: BTreeMap<usize, (PasswordRowIdentity, Entity<PasswordField>)>,
    menu_focus: Vec<MenuRowFocus>,
    menu_selected: Option<MenuSemanticKey>,
    restore_menu_focus: bool,
    generation: u64,
    buttons_generation: u64,
    button_signature: u64,
}

struct PanelBindingsInstalled;
impl gpui::Global for PanelBindingsInstalled {}

fn install_key_bindings(cx: &mut App) {
    if cx.try_global::<PanelBindingsInstalled>().is_some() {
        return;
    }
    cx.set_global(PanelBindingsInstalled);
    cx.bind_keys([
        KeyBinding::new("backspace", PanelBackspace, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("delete", PanelDelete, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("left", PanelLeft, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("right", PanelRight, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("shift-left", PanelSelectLeft, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("shift-right", PanelSelectRight, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("home", PanelHome, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("end", PanelEnd, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("cmd-a", PanelSelectAll, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("ctrl-a", PanelSelectAll, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("cmd-v", PanelPaste, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("ctrl-v", PanelPaste, Some(PASSWORD_KEY_CONTEXT)),
        KeyBinding::new("enter", PanelSubmit, Some(PASSWORD_KEY_CONTEXT)),
    ]);
}

impl Popup {
    pub fn new(
        key: String,
        panel: Panel,
        dispatch: Dispatch,
        icons: IconView,
        cx: &mut Context<Self>,
    ) -> Self {
        install_key_bindings(cx);
        let button_signature = panel_button_layout_signature(&panel);
        let mut popup = Self {
            key,
            panel,
            dispatch,
            icons,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            calendar: CalendarState::from_local_now(),
            sliders: BTreeMap::new(),
            active_slider: None,
            passwords: BTreeMap::new(),
            menu_focus: Vec::new(),
            menu_selected: None,
            restore_menu_focus: false,
            generation: 0,
            buttons_generation: 0,
            button_signature,
        };
        popup.sync_controls(cx);
        popup
    }

    pub fn sync(&mut self, key: String, panel: Panel, cx: &mut Context<Self>) {
        let panel_changed = panel != self.panel;
        let button_signature = panel_button_layout_signature(&panel);
        if key != self.key {
            // The sensitive entities are dropped when switching panels; any
            // remaining references are cleared as well.
            self.passwords.clear();
            self.reset_non_sensitive();
            self.key = key;
            self.generation = self.generation.wrapping_add(1);
            self.buttons_generation = self.buttons_generation.wrapping_add(1);
        } else {
            if panel_changed {
                self.generation = self.generation.wrapping_add(1);
            }
            if button_signature != self.button_signature {
                self.buttons_generation = self.buttons_generation.wrapping_add(1);
            }
            self.calendar.refresh_today();
        }
        self.button_signature = button_signature;
        self.panel = panel;
        self.sync_controls(cx);
        cx.notify();
    }

    fn sync_controls(&mut self, cx: &mut Context<Self>) {
        let rows = std::mem::take(&mut self.panel.rows);
        let now = Instant::now();

        let mut new_sliders = BTreeMap::new();
        let mut new_passwords = BTreeMap::new();
        let dispatch = self.dispatch.clone();

        for (ix, row) in rows.iter().enumerate() {
            if is_window_menu_stepper(&self.key, row) {
                // Window Width/Height controls are compact menu steppers, not
                // regular slider controls with drag/trailing state.
                continue;
            }
            match row {
                Row::Slider {
                    label,
                    value,
                    min,
                    max,
                    command,
                } => {
                    let identity = SliderIdentity::from_row(label, command, *min, *max);
                    if let Some(mut existing) = self.sliders.remove(&ix)
                        && existing.model.identity == identity
                    {
                        existing.model.sync_value_at(*value, now);
                        new_sliders.insert(ix, existing);
                        continue;
                    }
                    let mut model = SliderModel::new(identity, *value);
                    model.sync_value_at(*value, now);
                    let focus_handle = cx.focus_handle().tab_stop(true);
                    new_sliders.insert(
                        ix,
                        SliderControl {
                            model,
                            focus_handle,
                            trailing_task: None,
                            pointer_x: 0.0,
                        },
                    );
                }
                Row::Password { label, submit } => {
                    let identity = password_row_identity(label, submit);
                    if let Some((existing_identity, entity)) = self.passwords.remove(&ix)
                        && existing_identity == identity
                    {
                        new_passwords.insert(ix, (existing_identity, entity));
                        continue;
                    }
                    let slot = ix;
                    let label = label.clone();
                    let submit = submit.clone();
                    let dispatch = dispatch.clone();
                    let entity = cx.new(|cx| PasswordField::new(slot, label, submit, dispatch, cx));
                    new_passwords.insert(ix, (identity, entity));
                }
                _ => {}
            }
        }

        self.panel.rows = rows;
        self.sliders = new_sliders;
        self.passwords = new_passwords;

        if let Some((active_ix, active_identity)) = self.active_slider.clone() {
            let still_active = self.sliders.get(&active_ix).is_some_and(|control| {
                control.model.identity == active_identity && control.model.dragging
            });
            if !still_active {
                self.active_slider = None;
                if let Some(control) = self.sliders.get_mut(&active_ix)
                    && control.model.identity == active_identity
                {
                    control.model.cancel_drag();
                    control.trailing_task = None;
                }
            }
        }
        self.sync_menu_focus(cx);
    }

    fn sync_menu_focus(&mut self, cx: &mut Context<Self>) {
        let old = std::mem::take(&mut self.menu_focus);
        let window_menu = is_window_menu_key(&self.key);
        let tray_menu = is_tray_menu_key(&self.key);
        if !window_menu && !tray_menu {
            if self.menu_selected.take().is_some() {
                self.restore_menu_focus = true;
            }
            return;
        }
        let specs = if window_menu {
            let model = build_window_menu(&self.panel);
            menu_row_specs(self.generation, &model)
        } else {
            let model = build_tray_menu(&self.panel);
            tray_menu_row_specs(self.generation, &model)
        };
        let old_handles: Vec<(MenuSemanticKey, FocusHandle)> = old
            .into_iter()
            .map(|row| (row.key, row.focus_handle))
            .collect();
        let new_keys: Vec<MenuSemanticKey> = specs.iter().map(|spec| spec.key).collect();
        let rebind = plan_menu_focus_rebind(&old_handles, &new_keys, self.menu_selected);
        self.menu_selected = rebind.selected;
        if rebind.restore_to_root {
            self.restore_menu_focus = true;
        }
        let mut next = Vec::with_capacity(specs.len());
        for (index, spec) in specs.into_iter().enumerate() {
            let focus_handle = rebind.handles[index]
                .clone()
                .unwrap_or_else(|| cx.focus_handle().tab_stop(true));
            next.push(MenuRowFocus {
                key: spec.key,
                child_index: spec.child_index,
                focus_handle,
            });
        }
        self.menu_focus = next;
        if let Some(selected) = self.menu_selected
            && let Some(row) = self.menu_focus.iter().find(|row| row.key == selected)
        {
            self.scroll_handle.scroll_to_item(row.child_index);
        }
    }

    fn move_menu_focus(
        &mut self,
        direction: MenuArrow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let current = self
            .menu_focus
            .iter()
            .position(|row| row.focus_handle.is_focused(window));
        let Some(target_index) = menu_selection_target(current, self.menu_focus.len(), direction)
        else {
            return false;
        };
        let target = &self.menu_focus[target_index];
        let focus_handle = target.focus_handle.clone();
        let child_index = target.child_index;
        let key = target.key;
        window.focus(&focus_handle, cx);
        self.menu_selected = Some(key);
        self.scroll_handle.scroll_to_item(child_index);
        cx.notify();
        true
    }

    /// Clear all password buffers. Uses a window when available so native
    /// text services are notified.
    fn reset_sensitive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entities: Vec<Entity<PasswordField>> = self
            .passwords
            .values()
            .map(|(_, entity)| entity.clone())
            .collect();
        for entity in entities {
            entity.update(cx, |field, cx| field.reset(window, cx));
        }
    }

    fn reset_non_sensitive(&mut self) {
        for control in self.sliders.values_mut() {
            control.model.reset();
            control.trailing_task = None;
        }
        self.active_slider = None;
        self.calendar = CalendarState::from_local_now();
        self.scroll_handle.set_offset(point(px(0.), px(0.)));
    }

    fn dispatch_action(
        &mut self,
        action: Action,
        pointer_x: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(action, Action::None) {
            return;
        }
        if action_clears_sensitive(&self.key, &action) {
            self.reset_sensitive(window, cx);
        }
        if action_navigates_away(&self.key, &action) {
            self.reset_non_sensitive();
        }
        let dispatch = self.dispatch.clone();
        dispatch(action, pointer_x, window, cx);
        cx.notify();
    }

    fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let x = f32::from(window.mouse_position().x);
        self.dispatch_action(Action::Close, x, window, cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        if key == "escape" && !modifiers.modified() {
            cx.stop_propagation();
            self.close_window(window, cx);
            return;
        }
        if key == "tab" {
            let direction = if modifiers.number_of_modifiers() == 0 {
                Some(MenuArrow::Next)
            } else if modifiers.shift && modifiers.number_of_modifiers() == 1 {
                Some(MenuArrow::Previous)
            } else {
                None
            };
            if let Some(direction) = direction {
                cx.stop_propagation();
                if is_window_menu_key(&self.key) || is_tray_menu_key(&self.key) {
                    let _ = self.move_menu_focus(direction, window, cx);
                } else {
                    match direction {
                        MenuArrow::Previous => window.focus_prev(cx),
                        MenuArrow::Next => window.focus_next(cx),
                    }
                }
            }
            return;
        }
        if (is_window_menu_key(&self.key) || is_tray_menu_key(&self.key))
            && !modifiers.modified()
            && let Some(direction) = menu_arrow_direction(key)
        {
            cx.stop_propagation();
            let _ = self.move_menu_focus(direction, window, cx);
        }
        if is_window_menu_key(&self.key)
            && !modifiers.modified()
            && let Some(direction) = menu::stepper_key_direction(key)
            && let Some(gesture) = self.focused_stepper(window)
        {
            cx.stop_propagation();
            // A constrained client can keep the same percentage indefinitely.
            // Only distinct key presses request steps, as with pointer clicks.
            if event.is_held {
                return;
            }
            let x = f32::from(window.mouse_position().x);
            self.dispatch_stepper_step(gesture, direction, x, window, cx);
        }
    }

    fn focused_stepper(&self, window: &Window) -> Option<StepperGesture> {
        let focused = self
            .menu_focus
            .iter()
            .position(|row| row.focus_handle.is_focused(window))?;
        let model = build_window_menu(&self.panel);
        let entry = model.sections.iter().flatten().nth(focused)?;
        let stepper = entry.stepper.as_ref()?;
        let action_hash = menu_entry_action_hash(entry);
        if self.menu_focus.get(focused)?.key.action_hash != action_hash {
            return None;
        }
        Some(StepperGesture {
            row_index: stepper.row_index,
            action_hash,
            generation: self.buttons_generation,
        })
    }

    fn dispatch_stepper_step(
        &mut self,
        gesture: StepperGesture,
        direction: menu::StepperDirection,
        pointer_x: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !is_window_menu_key(&self.key) {
            return;
        }
        let action = stepper_step_action(
            self.buttons_generation,
            gesture.generation,
            self.panel.rows.get(gesture.row_index),
            gesture.row_index,
            gesture.action_hash,
            direction,
        );
        let Some(action) = action else {
            return;
        };
        self.dispatch_action(action, pointer_x, window, cx);
    }

    fn slider_row_values(&self, ix: usize, identity: &SliderIdentity) -> Option<(i32, i32, i32)> {
        let row = self.panel.rows.get(ix)?;
        let Row::Slider {
            value, min, max, ..
        } = row
        else {
            return None;
        };
        let control = self.sliders.get(&ix)?;
        if &control.model.identity != identity {
            return None;
        }
        let display = control.model.display_value(*value, *min, *max);
        Some((display, *min, *max))
    }

    fn slider_write_action(
        &self,
        ix: usize,
        identity: &SliderIdentity,
        value: i32,
    ) -> Option<Action> {
        let control = self.sliders.get(&ix)?;
        if &control.model.identity != identity {
            return None;
        }
        let row = self.panel.rows.get(ix)?;
        let Row::Slider { command, .. } = row else {
            return None;
        };
        Some(Action::Send(command_with_value(command, value)))
    }

    fn slider_is_active(&self, ix: usize, identity: &SliderIdentity) -> bool {
        active_drag_matches(self.active_slider.as_ref(), ix, identity)
            && self.sliders.get(&ix).is_some_and(|control| {
                control.model.identity == *identity && control.model.dragging
            })
    }

    fn slider_begin_drag(
        &mut self,
        ix: usize,
        identity: &SliderIdentity,
        value: i32,
        pointer_x: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .sliders
            .get(&ix)
            .is_some_and(|control| control.model.identity == *identity)
        {
            return;
        }
        if let Some((old_ix, old_identity)) = self.active_slider.take()
            && let Some(control) = self.sliders.get_mut(&old_ix)
            && control.model.identity == old_identity
        {
            control.model.cancel_drag();
            control.trailing_task = None;
        }
        let mut write = SliderDragWrite::None;
        if let Some(control) = self.sliders.get_mut(&ix) {
            control.trailing_task = None;
            control.pointer_x = pointer_x;
            write = control.model.begin_drag_at(value, Instant::now());
            self.active_slider = Some((ix, identity.clone()));
            cx.notify();
        }
        if let SliderDragWrite::Send { value } = write
            && let Some(action) = self.slider_write_action(ix, identity, value)
        {
            self.dispatch_action(action, pointer_x, window, cx);
        }
    }

    fn slider_drag_to(
        &mut self,
        ix: usize,
        identity: &SliderIdentity,
        value: i32,
        pointer_x: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.slider_is_active(ix, identity) {
            return;
        }
        let now = Instant::now();
        let write = {
            let Some(control) = self.sliders.get_mut(&ix) else {
                return;
            };
            control.pointer_x = pointer_x;
            control.model.drag_to_at(value, now)
        };
        self.sync_slider_trailing_task(ix, identity, window, cx);
        if let SliderDragWrite::Send { value } = write
            && let Some(action) = self.slider_write_action(ix, identity, value)
        {
            self.dispatch_action(action, pointer_x, window, cx);
        }
        cx.notify();
    }

    fn sync_slider_trailing_task(
        &mut self,
        ix: usize,
        identity: &SliderIdentity,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (desired, epoch) = {
            let Some(control) = self.sliders.get_mut(&ix) else {
                return;
            };
            if &control.model.identity != identity {
                return;
            }
            let desired = control.model.trailing_deadline();
            let same = match (&control.trailing_task, desired) {
                (Some((stored, _)), Some(desired)) => *stored == desired,
                (None, None) => true,
                _ => false,
            };
            if same {
                return;
            }
            control.trailing_task = None;
            (desired, control.model.drag_epoch())
        };
        let Some(due) = desired else {
            return;
        };
        let delay = due.saturating_duration_since(Instant::now());
        let timer = cx.background_executor().timer(delay);
        let captured_identity = identity.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            timer.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.flush_slider_trailing(ix, &captured_identity, epoch, due, window, cx);
            });
        });
        if let Some(control) = self.sliders.get_mut(&ix)
            && control.model.identity == *identity
            && control.model.drag_epoch() == epoch
            && control.model.trailing_deadline() == Some(due)
        {
            control.trailing_task = Some((due, task));
        }
    }

    fn flush_slider_trailing(
        &mut self,
        ix: usize,
        identity: &SliderIdentity,
        epoch: u64,
        due: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.slider_is_active(ix, identity) {
            if let Some(control) = self.sliders.get_mut(&ix)
                && control.model.identity == *identity
                && control.model.drag_epoch() == epoch
            {
                control.trailing_task = None;
            }
            return;
        }
        let (write, pointer_x) = {
            let Some(control) = self.sliders.get_mut(&ix) else {
                return;
            };
            if control.model.identity != *identity
                || control.model.drag_epoch() != epoch
                || control.model.trailing_deadline() != Some(due)
            {
                return;
            }
            if matches!(&control.trailing_task, Some((stored, _)) if *stored == due) {
                control.trailing_task = None;
            }
            let write = control.model.flush_trailing_at(Instant::now());
            let pointer_x = control.pointer_x;
            (write, pointer_x)
        };
        match write {
            SliderDragWrite::Send { value } => {
                if let Some(action) = self.slider_write_action(ix, identity, value) {
                    self.dispatch_action(action, pointer_x, window, cx);
                }
                cx.notify();
            }
            SliderDragWrite::Deferred { .. } => {
                self.sync_slider_trailing_task(ix, identity, window, cx);
            }
            SliderDragWrite::None => {}
        }
    }

    fn slider_finish_drag_at(
        &mut self,
        ix: usize,
        identity: &SliderIdentity,
        value: i32,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> Option<SliderRelease> {
        if !self.slider_is_active(ix, identity) {
            return None;
        }
        self.active_slider = None;
        let control = self.sliders.get_mut(&ix)?;
        control.trailing_task = None;
        let release = control.model.finish_drag_at_value(value, now)?;
        cx.notify();
        Some(release)
    }

    fn dispatch_slider_release(
        &mut self,
        ix: usize,
        identity: &SliderIdentity,
        release: SliderRelease,
        pointer_x: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if release.dispatch
            && let Some(action) = self.slider_write_action(ix, identity, release.value)
        {
            self.dispatch_action(action, pointer_x, window, cx);
        }
        self.schedule_slider_expiry(ix, identity.clone(), release.deadline, cx);
    }

    fn slider_set_pending(
        &mut self,
        ix: usize,
        identity: &SliderIdentity,
        value: i32,
        cx: &mut Context<Self>,
    ) -> Option<Instant> {
        let control = self.sliders.get_mut(&ix)?;
        if &control.model.identity != identity {
            return None;
        }
        control.model.set_pending_at(value, Instant::now());
        let deadline = control.model.pending_deadline();
        cx.notify();
        deadline
    }

    fn schedule_slider_expiry(
        &mut self,
        ix: usize,
        identity: SliderIdentity,
        deadline: Instant,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let now = Instant::now();
            if deadline > now {
                cx.background_executor().timer(deadline - now).await;
            }
            this.update(cx, |this, cx| {
                if let Some(control) = this.sliders.get_mut(&ix)
                    && control.model.identity == identity
                    && control.model.expire_pending()
                {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn tooltip_view(text: String) -> impl Fn(&mut Window, &mut App) -> gpui::AnyView + 'static {
        move |_, cx| {
            let text: SharedString = text.clone().into();
            cx.new(|_| TooltipView { text }).into()
        }
    }

    fn render_menu_row(
        &self,
        entry: &menu::MenuItem,
        identity: ButtonIdentity,
        occurrence: usize,
        focus_handle: Option<&FocusHandle>,
        hover_enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let item = &entry.item;
        let danger = entry.danger;
        let left = item.left.clone();
        let click_listener = cx.listener(move |this, event: &ClickEvent, window, cx| {
            if event.is_right_click() || event.is_middle_click() {
                return;
            }
            if !button_activation_is_current(this.generation, identity) {
                return;
            }
            if !matches!(left, Action::None) {
                let x = f32::from(event.position().x);
                this.dispatch_action(left.clone(), x, window, cx);
            }
        });
        let hover = menu_hover_style(danger);
        let element_id = format!(
            "window-menu-item-{:x}-{:016x}-{occurrence}",
            identity.generation, identity.action_hash
        );
        div()
            .id(element_id)
            .role(Role::MenuItem)
            .aria_label(SharedString::from(item.text.clone()))
            .focusable()
            .tab_stop(true)
            .when_some(focus_handle, |el, handle| el.track_focus(handle))
            .cursor_pointer()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .w_full()
            .h(px(menu::MENU_ROW_HEIGHT))
            .px(px(menu::MENU_ROW_PADDING_X))
            .rounded(px(6.))
            .text_color(rgb(TEXT))
            .border(px(menu::MENU_ROW_BORDER))
            .border_color(rgb(BACKGROUND))
            .when(hover_enabled, move |el| {
                el.hover(move |style| {
                    style
                        .bg(rgb(hover.background))
                        .text_color(rgb(hover.foreground))
                })
            })
            .focus(|style| style.border_color(rgb(ACCENT)))
            .on_click(click_listener)
            .child(div().flex_1().min_w_0().truncate().child(item.text.clone()))
            .into_any_element()
    }

    fn render_stepper_row(
        &self,
        stepper: &menu::WindowStepper,
        identity: ButtonIdentity,
        occurrence: usize,
        focus_handle: Option<&FocusHandle>,
        hover_enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = stepper.label.clone();
        let value = stepper.value;
        let min = stepper.min;
        let max = stepper.max;
        let gesture = StepperGesture {
            row_index: stepper.row_index,
            action_hash: identity.action_hash,
            generation: identity.generation,
        };
        let element_id = format!(
            "window-menu-stepper-{:x}-{:016x}-{occurrence}",
            identity.generation, identity.action_hash
        );
        let button = |direction| {
            use menu::StepperDirection::{Decrease, Increase};
            let (verb, glyph, bound, limit) = match direction {
                Decrease => ("Decrease", "−", "minimum", min),
                Increase => ("Increase", "+", "maximum", max),
            };
            let enabled = menu::stepper_can_step(value, min, max, direction);
            let description = if enabled {
                format!("{verb} by {} percentage points", menu::STEPPER_STEP)
            } else {
                format!("Disabled at the {bound} of {limit} percent")
            };
            div()
                .id(format!("{element_id}-{verb}"))
                .role(Role::Button)
                .aria_label(SharedString::from(format!(
                    "{verb} {}",
                    label.to_ascii_lowercase()
                )))
                .aria_description(SharedString::from(description))
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .w(px(menu::STEPPER_BUTTON_WIDTH))
                .h(px(menu::STEPPER_BUTTON_HEIGHT))
                .rounded(px(4.))
                .bg(rgb(BUTTON_BG))
                .border(px(menu::MENU_ROW_BORDER))
                .border_color(rgb(BUTTON_BG))
                .text_color(rgb(if enabled { TEXT } else { DISABLED }))
                .when(enabled, |el| {
                    el.cursor_pointer()
                        .when(hover_enabled, |el| {
                            el.hover(|style| style.bg(rgb(BUTTON_HOVER)).border_color(rgb(ACCENT)))
                        })
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if !event.is_right_click() && !event.is_middle_click() {
                                let x = f32::from(event.position().x);
                                this.dispatch_stepper_step(gesture, direction, x, window, cx);
                            }
                        }))
                })
                .when(!enabled, |el| el.opacity(0.5))
                .child(glyph)
        };
        let decrease = button(menu::StepperDirection::Decrease);
        let increase = button(menu::StepperDirection::Increase);
        let value_text = format!("{value}%");
        let value_el = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .w(px(menu::STEPPER_VALUE_WIDTH))
            .text_color(rgb(TEXT))
            .child(value_text.clone());
        let description = format!(
            "{value}% (minimum {min}%, maximum {max}%). Use Left and Right arrows to change by {}%.",
            menu::STEPPER_STEP
        );

        div()
            .id(element_id)
            .role(Role::Group)
            .aria_label(SharedString::from(label.clone()))
            .aria_description(SharedString::from(description))
            .aria_value(SharedString::from(value_text))
            .aria_numeric_value(value as f64)
            .aria_min_numeric_value(min as f64)
            .aria_max_numeric_value(max as f64)
            .aria_numeric_value_step(menu::STEPPER_STEP as f64)
            .focusable()
            .tab_stop(true)
            .when_some(focus_handle, |el, handle| el.track_focus(handle))
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(menu::STEPPER_GAP))
            .w_full()
            .h(px(menu::MENU_ROW_HEIGHT))
            .px(px(menu::MENU_ROW_PADDING_X))
            .rounded(px(6.))
            .text_color(rgb(TEXT))
            .border(px(menu::MENU_ROW_BORDER))
            .border_color(rgb(BACKGROUND))
            .focus(|style| style.border_color(rgb(ACCENT)))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(decrease)
            .child(value_el)
            .child(increase)
            .into_any_element()
    }

    fn render_window_menu(
        &self,
        panel: &Panel,
        hover_enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let model = build_window_menu(panel);
        let mut scroll_children: Vec<AnyElement> = Vec::new();
        let mut occurrences: BTreeMap<u64, usize> = BTreeMap::new();
        let mut row_ordinal = 0usize;

        if let Some(placeholder) = &model.placeholder {
            scroll_children.push(
                div()
                    .id("window-menu-placeholder")
                    .role(Role::Status)
                    .aria_label(SharedString::from(placeholder.clone()))
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .w_full()
                    .h(px(menu::MENU_ROW_HEIGHT))
                    .px(px(10.))
                    .text_color(rgb(MUTED))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(placeholder.clone()),
                    )
                    .into_any_element(),
            );
        }

        for (section_index, section) in model.sections.iter().enumerate() {
            if section_index > 0 {
                scroll_children.push(
                    div()
                        .id(("window-menu-separator", section_index))
                        .w_full()
                        .flex_shrink_0()
                        .py(px(menu::MENU_SEPARATOR_MARGIN))
                        .child(
                            div()
                                .h(px(menu::MENU_SEPARATOR_HEIGHT))
                                .w_full()
                                .flex_shrink_0()
                                .bg(rgb(BORDER)),
                        )
                        .into_any_element(),
                );
            }
            for entry in section {
                let action_hash = menu_entry_action_hash(entry);
                let occurrence = *occurrences.entry(action_hash).or_insert(0);
                occurrences.insert(action_hash, occurrence + 1);
                let key = MenuSemanticKey {
                    action_hash,
                    occurrence,
                };
                let focus_handle = self
                    .menu_focus
                    .get(row_ordinal)
                    .filter(|row| row.key == key)
                    .map(|row| &row.focus_handle);
                if let Some(stepper) = &entry.stepper {
                    let identity = ButtonIdentity {
                        generation: self.buttons_generation,
                        action_hash,
                    };
                    scroll_children.push(self.render_stepper_row(
                        stepper,
                        identity,
                        occurrence,
                        focus_handle,
                        hover_enabled,
                        cx,
                    ));
                } else {
                    let identity = button_identity(self.generation, &entry.item);
                    scroll_children.push(self.render_menu_row(
                        entry,
                        identity,
                        occurrence,
                        focus_handle,
                        hover_enabled,
                        cx,
                    ));
                }
                row_ordinal += 1;
            }
        }

        let label = if panel.title.is_empty() {
            "Window menu".to_string()
        } else {
            panel.title.clone()
        };
        div()
            .id("popup-root")
            .key_context(POPUP_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .tab_stop(false)
            .role(Role::Menu)
            .aria_label(SharedString::from(label))
            .on_key_down(cx.listener(Self::on_key_down))
            .w(px(menu::WINDOW_MENU_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .p(px(menu::MENU_PADDING))
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .font_family("Noto Sans")
            .text_size(px(BODY_FONT_SIZE))
            .line_height(px(TEXT_LINE_HEIGHT))
            .child(
                div()
                    .id("window-menu-scroll")
                    .flex()
                    .flex_col()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .children(scroll_children),
            )
            .into_any_element()
    }

    fn render_tray_menu(
        &self,
        panel: &Panel,
        hover_enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let model = build_tray_menu(panel);
        let mut scroll_children: Vec<AnyElement> = Vec::new();
        let mut occurrences: BTreeMap<u64, usize> = BTreeMap::new();
        let mut focus_ordinal = 0usize;

        if let Some(placeholder) = &model.placeholder {
            scroll_children.push(
                div()
                    .id("tray-menu-placeholder")
                    .role(Role::Status)
                    .aria_label(SharedString::from(placeholder.clone()))
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .w_full()
                    .h(px(TRAY_MENU_ROW_HEIGHT))
                    .px(px(10.))
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .text_color(rgb(MUTED))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(placeholder.clone()),
                    )
                    .into_any_element(),
            );
        }

        for (row_index, row) in model.rows.iter().enumerate() {
            match row {
                TrayMenuRow::Separator => {
                    scroll_children.push(
                        div()
                            .id(("tray-menu-separator", row_index))
                            .w_full()
                            .flex_shrink_0()
                            .py(px(TRAY_MENU_SEPARATOR_MARGIN))
                            .child(
                                div()
                                    .h(px(TRAY_MENU_SEPARATOR_HEIGHT))
                                    .w_full()
                                    .flex_shrink_0()
                                    .bg(rgb(BORDER)),
                            )
                            .into_any_element(),
                    );
                }
                TrayMenuRow::Label { text, heading } => {
                    let mut label = div()
                        .id(("tray-menu-label", row_index))
                        .role(Role::Label)
                        .aria_label(SharedString::from(text.clone()))
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .w_full()
                        .h(px(TRAY_MENU_ROW_HEIGHT))
                        .px(px(10.))
                        .text_color(rgb(MUTED));
                    if *heading {
                        label = label.text_size(px(12.)).font_weight(gpui::FontWeight::BOLD);
                    } else {
                        label = label.text_size(px(13.)).line_height(px(18.));
                    }
                    scroll_children.push(
                        label
                            .child(div().flex_1().min_w_0().truncate().child(text.clone()))
                            .into_any_element(),
                    );
                }
                TrayMenuRow::Item {
                    item,
                    enabled: false,
                } => {
                    let mut row_el = div()
                        .id(("tray-menu-row", row_index))
                        .role(Role::Label)
                        .aria_label(SharedString::from(item.text.clone()))
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(8.))
                        .w_full()
                        .h(px(TRAY_MENU_ROW_HEIGHT))
                        .px(px(10.))
                        .rounded(px(6.))
                        .text_size(px(BODY_FONT_SIZE))
                        .line_height(px(TEXT_LINE_HEIGHT))
                        .text_color(rgb(MUTED));
                    if let Some(description) = accessible_description(item.as_ref()) {
                        row_el = row_el.aria_description(SharedString::from(description));
                    }
                    scroll_children.push(
                        row_el
                            .child(div().flex_1().min_w_0().truncate().child(item.text.clone()))
                            .into_any_element(),
                    );
                }
                TrayMenuRow::Item {
                    item,
                    enabled: true,
                } => {
                    let identity = button_identity(self.generation, item.as_ref());
                    let occurrence = *occurrences.entry(identity.action_hash).or_insert(0);
                    occurrences.insert(identity.action_hash, occurrence + 1);
                    let key = MenuSemanticKey {
                        action_hash: identity.action_hash,
                        occurrence,
                    };
                    let focus_handle = self
                        .menu_focus
                        .get(focus_ordinal)
                        .filter(|row| row.key == key)
                        .map(|row| &row.focus_handle);
                    focus_ordinal += 1;

                    let left = item_primary_action(item.as_ref(), PointerButton::Left)
                        .unwrap_or(Action::None);
                    let right = item_primary_action(item.as_ref(), PointerButton::Right)
                        .unwrap_or(Action::None);
                    let middle = item_primary_action(item.as_ref(), PointerButton::Middle)
                        .unwrap_or(Action::None);
                    let scroll_item = item.as_ref().clone();
                    let click_listener =
                        cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if event.is_right_click() || event.is_middle_click() {
                                return;
                            }
                            if !button_activation_is_current(this.generation, identity) {
                                return;
                            }
                            if !matches!(left, Action::None) {
                                let x = f32::from(event.position().x);
                                this.dispatch_action(left.clone(), x, window, cx);
                            }
                        });
                    let aux_listener = cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if !button_activation_is_current(this.generation, identity) {
                            return;
                        }
                        let action = if event.is_middle_click() {
                            middle.clone()
                        } else if event.is_right_click() {
                            right.clone()
                        } else {
                            return;
                        };
                        if !matches!(action, Action::None) {
                            let x = f32::from(event.position().x);
                            this.dispatch_action(action, x, window, cx);
                        }
                    });
                    let scroll_listener =
                        cx.listener(move |this, event: &ScrollEvent, window, cx| {
                            if !button_activation_is_current(this.generation, identity) {
                                return;
                            }
                            let dy = scroll_delta_y(&event.delta);
                            if let Some(action) = item_scroll_action(&scroll_item, dy) {
                                let x = f32::from(event.position.x);
                                this.dispatch_action(action, x, window, cx);
                                cx.stop_propagation();
                            }
                        });

                    let element_id = format!(
                        "tray-menu-item-{:x}-{:016x}-{occurrence}",
                        identity.generation, identity.action_hash
                    );
                    let foreground = item.foreground.map(rgb).unwrap_or_else(|| rgb(TEXT));
                    let background = item.background.map(rgb).unwrap_or_else(|| rgb(SURFACE));
                    let mut row_el = div()
                        .id(element_id)
                        .role(Role::MenuItem)
                        .aria_label(SharedString::from(item.text.clone()))
                        .focusable()
                        .tab_stop(true)
                        .when_some(focus_handle, |el, handle| el.track_focus(handle))
                        .cursor_pointer()
                        .flex()
                        .flex_row()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(8.))
                        .w_full()
                        .h(px(TRAY_MENU_ROW_HEIGHT))
                        .px(px(10.))
                        .rounded(px(6.))
                        .bg(background)
                        .text_color(foreground)
                        .text_size(px(BODY_FONT_SIZE))
                        .line_height(px(TEXT_LINE_HEIGHT))
                        .border_1()
                        .border_color(rgb(SURFACE))
                        .when(hover_enabled, move |el| {
                            el.hover(move |style| {
                                style.bg(rgb(BUTTON_HOVER)).border_color(rgb(ACCENT))
                            })
                        })
                        .focus(|style| style.border_color(rgb(ACCENT)))
                        .on_click(click_listener)
                        .on_aux_click(aux_listener)
                        .on_scroll(scroll_listener);
                    if let Some(description) = accessible_description(item.as_ref()) {
                        row_el = row_el.aria_description(SharedString::from(description));
                    }
                    if let Some(icon) = &item.icon {
                        if let Some(marker) = decode_status_marker(icon) {
                            row_el = row_el.child(status_marker_element(marker));
                        } else {
                            row_el = row_el.child((self.icons)(icon, 16.0, cx));
                        }
                    }
                    scroll_children.push(
                        row_el
                            .child(div().flex_1().min_w_0().truncate().child(item.text.clone()))
                            .into_any_element(),
                    );
                }
            }
        }

        let label = if panel.title.trim().is_empty() {
            "Menu".to_string()
        } else {
            panel.title.clone()
        };
        div()
            .id("popup-root")
            .key_context(POPUP_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .tab_stop(false)
            .role(Role::Menu)
            .aria_label(SharedString::from(label))
            .on_key_down(cx.listener(Self::on_key_down))
            .w(px(TRAY_MENU_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .p(px(TRAY_MENU_PADDING))
            .bg(rgb(SURFACE))
            .text_color(rgb(TEXT))
            .font_family("Noto Sans")
            .text_size(px(BODY_FONT_SIZE))
            .line_height(px(TEXT_LINE_HEIGHT))
            .child(
                div()
                    .id("tray-menu-scroll")
                    .flex()
                    .flex_col()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .children(scroll_children),
            )
            .into_any_element()
    }

    fn render_header(&self, hover_enabled: bool, cx: &mut Context<Self>) -> AnyElement {
        let title = if self.panel.title.is_empty() && self.key == "main" {
            "Quick Settings".to_string()
        } else {
            self.panel.title.clone()
        };
        let radio = self.panel.radio;

        let grid_listener = cx.listener(|this, event: &ClickEvent, window, cx| {
            let x = f32::from(event.position().x);
            this.dispatch_action(Action::Panel("main".to_string()), x, window, cx);
        });
        let close_listener = cx.listener(|this, event: &ClickEvent, window, cx| {
            let x = f32::from(event.position().x);
            this.dispatch_action(Action::Close, x, window, cx);
        });

        let grid_button = header_icon_button(
            "panel-grid-to-main",
            "Dashboard",
            hover_enabled,
            grid_listener,
        )
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(2.))
                .size(px(14.))
                .children((0..4).map(|_| div().size(px(6.)).rounded(px(1.)).bg(rgb(TEXT)))),
        );

        let close_button =
            header_icon_button("panel-close", "Close", hover_enabled, close_listener)
                .text_size(px(18.))
                .line_height(px(18.))
                .child("×");

        div()
            .id("panel-header-wrapper")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .h(px(HEADER_HEIGHT))
            .w_full()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .id("panel-title")
                            .role(Role::Heading)
                            .aria_level(2)
                            .aria_label(title.clone())
                            .min_w_0()
                            .truncate()
                            .text_size(px(TITLE_FONT_SIZE))
                            .line_height(px(22.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(title),
                    )
                    .when_some(radio_display(&self.key, radio), |el, status| {
                        let description = match status {
                            RadioDisplay::On => "Radio enabled",
                            RadioDisplay::Off => "Radio disabled",
                            RadioDisplay::Unknown => "Radio state unknown",
                        };
                        let indicator = status_marker_element(radio_status_marker(status));
                        el.child(
                            div()
                                .id(("panel-radio", self.generation))
                                .role(Role::Status)
                                .aria_label(description)
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(16.))
                                .tooltip(Self::tooltip_view(description.to_string()))
                                .child(indicator),
                        )
                    }),
            )
            .child(grid_button)
            .child(close_button)
            .into_any_element()
    }

    fn render_button(
        &self,
        item: &Item,
        presentation: ButtonPresentation,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let ButtonPresentation {
            span,
            tall,
            inline_detail,
            vertical,
            identity,
            occurrence,
            hover_enabled,
        } = presentation;
        let enabled = item_enabled(item);
        let left = item_primary_action(item, PointerButton::Left).unwrap_or(Action::None);
        let right = item_primary_action(item, PointerButton::Right).unwrap_or(Action::None);
        let middle = item_primary_action(item, PointerButton::Middle).unwrap_or(Action::None);
        let scroll_item = item.clone();

        let click_listener = cx.listener(move |this, event: &ClickEvent, window, cx| {
            if event.is_right_click() || event.is_middle_click() {
                return;
            }
            if !button_activation_is_current(this.buttons_generation, identity) {
                return;
            }
            if !matches!(left, Action::None) {
                let x = f32::from(event.position().x);
                this.dispatch_action(left.clone(), x, window, cx);
            }
        });
        let aux_listener = cx.listener(move |this, event: &ClickEvent, window, cx| {
            if !button_activation_is_current(this.buttons_generation, identity) {
                return;
            }
            let action = if event.is_middle_click() {
                middle.clone()
            } else if event.is_right_click() {
                right.clone()
            } else {
                return;
            };
            if !matches!(action, Action::None) {
                let x = f32::from(event.position().x);
                this.dispatch_action(action, x, window, cx);
            }
        });
        let scroll_listener = cx.listener(move |this, event: &ScrollEvent, window, cx| {
            if !button_activation_is_current(this.buttons_generation, identity) {
                return;
            }
            let dy = scroll_delta_y(&event.delta);
            if let Some(action) = item_scroll_action(&scroll_item, dy) {
                let x = f32::from(event.position.x);
                this.dispatch_action(action, x, window, cx);
                cx.stop_propagation();
            }
        });

        let card_tile = tall || vertical;
        let default_bg = if card_tile { TILE_BG } else { BUTTON_BG };
        let default_border = if card_tile { TILE_BORDER } else { default_bg };
        let default_hover = if card_tile { TILE_HOVER } else { BUTTON_HOVER };
        let background = item.background.map(rgb).unwrap_or_else(|| rgb(default_bg));
        let border_color = item
            .background
            .map(rgb)
            .unwrap_or_else(|| rgb(default_border));
        let foreground = item.foreground.map(rgb).unwrap_or_else(|| rgb(TEXT));
        let hover_background = item.background.is_none();
        let tile_width = (CONTENT_WIDTH - BUTTON_GAP) / 2.0;
        let height = if card_tile {
            TILE_HEIGHT
        } else {
            BUTTON_HEIGHT
        };
        let element_id = format!(
            "panel-button-{:x}-{:016x}-{occurrence}",
            identity.generation, identity.action_hash
        );

        let description = accessible_description(item);
        let label = if enabled {
            item.text.clone()
        } else {
            format!("{} (disabled)", item.text)
        };
        let mut button = div()
            .id(element_id)
            .role(Role::Button)
            .aria_label(SharedString::from(label))
            .when_some(description, |el, description| {
                el.aria_description(SharedString::from(description))
            })
            .when(!item.tooltip.is_empty(), |el| {
                el.tooltip(Self::tooltip_view(item.tooltip.clone()))
            })
            .flex()
            .when(vertical, |el| el.flex_col().justify_center())
            .when(!vertical, |el| el.flex_row())
            .items_center()
            .gap(px(if vertical {
                4.
            } else if card_tile {
                10.
            } else {
                8.
            }))
            .px(px(if vertical {
                6.
            } else if tall {
                12.
            } else {
                10.
            }))
            .h(px(height))
            .min_w_0();
        button = match span {
            ButtonSpan::Full => button.w_full(),
            ButtonSpan::Half => button.w(px(tile_width)),
            ButtonSpan::Fixed(width) => button.w(px(width)).flex_shrink_0(),
            ButtonSpan::Flex => button.flex_1().min_w_0(),
        };
        let centered = matches!(span, ButtonSpan::Fixed(_)) && !vertical;
        let rate_centered = is_rate_button(item);
        let mut button = button
            .bg(background)
            .text_color(foreground)
            .border_1()
            .border_color(border_color)
            .rounded(px(if card_tile { 10. } else { 9. }))
            .when(enabled, |el| {
                el.focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .when(hover_enabled, move |el| {
                        el.hover(move |style| {
                            let style = style.border_color(rgb(ACCENT));
                            if hover_background {
                                style.bg(rgb(default_hover))
                            } else {
                                style
                            }
                        })
                    })
                    .focus(|style| style.border_color(rgb(ACCENT)))
                    .on_click(click_listener)
                    .on_aux_click(aux_listener)
                    .on_scroll(scroll_listener)
            })
            .when(!enabled, |el| el.opacity(0.5));

        if let Some(icon) = &item.icon {
            if let Some(marker) = decode_status_marker(icon) {
                button = button.child(status_marker_element(marker));
            } else {
                let size = if card_tile { TILE_ICON_SIZE } else { 18.0 };
                button = button.child((self.icons)(icon, size, cx));
            }
        }

        let content = if vertical {
            let mut heading = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(4.))
                .min_w_0()
                .w_full()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .child(item.text.clone()),
                );
            heading = heading.when_some(item.indicator, |el, indicator| {
                el.child(indicator_element(indicator))
            });
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(4.))
                .min_w_0()
                .w_full()
                .child(heading)
        } else {
            let detail_visible = item_shows_detail(item);
            let mut heading = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .min_w_0()
                .w_full();
            if centered || rate_centered {
                heading = heading.justify_center();
            } else if inline_detail && detail_visible {
                heading = heading.justify_between();
            }
            let label_el = div().min_w_0().truncate().child(item.text.clone());
            let label_el = if inline_detail && detail_visible {
                label_el.flex_1()
            } else {
                label_el
            };
            heading = heading.child(label_el);
            if inline_detail && detail_visible {
                heading = heading.child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .text_color(rgb(MUTED))
                        .child(item.detail.clone()),
                );
            }
            heading = heading.when_some(item.indicator, |el, indicator| {
                el.child(indicator_element(indicator))
            });
            let mut content = div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .flex_1()
                .min_w_0()
                .child(heading);
            if !inline_detail && detail_visible {
                content = content.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .text_color(rgb(MUTED))
                        .child(item.detail.clone()),
                );
            }
            content
        };
        button.child(content)
    }

    fn render_slider(&self, row_ix: usize, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let Row::Slider {
            label,
            value,
            min,
            max,
            command,
        } = row
        else {
            return div().into_any_element();
        };
        let (label, value, min, max, command) =
            (label.clone(), *value, *min, *max, command.clone());
        let Some(control) = self.sliders.get(&row_ix) else {
            return div().into_any_element();
        };
        let identity = control.model.identity.clone();
        let focus_handle = control.focus_handle.clone();
        let display = control.model.display_value(value, min, max);
        let (lo, hi) = normalize_range(min, max);
        let audio = command.service == Service::Audio;
        // A different mixer can leave the output above the chosen limit.
        // Keep the actual reading visible until the next explicit adjustment.
        let reading = if audio
            && value > hi
            && !control.model.dragging
            && control.model.pending_value.is_none()
        {
            value
        } else {
            display
        };
        let value_text = if audio || (lo == 0 && hi == 100) {
            format!("{reading}%")
        } else {
            display.to_string()
        };

        let key_listener = {
            let identity = identity.clone();
            let command = command.clone();
            let focus_handle = focus_handle.clone();
            cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if !focus_handle.is_focused(window) || event.keystroke.modifiers.modified() {
                    return;
                }
                let Some((current, min, max)) = this.slider_row_values(row_ix, &identity) else {
                    return;
                };
                let next = this.sliders.get(&row_ix).and_then(|control| {
                    control
                        .model
                        .keyboard_adjustment(current, &event.keystroke.key, min, max)
                });
                if let Some(next) = next {
                    cx.stop_propagation();
                    let deadline = this.slider_set_pending(row_ix, &identity, next, cx);
                    let command = command_with_value(&command, next);
                    let x = f32::from(window.mouse_position().x);
                    this.dispatch_action(Action::Send(command), x, window, cx);
                    if let Some(deadline) = deadline {
                        this.schedule_slider_expiry(row_ix, identity.clone(), deadline, cx);
                    }
                }
            })
        };

        let slider_entity = cx.entity();
        let canvas_identity = identity.clone();
        let wrapper_handle = focus_handle.clone();
        let canvas = canvas(
            |bounds: Bounds<gpui::Pixels>, window, _cx| {
                window.insert_hitbox(bounds, gpui::HitboxBehavior::Normal)
            },
            move |bounds: Bounds<gpui::Pixels>, hitbox, window, cx| {
                let (display, min, max) = match slider_entity.read(cx).sliders.get(&row_ix) {
                    Some(control) if control.model.identity == canvas_identity => {
                        let row = slider_entity.read(cx).panel.rows.get(row_ix).cloned();
                        match row {
                            Some(Row::Slider {
                                value, min, max, ..
                            }) => (control.model.display_value(value, min, max), min, max),
                            _ => (0, 0, 0),
                        }
                    }
                    _ => (0, 0, 0),
                };
                let (lo, hi) = normalize_range(min, max);
                let fraction = fraction_from_value(display, lo, hi);
                let knob_size = px(16.);
                let knob_inset = knob_size * 0.5;
                let track_left = bounds.left() + knob_inset;
                let track_width = (bounds.size.width - knob_size).max(px(0.));
                let track_height = px(6.);
                let track_y = bounds.top() + (bounds.size.height - track_height) * 0.5;
                let track_bounds =
                    Bounds::new(point(track_left, track_y), size(track_width, track_height));
                window.paint_quad(quad(
                    track_bounds,
                    gpui::Corners::all(px(3.)),
                    rgb(TRACK),
                    gpui::Edges::all(px(0.)),
                    gpui::transparent_black(),
                    gpui::BorderStyle::default(),
                ));
                let fill_width = track_width * fraction;
                if fill_width > px(0.) {
                    let fill_bounds =
                        Bounds::new(track_bounds.origin, size(fill_width, track_height));
                    window.paint_quad(quad(
                        fill_bounds,
                        gpui::Corners::all(px(3.)),
                        rgb(ACCENT),
                        gpui::Edges::all(px(0.)),
                        gpui::transparent_black(),
                        gpui::BorderStyle::default(),
                    ));
                }
                if audio && hi > 100 {
                    // Mark unity gain and color just the amplified part of the fill.
                    let unity = track_width * fraction_from_value(100, lo, hi);
                    let split = track_left + unity;
                    if fill_width > unity {
                        window.paint_quad(quad(
                            Bounds::new(
                                point(split, track_y),
                                size(fill_width - unity, track_height),
                            ),
                            gpui::Corners::all(px(0.)),
                            rgb(BOOST),
                            gpui::Edges::all(px(0.)),
                            gpui::transparent_black(),
                            gpui::BorderStyle::default(),
                        ));
                    }
                    window.paint_quad(quad(
                        Bounds::new(
                            point(split - px(1.), track_y - px(3.)),
                            size(px(2.), track_height + px(6.)),
                        ),
                        gpui::Corners::all(px(1.)),
                        rgb(TEXT),
                        gpui::Edges::all(px(0.)),
                        gpui::transparent_black(),
                        gpui::BorderStyle::default(),
                    ));
                }
                let knob_x = track_left + track_width * fraction;
                let knob_bounds = Bounds::new(
                    point(
                        knob_x - knob_inset,
                        bounds.top() + (bounds.size.height - knob_size) * 0.5,
                    ),
                    size(knob_size, knob_size),
                );
                window.paint_quad(quad(
                    knob_bounds,
                    gpui::Corners::all(px(8.)),
                    rgb(TEXT),
                    gpui::Edges::all(px(0.)),
                    gpui::transparent_black(),
                    gpui::BorderStyle::default(),
                ));

                // Keep track bounds in logical pixels for drag mapping.
                let left = f32::from(track_left);
                let width = f32::from(track_width);

                {
                    let entity = slider_entity.clone();
                    let identity = canvas_identity.clone();
                    let handle = wrapper_handle.clone();
                    let down_hitbox = hitbox.clone();
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                        if !phase.bubble() || event.button != MouseButton::Left {
                            return;
                        }
                        if !down_hitbox.is_hovered_at(event.position, window)
                            || !clipped_bounds_contains(
                                down_hitbox.bounds,
                                down_hitbox.content_mask.bounds,
                                event.position,
                            )
                        {
                            return;
                        }
                        let x = f32::from(event.position.x);
                        let value = value_from_x(x, left, width, min, max);
                        window.focus(&handle, cx);
                        entity.update(cx, |this, cx| {
                            this.slider_begin_drag(row_ix, &identity, value, x, window, cx);
                        });
                    });
                }
                {
                    let entity = slider_entity.clone();
                    let identity = canvas_identity.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if !phase.bubble() || !event.dragging() {
                            return;
                        }
                        let x = f32::from(event.position.x);
                        let value = value_from_x(x, left, width, min, max);
                        entity.update(cx, |this, cx| {
                            if !this.slider_is_active(row_ix, &identity) {
                                return;
                            }
                            this.slider_drag_to(row_ix, &identity, value, x, window, cx);
                        });
                    });
                }
                {
                    let entity = slider_entity.clone();
                    let identity = canvas_identity.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                        if !phase.bubble() || event.button != MouseButton::Left {
                            return;
                        }
                        if !entity.read(cx).slider_is_active(row_ix, &identity) {
                            return;
                        }
                        let now = Instant::now();
                        let x = f32::from(event.position.x);
                        let value = value_from_x(x, left, width, min, max);
                        let release = entity.update(cx, |this, cx| {
                            this.slider_finish_drag_at(row_ix, &identity, value, now, cx)
                        });
                        if let Some(release) = release {
                            entity.update(cx, |this, cx| {
                                this.dispatch_slider_release(
                                    row_ix, &identity, release, x, window, cx,
                                );
                            });
                        }
                    });
                }
            },
        )
        .h(px(24.))
        .w_full();

        div()
            .id(("panel-slider", row_ix))
            .track_focus(&focus_handle)
            .tab_stop(true)
            .role(Role::Slider)
            .aria_label(SharedString::from(label.clone()))
            .aria_value(SharedString::from(value_text.clone()))
            .aria_numeric_value(display as f64)
            .aria_min_numeric_value(lo as f64)
            .aria_max_numeric_value(hi as f64)
            .aria_orientation(gpui::Orientation::Horizontal)
            .on_key_down(key_listener)
            .flex()
            .flex_col()
            .gap(px(4.))
            .h(px(SLIDER_HEIGHT))
            .w_full()
            .border_1()
            .border_color(rgb(BACKGROUND))
            .rounded(px(8.))
            .focus(|style| style.border_color(rgb(ACCENT)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .h(px(20.))
                    .w_full()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(TEXT))
                            .child(label),
                    )
                    .child(
                        div()
                            .text_color(rgb(if audio && reading > 100 { BOOST } else { MUTED }))
                            .text_size(px(13.))
                            .child(value_text),
                    ),
            )
            .child(canvas)
            .into_any_element()
    }

    fn render_cpu_grid(&self, row_ix: usize, cells: &[(usize, Option<u32>)]) -> AnyElement {
        if cells.is_empty() {
            return div()
                .id(("panel-cpu-empty", row_ix))
                .role(Role::Status)
                .aria_label("Measuring per-core CPU load")
                .w_full()
                .text_size(px(BODY_FONT_SIZE))
                .line_height(px(TEXT_LINE_HEIGHT))
                .text_color(rgb(MUTED))
                .child("Measuring per-core CPU load\u{2026}")
                .into_any_element();
        }
        let mut grid = div()
            .id(("panel-cpu-grid", row_ix))
            .role(Role::List)
            .aria_label("Per-core CPU usage")
            .grid()
            .grid_cols(2)
            .gap(px(CPU_GRID_GAP))
            .w_full();
        for &(core, usage) in cells {
            let percent = usage.map(|value| value.min(100));
            let label = percent.map_or_else(|| "Loading…".to_owned(), |n| format!("{n}%"));
            let bar = div()
                .h(px(6.))
                .w_full()
                .rounded(px(3.))
                .bg(rgb(TRACK))
                .overflow_hidden()
                .when_some(percent, |track, n| {
                    track.child(
                        div()
                            .h(px(6.))
                            .w(relative(n as f32 / 100.0))
                            .rounded(px(3.))
                            .bg(rgb(ACCENT)),
                    )
                });
            grid = grid.child(
                div()
                    .id(format!("panel-cpu-core-{row_ix}-{core}"))
                    .role(Role::ListItem)
                    .aria_label(format!("Core {core}: {label}"))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(6.))
                    .w_full()
                    .h(px(CPU_CARD_HEIGHT))
                    .px(px(10.))
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .w_full()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .text_color(rgb(MUTED))
                                    .child(format!("Core {core}")),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(TEXT))
                                    .child(label),
                            ),
                    )
                    .child(bar),
            );
        }
        grid.into_any_element()
    }

    fn render_calendar(
        &self,
        row_ix: usize,
        hover_enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cal = &self.calendar;
        let mut header = div()
            .id(("calendar-header", row_ix))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .h(px(30.))
            .w_full();

        match cal.mode {
            CalendarMode::Month => {
                let prev_month = cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.calendar.prev_month();
                    cx.notify();
                });
                let next_month = cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.calendar.next_month();
                    cx.notify();
                });
                let prev_year = cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.calendar.prev_year();
                    cx.notify();
                });
                let next_year = cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.calendar.next_year();
                    cx.notify();
                });
                let toggle = cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.calendar.toggle_mode();
                    cx.notify();
                });
                header = header
                    .child(calendar_nav_button(
                        format!("cal-prev-year-{row_ix}"),
                        "«",
                        "Previous year",
                        hover_enabled,
                        prev_year,
                    ))
                    .child(calendar_nav_button(
                        format!("cal-prev-month-{row_ix}"),
                        "‹",
                        "Previous month",
                        hover_enabled,
                        prev_month,
                    ))
                    .child(calendar_center_button(
                        format!("cal-title-{row_ix}"),
                        cal.title(),
                        "Choose year",
                        hover_enabled,
                        toggle,
                    ))
                    .child(calendar_nav_button(
                        format!("cal-next-month-{row_ix}"),
                        "›",
                        "Next month",
                        hover_enabled,
                        next_month,
                    ))
                    .child(calendar_nav_button(
                        format!("cal-next-year-{row_ix}"),
                        "»",
                        "Next year",
                        hover_enabled,
                        next_year,
                    ));
            }
            CalendarMode::Year => {
                let prev_page = cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.calendar.prev_page();
                    cx.notify();
                });
                let next_page = cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.calendar.next_page();
                    cx.notify();
                });
                let toggle = cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.calendar.toggle_mode();
                    cx.notify();
                });
                header = header
                    .child(calendar_nav_button(
                        format!("cal-prev-page-{row_ix}"),
                        "‹",
                        "Previous years",
                        hover_enabled,
                        prev_page,
                    ))
                    .child(calendar_center_button(
                        format!("cal-title-{row_ix}"),
                        cal.header_label(),
                        "Back to month view",
                        hover_enabled,
                        toggle,
                    ))
                    .child(calendar_nav_button(
                        format!("cal-next-page-{row_ix}"),
                        "›",
                        "Next years",
                        hover_enabled,
                        next_page,
                    ));
            }
        }

        let body = match cal.mode {
            CalendarMode::Month => {
                let mut weekdays = div()
                    .id(("calendar-weekdays", row_ix))
                    .grid()
                    .grid_cols(7)
                    .gap(px(2.))
                    .h(px(20.))
                    .w_full();
                for name in WEEKDAYS {
                    weekdays = weekdays.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(12.))
                            .text_color(rgb(MUTED))
                            .child(name),
                    );
                }
                let mut grid = div()
                    .id(("calendar-grid", row_ix))
                    .grid()
                    .grid_cols(7)
                    .gap(px(2.))
                    .w_full();
                for date in cal.month_cells() {
                    let is_today = date == cal.today;
                    let is_selected = date == cal.selected;
                    let in_month = date.year() == cal.year && date.month() == cal.month;
                    let label = format_full_date(date);
                    let click = cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        this.calendar.select_date(date);
                        cx.notify();
                    });
                    let cell = div()
                        .id(format!(
                            "calendar-day-{row_ix}-{}-{:02}-{:02}",
                            date.year(),
                            date.month(),
                            date.day()
                        ))
                        .role(Role::Button)
                        .aria_label(SharedString::from(label))
                        .aria_selected(is_selected)
                        .focusable()
                        .tab_stop(true)
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(px(28.))
                        .w_full()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(rgb(SURFACE))
                        .text_size(px(13.))
                        .cursor_pointer()
                        .when(in_month, |el| el.text_color(rgb(TEXT)))
                        .when(!in_month, |el| el.text_color(rgb(DISABLED)))
                        .when(is_selected, |el| {
                            el.bg(rgb(ACCENT))
                                .text_color(rgb(ACCENT_TEXT))
                                .font_weight(gpui::FontWeight::BOLD)
                        })
                        .when(is_today && !is_selected, |el| el.border_color(rgb(ACCENT)))
                        .when(hover_enabled && !is_selected, |el| {
                            el.hover(|style| style.bg(rgb(BUTTON_HOVER)))
                        })
                        .focus(|style| style.border_color(rgb(ACCENT)))
                        .on_click(click)
                        .child(date.day().to_string());
                    grid = grid.child(cell);
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .w_full()
                    .child(weekdays)
                    .child(grid)
            }
            CalendarMode::Year => {
                let mut grid = div()
                    .id(("calendar-year-grid", row_ix))
                    .grid()
                    .grid_cols(3)
                    .gap(px(6.))
                    .h(px(178.))
                    .w_full();
                for year in cal.year_cells() {
                    if let Some(year) = year {
                        let is_current = year == cal.year;
                        let click = cx.listener(move |this, _: &ClickEvent, _window, cx| {
                            this.calendar.select_year(year);
                            cx.notify();
                        });
                        grid = grid.child(
                            div()
                                .id(format!("calendar-year-{row_ix}-{year}"))
                                .role(Role::Button)
                                .aria_label(format!("Year {}", year))
                                .aria_selected(is_current)
                                .focusable()
                                .tab_stop(true)
                                .flex()
                                .items_center()
                                .justify_center()
                                .h(px(40.))
                                .w_full()
                                .rounded(px(7.))
                                .border_1()
                                .border_color(rgb(SURFACE))
                                .bg(if is_current {
                                    rgb(ACCENT)
                                } else {
                                    rgb(BUTTON_BG)
                                })
                                .text_color(if is_current {
                                    rgb(ACCENT_TEXT)
                                } else {
                                    rgb(TEXT)
                                })
                                .cursor_pointer()
                                .when(hover_enabled && !is_current, |el| {
                                    el.hover(|style| style.bg(rgb(BUTTON_HOVER)))
                                })
                                .focus(|style| style.border_color(rgb(ACCENT)))
                                .on_click(click)
                                .child(year.to_string()),
                        );
                    } else {
                        grid = grid.child(div().h(px(40.)).w_full());
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .w_full()
                    .child(div().h(px(20.)).w_full())
                    .child(grid)
            }
        };

        let today_listener = cx.listener(|this, _: &ClickEvent, _window, cx| {
            this.calendar.today_button();
            cx.notify();
        });

        let footer = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .mt(px(6.))
            .h(px(30.))
            .w_full()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(rgb(MUTED))
                    .child(cal.selected_label()),
            )
            .child(
                calendar_nav_button(
                    format!("calendar-today-{row_ix}"),
                    "Today",
                    "Today",
                    hover_enabled,
                    today_listener,
                )
                .w(px(64.)),
            );

        div()
            .id(("panel-calendar", row_ix))
            .role(Role::Grid)
            .aria_label("Calendar")
            .flex()
            .flex_col()
            .h(px(CALENDAR_HEIGHT))
            .w_full()
            .p(px(CALENDAR_PADDING))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded(px(10.))
            .child(header)
            .child(div().mt(px(6.)).w_full().child(body))
            .child(div().flex_1())
            .child(footer)
            .into_any_element()
    }
}

impl Focusable for Popup {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Popup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.restore_menu_focus {
            self.restore_menu_focus = false;
            window.focus(&self.focus_handle, cx);
        }
        let hover_enabled = window.is_window_hovered();
        let panel = self.panel.clone();
        if is_window_menu_key(&self.key) {
            return self.render_window_menu(&panel, hover_enabled, cx);
        }
        if is_tray_menu_key(&self.key) {
            return self.render_tray_menu(&panel, hover_enabled, cx);
        }
        let header = self.render_header(hover_enabled, cx);
        let mut children: Vec<AnyElement> = Vec::new();
        let mut occurrences: BTreeMap<u64, usize> = BTreeMap::new();

        for (ix, row) in panel.rows.iter().enumerate() {
            match row {
                Row::Heading(text) => {
                    children.push(
                        div()
                            .id(("panel-heading", ix))
                            .role(Role::Heading)
                            .aria_level(2)
                            .aria_label(SharedString::from(text.clone()))
                            .w_full()
                            .whitespace_normal()
                            .text_size(px(TITLE_FONT_SIZE))
                            .line_height(px(HEADING_LINE_HEIGHT))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(TEXT))
                            .child(text.clone())
                            .into_any_element(),
                    );
                }
                Row::Text(text) => {
                    children.push(
                        div()
                            .id(("panel-text", ix))
                            .role(Role::Paragraph)
                            .aria_label(SharedString::from(text.clone()))
                            .w_full()
                            .whitespace_normal()
                            .text_size(px(BODY_FONT_SIZE))
                            .line_height(px(TEXT_LINE_HEIGHT))
                            .text_color(rgb(TEXT))
                            .child(text.clone())
                            .into_any_element(),
                    );
                }
                Row::Buttons(items) => {
                    if items.is_empty() {
                        continue;
                    }
                    let limit_row = is_output_limit_row(items);
                    if limit_row || is_profile_row(items) {
                        let button_width = if limit_row {
                            72.0
                        } else {
                            profile_row_tile_width()
                        };
                        let mut row_el = div()
                            .id(("panel-choices", ix))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(BUTTON_GAP))
                            .w_full()
                            .when(limit_row, |row| {
                                row.child(
                                    div().flex_1().text_color(rgb(MUTED)).child("Output limit"),
                                )
                            });
                        for item in items {
                            let identity = button_identity(self.buttons_generation, item);
                            let occurrence = *occurrences.entry(identity.action_hash).or_insert(0);
                            occurrences.insert(identity.action_hash, occurrence + 1);
                            row_el = row_el.child(self.render_button(
                                item,
                                ButtonPresentation {
                                    span: ButtonSpan::Fixed(button_width),
                                    tall: false,
                                    inline_detail: false,
                                    vertical: !limit_row,
                                    identity,
                                    occurrence,
                                    hover_enabled,
                                },
                                cx,
                            ));
                        }
                        children.push(row_el.into_any_element());
                        continue;
                    }
                    if is_brightness_stepper(items) {
                        let mut row_el = div()
                            .id(("panel-brightness-stepper", ix))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(BUTTON_GAP))
                            .w_full();
                        for item in items {
                            let identity = button_identity(self.buttons_generation, item);
                            let occurrence = *occurrences.entry(identity.action_hash).or_insert(0);
                            occurrences.insert(identity.action_hash, occurrence + 1);
                            let (span, inline_detail) = if item.id == "link-brightness" {
                                (ButtonSpan::Flex, true)
                            } else {
                                (ButtonSpan::Fixed(40.0), false)
                            };
                            row_el = row_el.child(self.render_button(
                                item,
                                ButtonPresentation {
                                    span,
                                    tall: false,
                                    inline_detail,
                                    vertical: false,
                                    identity,
                                    occurrence,
                                    hover_enabled,
                                },
                                cx,
                            ));
                        }
                        children.push(row_el.into_any_element());
                        continue;
                    }
                    let tall = is_tile_row(items);
                    let columns = button_columns(items.len());
                    let mut row_el = div()
                        .id(("panel-buttons", ix))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(BUTTON_GAP))
                        .w_full();
                    for item in items {
                        let identity = button_identity(self.buttons_generation, item);
                        let occurrence = *occurrences.entry(identity.action_hash).or_insert(0);
                        occurrences.insert(identity.action_hash, occurrence + 1);
                        let span = if columns <= 1 {
                            ButtonSpan::Full
                        } else {
                            ButtonSpan::Half
                        };
                        row_el = row_el.child(self.render_button(
                            item,
                            ButtonPresentation {
                                span,
                                tall,
                                inline_detail: false,
                                vertical: false,
                                identity,
                                occurrence,
                                hover_enabled,
                            },
                            cx,
                        ));
                    }
                    children.push(row_el.into_any_element());
                }
                Row::NetworkLink {
                    button,
                    wifi,
                    mobile,
                } => {
                    let identity = button_identity(self.buttons_generation, button);
                    let mut tile = self.render_button(
                        button,
                        ButtonPresentation {
                            span: ButtonSpan::Full,
                            tall: true,
                            inline_detail: false,
                            vertical: false,
                            identity,
                            occurrence: 0,
                            hover_enabled,
                        },
                        cx,
                    );
                    for (label, state) in [("Wi-Fi", *wifi), ("Mobile", *mobile)] {
                        tile = tile.child(
                            div()
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .gap(px(5.))
                                .text_size(px(12.))
                                .child(label)
                                .child(indicator_element(state)),
                        );
                    }
                    children.push(tile.into_any_element());
                }
                Row::CpuGrid(cells) => {
                    children.push(self.render_cpu_grid(ix, cells));
                }
                Row::Slider { .. } => {
                    children.push(self.render_slider(ix, row, cx));
                }
                Row::Password { .. } => {
                    if let Some((_, entity)) = self.passwords.get(&ix) {
                        children.push(entity.clone().into_any_element());
                    }
                }
                Row::Separator => {
                    children.push(
                        div()
                            .id(("panel-separator", ix))
                            .role(Role::Splitter)
                            .h(px(SEPARATOR_HEIGHT))
                            .w_full()
                            .bg(rgb(BORDER))
                            .into_any_element(),
                    );
                }
                Row::Calendar => {
                    children.push(self.render_calendar(ix, hover_enabled, cx));
                }
            }
        }

        let has_rows = !children.is_empty();
        let root_label = if panel.title.is_empty() && self.key == "main" {
            "Quick Settings".to_string()
        } else {
            panel.title.clone()
        };

        div()
            .id("popup-root")
            .key_context(POPUP_KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .tab_stop(false)
            .role(Role::Dialog)
            .aria_label(SharedString::from(root_label))
            .on_key_down(cx.listener(Self::on_key_down))
            .w(px(WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .p(px(PADDING))
            .bg(rgb(BACKGROUND))
            .text_color(rgb(TEXT))
            .font_family("Noto Sans")
            .text_size(px(BODY_FONT_SIZE))
            .line_height(px(TEXT_LINE_HEIGHT))
            .child(header)
            .when(has_rows, |el| {
                el.child(
                    div()
                        .id("panel-scroll")
                        .flex_1()
                        .min_h_0()
                        .mt(px(HEADER_GAP))
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll_handle)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(ROW_GAP))
                                .w_full()
                                .children(children),
                        ),
                )
            })
            .into_any_element()
    }
}

struct TooltipView {
    text: SharedString,
}

impl Render for TooltipView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if !window.is_window_hovered() {
            return div().size(px(0.)).into_any_element();
        }
        div()
            .px(px(8.))
            .py(px(4.))
            .bg(rgb(0x10151c))
            .text_color(rgb(TEXT))
            .text_size(px(12.))
            .line_height(px(16.))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded(px(6.))
            .whitespace_normal()
            .child(self.text.clone())
            .into_any_element()
    }
}

fn header_icon_button(
    id: &'static str,
    aria_label: &'static str,
    hover_enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(aria_label)
        .focusable()
        .tab_stop(true)
        .flex()
        .items_center()
        .justify_center()
        .size(px(28.))
        .rounded(px(7.))
        .bg(rgb(BUTTON_BG))
        .text_color(rgb(TEXT))
        .border_1()
        .border_color(rgb(BUTTON_BG))
        .cursor_pointer()
        .when(hover_enabled, |el| {
            el.hover(|style| style.bg(rgb(BUTTON_HOVER)).border_color(rgb(ACCENT)))
        })
        .focus(|style| style.border_color(rgb(ACCENT)))
        .on_click(on_click)
}

fn calendar_nav_button(
    id: String,
    glyph: &'static str,
    aria_label: &'static str,
    hover_enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(aria_label)
        .focusable()
        .tab_stop(true)
        .flex()
        .items_center()
        .justify_center()
        .h(px(28.))
        .min_w(px(28.))
        .px(px(4.))
        .rounded(px(7.))
        .bg(rgb(BUTTON_BG))
        .text_color(rgb(TEXT))
        .border_1()
        .border_color(rgb(BUTTON_BG))
        .cursor_pointer()
        .when(hover_enabled, |el| {
            el.hover(|style| style.bg(rgb(BUTTON_HOVER)).border_color(rgb(ACCENT)))
        })
        .focus(|style| style.border_color(rgb(ACCENT)))
        .on_click(on_click)
        .child(glyph)
}

fn calendar_center_button(
    id: String,
    text: String,
    aria_label: &'static str,
    hover_enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(SharedString::from(format!("{}: {}", aria_label, text)))
        .focusable()
        .tab_stop(true)
        .flex()
        .items_center()
        .justify_center()
        .flex_1()
        .min_w_0()
        .h(px(28.))
        .px(px(6.))
        .rounded(px(7.))
        .bg(rgb(SURFACE))
        .text_color(rgb(TEXT))
        .font_weight(gpui::FontWeight::BOLD)
        .border_1()
        .border_color(rgb(SURFACE))
        .cursor_pointer()
        .when(hover_enabled, |el| {
            el.hover(|style| style.bg(rgb(BUTTON_HOVER)).border_color(rgb(ACCENT)))
        })
        .focus(|style| style.border_color(rgb(ACCENT)))
        .on_click(on_click)
        .child(div().truncate().child(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> Command {
        Command::new(Service::Desktop, "set", "thing")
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
    fn width_is_380_logical_pixels() {
        assert_eq!(WIDTH, 380.0);
    }

    #[test]
    fn height_of_empty_panel_is_padding_plus_header() {
        let panel = Panel {
            title: "Empty".into(),
            radio: None,
            rows: vec![],
        };
        assert_eq!(natural_height(&panel), 2.0 * PADDING + HEADER_HEIGHT);
        assert_eq!(height(&panel, 1000.0), 60.0);
    }

    #[test]
    fn height_caps_to_max_and_never_negative() {
        let panel = Panel {
            title: "T".into(),
            radio: None,
            rows: vec![Row::Heading("Heading".into()), Row::Text("Body".into())],
        };
        let natural = natural_height(&panel);
        assert!(natural > 60.0);
        assert_eq!(height(&panel, 1000.0), natural);
        assert_eq!(height(&panel, natural - 5.0), natural - 5.0);
        assert_eq!(height(&panel, 0.0), 0.0);
        assert_eq!(height(&panel, -20.0), 0.0);
    }

    #[test]
    fn height_grows_with_rows_and_wrapping_text() {
        let short = Panel {
            title: "T".into(),
            radio: None,
            rows: vec![Row::Text("short".into())],
        };
        let long = Panel {
            title: "T".into(),
            radio: None,
            rows: vec![Row::Text("word ".repeat(120).trim().to_string())],
        };
        assert!(natural_height(&long) > natural_height(&short));

        let two_rows = Panel {
            title: "T".into(),
            radio: None,
            rows: vec![Row::Text("a".into()), Row::Text("b".into())],
        };
        let one_row = Panel {
            title: "T".into(),
            radio: None,
            rows: vec![Row::Text("a".into())],
        };
        assert_eq!(
            natural_height(&two_rows) - natural_height(&one_row),
            TEXT_LINE_HEIGHT + ROW_GAP
        );
        assert_eq!(wrapped_line_count("a\nb\nc", CONTENT_WIDTH, 14.0), 3);
    }

    #[test]
    fn button_row_height_uses_two_column_grid() {
        assert_eq!(buttons_row_height(0), 0.0);
        assert_eq!(buttons_row_height(1), BUTTON_HEIGHT);
        assert_eq!(buttons_row_height(2), BUTTON_HEIGHT);
        assert_eq!(buttons_row_height(3), 2.0 * BUTTON_HEIGHT + BUTTON_GAP);
        assert_eq!(buttons_row_height(4), 2.0 * BUTTON_HEIGHT + BUTTON_GAP);
        assert_eq!(
            buttons_row_height(5),
            3.0 * BUTTON_HEIGHT + 2.0 * BUTTON_GAP
        );
        assert_eq!(button_columns(0), 1);
        assert_eq!(button_columns(1), 1);
        assert_eq!(button_columns(2), 2);
        assert_eq!(button_columns(7), 2);
    }

    #[test]
    fn height_accounts_for_all_row_types() {
        let panel = Panel {
            title: "All".into(),
            radio: Some(true),
            rows: vec![
                Row::Heading("Head".into()),
                Row::Text("Text".into()),
                Row::Buttons(vec![
                    item("a", "A", Action::Send(command())),
                    item("b", "B", Action::Close),
                    item("c", "C", Action::Close),
                ]),
                Row::Slider {
                    label: "Volume".into(),
                    value: 50,
                    min: 0,
                    max: 100,
                    command: command(),
                },
                Row::Password {
                    label: "Password".into(),
                    submit: command(),
                },
                Row::Separator,
                Row::Calendar,
            ],
        };
        let expected = 2.0 * PADDING
            + HEADER_HEIGHT
            + HEADER_GAP
            + HEADING_LINE_HEIGHT
            + TEXT_LINE_HEIGHT
            + (1.0 * BUTTON_HEIGHT) // 3 items -> 2 rows
            + BUTTON_HEIGHT
            + BUTTON_GAP
            + SLIDER_HEIGHT
            + PASSWORD_HEIGHT
            + SEPARATOR_HEIGHT
            + CALENDAR_HEIGHT
            + 6.0 * ROW_GAP;
        assert_eq!(natural_height(&panel), expected);
        assert_eq!(height(&panel, 400.0), expected.min(400.0));
    }

    #[test]
    fn empty_buttons_row_does_not_add_height() {
        let with_empty = Panel {
            title: "T".into(),
            radio: None,
            rows: vec![Row::Text("x".into()), Row::Buttons(vec![])],
        };
        let without = Panel {
            title: "T".into(),
            radio: None,
            rows: vec![Row::Text("x".into())],
        };
        assert_eq!(natural_height(&with_empty), natural_height(&without));
    }

    #[test]
    fn disabled_items_have_no_actions() {
        let mut disabled = item("d", "Disabled", Action::None);
        disabled.right = Action::Panel("x".into());
        disabled.middle = Action::Close;
        disabled.up = Action::Close;
        disabled.down = Action::Close;
        assert!(!item_enabled(&disabled));
        assert!(item_primary_action(&disabled, PointerButton::Left).is_none());
        assert!(item_primary_action(&disabled, PointerButton::Right).is_none());
        assert!(item_primary_action(&disabled, PointerButton::Middle).is_none());
        assert!(item_scroll_action(&disabled, 5.0).is_none());
        assert!(item_scroll_action(&disabled, -5.0).is_none());
    }

    #[test]
    fn enabled_items_select_actions_by_gesture() {
        let left = Action::Send(command());
        let right = Action::Panel("right".into());
        let middle = Action::Close;
        let up = Action::Inhibit;
        let down = Action::Panel("down".into());
        let mut enabled = item("e", "Enabled", left.clone());
        enabled.right = right.clone();
        enabled.middle = middle.clone();
        enabled.up = up.clone();
        enabled.down = down.clone();
        assert!(item_enabled(&enabled));
        assert!(item_primary_action(&enabled, PointerButton::Left) == Some(left));
        assert!(item_primary_action(&enabled, PointerButton::Right) == Some(right));
        assert!(item_primary_action(&enabled, PointerButton::Middle) == Some(middle));
        assert!(item_scroll_action(&enabled, 1.0) == Some(up));
        assert!(item_scroll_action(&enabled, -1.0) == Some(down));
        assert!(item_scroll_action(&enabled, 0.0).is_none());

        // Missing optional gestures yield None rather than a no-op dispatch.
        let only_left = item("l", "Left", Action::Close);
        assert!(item_primary_action(&only_left, PointerButton::Right).is_none());
        assert!(item_primary_action(&only_left, PointerButton::Middle).is_none());
        assert!(item_scroll_action(&only_left, 1.0).is_none());
    }

    #[test]
    fn scroll_delta_conversion() {
        assert_eq!(
            scroll_delta_y(&ScrollDelta::Pixels(gpui::point(px(0.), px(-30.)))),
            -30.0
        );
        assert_eq!(
            scroll_delta_y(&ScrollDelta::Lines(gpui::point(0.0, 2.0))),
            40.0
        );
    }

    #[test]
    fn navigation_and_close_clear_sensitive_input() {
        assert!(action_clears_sensitive("wifi", &Action::Close));
        assert!(action_clears_sensitive(
            "wifi",
            &Action::Panel("main".into())
        ));
        assert!(action_clears_sensitive(
            "wifi",
            &Action::Panel("bluetooth".into())
        ));
        assert!(!action_clears_sensitive(
            "main",
            &Action::Panel("main".into())
        ));
        assert!(action_clears_sensitive(
            "main",
            &Action::Panel("wifi".into())
        ));
        assert!(!action_clears_sensitive("wifi", &Action::Send(command())));
        assert!(!action_clears_sensitive("wifi", &Action::Inhibit));
        assert!(action_clears_sensitive(
            "wifi",
            &Action::Open("settings".into(), command())
        ));
    }

    #[test]
    fn navigation_away_resets_transient_controls() {
        assert!(action_navigates_away("wifi", &Action::Close));
        assert!(action_navigates_away("wifi", &Action::Panel("main".into())));
        assert!(!action_navigates_away(
            "wifi",
            &Action::Panel("wifi".into())
        ));
        assert!(!action_navigates_away("wifi", &Action::Send(command())));
    }

    #[test]
    fn password_identity_detects_label_command_and_value_changes() {
        let base = Command::new(Service::Network, "connect", "wlan0");
        let a = password_row_identity("Password", &base);
        assert_eq!(a, password_row_identity("Password", &base));
        assert_ne!(a, password_row_identity("Passphrase", &base));
        let mut changed = base.clone();
        changed.target = "wlan1".into();
        assert_ne!(a, password_row_identity("Password", &changed));
        let mut valued = base.clone();
        valued.value = 3;
        assert_ne!(a, password_row_identity("Password", &valued));
        assert_ne!(a, password_row_identity("Password", &command()));
    }

    #[test]
    fn button_identity_invalidates_stale_release_after_reorder() {
        let item_a = item(
            "device-a",
            "Office",
            Action::Send(Command::new(Service::Network, "connect", "wlan0")),
        );
        let item_b = item(
            "device-b",
            "Home",
            Action::Send(Command::new(Service::Network, "connect", "wlan1")),
        );
        let frame1 = [item_a.clone(), item_b.clone()];
        let frame2 = [item_b, item_a.clone()];
        let generation1 = 1u64;
        let generation2 = 2u64;

        let ids1: Vec<ButtonIdentity> = frame1
            .iter()
            .map(|item| button_identity(generation1, item))
            .collect();
        let ids2: Vec<ButtonIdentity> = frame2
            .iter()
            .map(|item| button_identity(generation2, item))
            .collect();

        // The same visual slot now holds a different device action.
        assert_ne!(ids1[0].action_hash, ids2[0].action_hash);
        assert_ne!(ids1[0], ids2[0]);

        // Even the same item after the reorder has a new generation, so a
        // press captured before the state update is rejected on release.
        let moved_a = button_identity(generation2, &frame1[0]);
        assert_eq!(ids1[0].action_hash, moved_a.action_hash);
        assert_ne!(ids1[0], moved_a);
        assert!(!button_activation_is_current(generation2, ids1[0]));
        assert!(!button_activation_is_current(generation2, ids1[1]));
        assert!(button_activation_is_current(generation2, ids2[0]));
        assert!(button_activation_is_current(generation2, ids2[1]));

        // Changing the semantic action with the same item id also produces a
        // distinct identity.
        let mut changed = item_a;
        changed.left = Action::Send(Command::new(Service::Network, "disconnect", "wlan0"));
        assert_ne!(
            button_identity(generation1, &frame1[0]).action_hash,
            button_identity(generation1, &changed).action_hash
        );
    }

    #[test]
    fn action_identity_includes_command_epoch() {
        let base = Command::new(Service::Desktop, "rate", "eDP-1");
        let mut reconnected = base.clone();
        reconnected.epoch = 7;
        let item_before = item("rate-eDP-1-60000", "60 Hz", Action::Send(base));
        let item_after = item("rate-eDP-1-60000", "60 Hz", Action::Send(reconnected));
        assert_ne!(
            button_identity(1, &item_before).action_hash,
            button_identity(1, &item_after).action_hash
        );
        assert_ne!(
            item_semantic_hash(&item_before),
            item_semantic_hash(&item_after)
        );
        let panel_before = Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![Row::Buttons(vec![item_before])],
        };
        let panel_after = Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![Row::Buttons(vec![item_after])],
        };
        assert_ne!(
            panel_button_layout_signature(&panel_before),
            panel_button_layout_signature(&panel_after)
        );
    }

    #[test]
    fn radio_header_shows_unknown_question_for_radio_panels() {
        for key in ["wifi", "mobile", "bluetooth"] {
            assert_eq!(
                radio_display(key, None),
                Some(RadioDisplay::Unknown),
                "panel {key} should show unknown radio state"
            );
            assert_eq!(radio_display(key, Some(true)), Some(RadioDisplay::On));
            assert_eq!(radio_display(key, Some(false)), Some(RadioDisplay::Off));
        }
        for key in ["audio", "calendar", "main", "brightness"] {
            assert_eq!(radio_display(key, None), None);
            assert_eq!(radio_display(key, Some(true)), Some(RadioDisplay::On));
        }
    }

    #[test]
    fn clipped_slider_hitbox_rejects_hidden_region_behind_header() {
        let viewport = Bounds::new(point(px(0.), px(60.)), size(px(380.), px(200.)));
        // Slider scrolled completely above the scroll viewport into the header.
        let hidden = Bounds::new(point(px(14.), px(24.)), size(px(352.), px(24.)));
        assert!(!clipped_bounds_contains(
            hidden,
            viewport,
            point(px(100.), px(30.))
        ));
        assert!(!clipped_bounds_contains(
            hidden,
            viewport,
            point(px(100.), px(70.))
        ));
        // Visible slider inside the viewport.
        let visible = Bounds::new(point(px(14.), px(80.)), size(px(352.), px(24.)));
        assert!(clipped_bounds_contains(
            visible,
            viewport,
            point(px(100.), px(90.))
        ));
        assert!(!clipped_bounds_contains(
            visible,
            viewport,
            point(px(100.), px(59.))
        ));
        // Partially clipped slider only accepts points in the visible part.
        let partial = Bounds::new(point(px(14.), px(50.)), size(px(352.), px(24.)));
        assert!(!clipped_bounds_contains(
            partial,
            viewport,
            point(px(100.), px(55.))
        ));
        assert!(clipped_bounds_contains(
            partial,
            viewport,
            point(px(100.), px(65.))
        ));
    }

    #[test]
    fn status_markers_use_filled_green_and_gray_shapes() {
        assert_eq!(StatusMarker::Enabled.color(), Some(0x63e1a2));
        assert_eq!(StatusMarker::Disabled.color(), Some(0x98a3b3));
        assert_eq!(StatusMarker::Unknown.color(), None);
        assert_ne!(STATUS_ENABLED_COLOR, STATUS_DISABLED_COLOR);

        for marker in [
            StatusMarker::Enabled,
            StatusMarker::Disabled,
            StatusMarker::Unknown,
        ] {
            let icon = status_marker_icon(marker);
            assert_eq!(decode_status_marker(&icon), Some(marker));
        }
        // Ordinary named and bitmap icons are not mistaken for state markers.
        assert!(decode_status_marker(&Icon::Name("audio-volume-high".into())).is_none());
        assert!(
            decode_status_marker(&Icon::Rgba {
                width: 1,
                height: 1,
                pixels: vec![99, 225, 162, 255].into(),
            })
            .is_none()
        );
    }

    #[test]
    fn radio_headers_map_to_filled_status_markers() {
        assert_eq!(radio_status_marker(RadioDisplay::On), StatusMarker::Enabled);
        assert_eq!(
            radio_status_marker(RadioDisplay::Off),
            StatusMarker::Disabled
        );
        assert_eq!(
            radio_status_marker(RadioDisplay::Unknown),
            StatusMarker::Unknown
        );
        assert_eq!(
            radio_status_marker(RadioDisplay::On).color(),
            Some(STATUS_ENABLED_COLOR)
        );
        assert_eq!(
            radio_status_marker(RadioDisplay::Off).color(),
            Some(STATUS_DISABLED_COLOR)
        );
        assert_eq!(radio_status_marker(RadioDisplay::Unknown).color(), None);
    }

    #[test]
    fn disabled_description_keeps_status_text() {
        let mut enabled = item("enabled", "Speakers", Action::Close);
        enabled.tooltip = "Speakers (default device)".to_string();
        assert_eq!(
            accessible_description(&enabled).as_deref(),
            Some("Speakers (default device)")
        );

        let mut disabled = item("disabled", "Microphone", Action::None);
        disabled.tooltip = "Microphone (default device, unavailable)".to_string();
        assert_eq!(
            accessible_description(&disabled).as_deref(),
            Some("Microphone (default device, unavailable). Disabled")
        );

        let bare_disabled = item("bare", "Unavailable", Action::None);
        assert_eq!(
            accessible_description(&bare_disabled).as_deref(),
            Some("Disabled")
        );
        let bare_enabled = item("bare", "Available", Action::Close);
        assert_eq!(accessible_description(&bare_enabled), None);
    }

    #[test]
    fn popup_width_and_height_scope_window_menus_only() {
        for key in ["window-0", "window-42", "window-007"] {
            assert_eq!(popup_width(key), 232.0);
        }
        for key in [
            "main",
            "audio",
            "tray-1",
            "window-",
            "window-x",
            "window-42x",
        ] {
            assert_eq!(popup_width(key), WIDTH);
        }

        let panel = Panel {
            title: "Sound".into(),
            radio: None,
            rows: vec![
                Row::Heading("Output".into()),
                Row::Text("Speakers".into()),
                Row::Buttons(vec![item("a", "A", Action::Close)]),
            ],
        };
        assert_eq!(
            popup_height("audio", &panel, 1000.0),
            height(&panel, 1000.0)
        );
        assert_eq!(popup_height("audio", &panel, 50.0), 50.0);
        assert_eq!(
            popup_height("window-", &panel, 1000.0),
            height(&panel, 1000.0)
        );
        assert_eq!(popup_width("window-42"), 232.0);

        let loading = Panel {
            title: "Loading...".into(),
            radio: None,
            rows: vec![Row::Text("Loading...".into())],
        };
        let menu_height = popup_height("window-42", &loading, 1000.0);
        assert!(menu_height > 0.0);
        assert!(menu_height < height(&loading, 1000.0));
        assert_eq!(popup_height("window-42", &loading, 20.0), 20.0);
        assert_eq!(popup_height("window-42", &loading, 0.0), 0.0);
    }

    #[test]
    fn title_only_menu_refresh_keeps_semantic_focus_and_restores_when_selected_disappears() {
        let focus_item = item(
            "window-2-focus",
            "Focus",
            Action::Send(Command::new(Service::Desktop, "focus", "2")),
        );
        let close_item = item(
            "window-2-close",
            "Close",
            Action::Send(Command::new(Service::Desktop, "close", "2")),
        );
        let panel_before = Panel {
            title: "Window 2".into(),
            radio: None,
            rows: vec![
                Row::Heading("Old title".into()),
                Row::Text("old meta".into()),
                Row::Buttons(vec![focus_item.clone(), close_item.clone()]),
            ],
        };
        let panel_after = Panel {
            title: "Window 2".into(),
            radio: None,
            rows: vec![
                Row::Heading("Renamed window title".into()),
                Row::Text("new meta".into()),
                Row::Buttons(vec![focus_item.clone(), close_item.clone()]),
            ],
        };
        let model_before = build_window_menu(&panel_before);
        let model_after = build_window_menu(&panel_after);
        let specs_before = menu_row_specs(1, &model_before);
        let specs_after = menu_row_specs(2, &model_after);
        let keys_before: Vec<MenuSemanticKey> = specs_before.iter().map(|s| s.key).collect();
        let keys_after: Vec<MenuSemanticKey> = specs_after.iter().map(|s| s.key).collect();
        assert_eq!(keys_before, keys_after);

        // Stale-click element identities still change with generation.
        assert_ne!(
            button_identity(1, &focus_item),
            button_identity(2, &focus_item)
        );

        // Down from the popup root selects the first row. A title-only refresh
        // rebinds the same stable focus handle to the semantic action.
        let selected_index =
            menu_selection_target(None, specs_before.len(), MenuArrow::Next).unwrap();
        let selected_key = keys_before[selected_index];
        let old_handles: Vec<(MenuSemanticKey, &str)> = keys_before
            .iter()
            .map(|key| (*key, "stable-handle"))
            .collect();
        let rebind = plan_menu_focus_rebind(&old_handles, &keys_after, Some(selected_key));
        assert!(!rebind.restore_to_root);
        assert_eq!(rebind.selected, Some(selected_key));
        assert_eq!(rebind.handles[0], Some("stable-handle"));
        assert_eq!(model_after.sections[0][0].item.id, focus_item.id);
        assert!(model_after.sections[0][0].item.left == focus_item.left);

        // If the selected action disappears, focus returns to the popup root.
        let panel_removed = Panel {
            title: "Window 2".into(),
            radio: None,
            rows: vec![Row::Buttons(vec![close_item])],
        };
        let model_removed = build_window_menu(&panel_removed);
        let keys_removed: Vec<MenuSemanticKey> = menu_row_specs(2, &model_removed)
            .iter()
            .map(|spec| spec.key)
            .collect();
        let removed_rebind =
            plan_menu_focus_rebind(&old_handles, &keys_removed, Some(selected_key));
        assert!(removed_rebind.restore_to_root);
        assert_eq!(removed_rebind.selected, None);
        // The remaining Close row keeps its stable handle even though focus
        // must return to the popup root because the selected Focus row vanished.
        assert_eq!(removed_rebind.handles, vec![Some("stable-handle")]);
    }

    #[test]
    fn tray_menu_sizing_and_compact_width_are_keyed() {
        for key in ["tray-menu-7", "tray-menu-7-3_4"] {
            assert_eq!(popup_width(key), 320.0);
        }
        assert_eq!(popup_width("tray-7"), WIDTH);
        assert_eq!(popup_width("window-42"), 232.0);
        let panel = Panel {
            title: "Tray".into(),
            radio: None,
            rows: vec![
                Row::Buttons(vec![item("a", "Lock", Action::Close)]),
                Row::Separator,
                Row::Buttons(vec![item("b", "Unavailable", Action::None)]),
            ],
        };
        let tray_height = popup_height("tray-menu-7", &panel, 1000.0);
        assert!(tray_height > 0.0);
        assert_eq!(popup_height("tray-menu-7", &panel, 40.0), 40.0);
        assert_eq!(
            popup_height("audio", &panel, 1000.0),
            height(&panel, 1000.0)
        );
        let empty = Panel {
            title: "Tray".into(),
            radio: None,
            rows: vec![],
        };
        assert_eq!(tray_menu_height(&empty, 1000.0), 38.0);
    }

    #[test]
    fn cpu_grid_is_compact_two_columns_and_sizes_height() {
        let empty = Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![Row::CpuGrid(Vec::new())],
        };
        assert_eq!(cpu_grid_height(&[]), TEXT_LINE_HEIGHT);
        let cells = vec![(0, Some(12)), (1, Some(34)), (2, Some(56)), (3, Some(78))];
        let grid = Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![Row::CpuGrid(cells.clone())],
        };
        let expected = 2.0 * CPU_CARD_HEIGHT + CPU_GRID_GAP;
        let loading = Panel {
            title: "Power".into(),
            rows: vec![Row::CpuGrid(
                cells.iter().map(|(id, _)| (*id, None)).collect(),
            )],
            ..Default::default()
        };
        assert_eq!(natural_height(&loading), natural_height(&grid));
        assert_eq!(cpu_grid_height(&cells), expected);
        let natural = natural_height(&grid);
        assert_eq!(
            natural,
            2.0 * PADDING + HEADER_HEIGHT + HEADER_GAP + expected
        );
        assert_eq!(height(&grid, expected), natural.min(expected));
        assert_eq!(popup_height("power", &grid, 1000.0), natural);
        assert_eq!(popup_height("power", &grid, 30.0), 30.0);
        assert!(natural_height(&empty) > 0.0);
    }

    #[test]
    fn button_layout_signature_ignores_cpu_updates_but_tracks_action_changes() {
        let profile = item("profile-balanced", "Balanced", Action::Send(command()));
        let session = item("session-lock", "Lock", Action::Close);
        let mut panel = Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![
                Row::Text("25% Discharging".into()),
                Row::Buttons(vec![profile.clone()]),
                Row::Separator,
                Row::Buttons(vec![session.clone()]),
                Row::CpuGrid(vec![(0, Some(10)), (1, Some(20))]),
            ],
        };
        let signature = panel_button_layout_signature(&panel);

        panel.rows[4] = Row::CpuGrid(vec![
            (0, Some(95)),
            (1, Some(80)),
            (2, Some(5)),
            (3, Some(30)),
        ]);
        panel.rows[0] = Row::Text("24% Discharging".into());
        if let Row::Buttons(items) = &mut panel.rows[1] {
            items[0].detail = "Active".into();
            items[0].indicator = Some(Indicator::On);
        }
        assert_eq!(panel_button_layout_signature(&panel), signature);

        let second = item("profile-performance", "Performance", Action::Close);
        if let Row::Buttons(items) = &mut panel.rows[1] {
            items.push(second);
        }
        let extended = panel_button_layout_signature(&panel);
        assert_ne!(extended, signature);
        if let Row::Buttons(items) = &mut panel.rows[1] {
            items.swap(0, 1);
        }
        assert_ne!(panel_button_layout_signature(&panel), extended);

        let baseline = Panel {
            title: "Power".into(),
            radio: None,
            rows: vec![
                Row::Text("25% Discharging".into()),
                Row::Buttons(vec![profile]),
                Row::Separator,
                Row::Buttons(vec![session]),
                Row::CpuGrid(vec![(0, Some(10)), (1, Some(20))]),
            ],
        };
        let baseline_signature = panel_button_layout_signature(&baseline);
        if let Row::Buttons(items) = &mut panel.rows[1] {
            items.truncate(1);
            items[0].left = Action::Inhibit;
        }
        assert_ne!(panel_button_layout_signature(&panel), baseline_signature);
    }

    #[test]
    fn indicator_markers_and_detail_keep_accessibility_descriptions_unique() {
        assert_eq!(indicator_marker(Indicator::On), StatusMarker::Enabled);
        assert_eq!(indicator_marker(Indicator::Off), StatusMarker::Disabled);
        assert_eq!(indicator_marker(Indicator::Unknown), StatusMarker::Unknown);
        let mut tile = item("link-wifi", "Wi-Fi", Action::Panel("wifi".into()));
        tile.detail = "Home \u{b7} 80%".into();
        tile.tooltip = "Wi-Fi \u{b7} Home \u{b7} 80% \u{b7} On".into();
        tile.indicator = Some(Indicator::On);
        let description = accessible_description(&tile).unwrap();
        assert_eq!(description.matches("Home").count(), 1);
        assert_eq!(description.matches("On").count(), 1);

        let mut radio = item("wifi-radio", "Turn Wi-Fi Off", Action::Close);
        radio.detail = "Home \u{b7} 80%".into();
        radio.tooltip = "Disable Wi-Fi".into();
        assert!(item_shows_detail(&radio));
        assert_eq!(
            accessible_description(&radio).as_deref(),
            Some("Home \u{b7} 80%. Disable Wi-Fi")
        );
        let mut button = item("plain", "Plain", Action::Close);
        button.detail = "Detail".into();
        assert!(item_shows_detail(&button));
        assert_eq!(accessible_description(&button).as_deref(), Some("Detail"));
    }

    #[test]
    fn tile_height_grows_only_for_visible_details() {
        let mut detail = item("link-wifi", "Wi-Fi", Action::Panel("wifi".into()));
        detail.detail = "Home".into();
        let tall =
            buttons_row_height_for_items(&[detail.clone(), item("other", "Other", Action::Close)]);
        assert_eq!(tall, TILE_HEIGHT);
        let compact = buttons_row_height_for_items(&[
            item("link-brightness", "Brightness", Action::Close),
            item("other", "Other", Action::Close),
        ]);
        assert_eq!(compact, BUTTON_HEIGHT);
        detail.id = "link-brightness".into();
        let brightness_row = buttons_row_height_for_items(&[
            item("brightness-down", "\u{2212}", Action::Close),
            detail,
            item("brightness-up", "+", Action::Close),
        ]);
        assert_eq!(brightness_row, BUTTON_HEIGHT);
    }

    #[test]
    fn output_limit_choices_fit_one_button_row() {
        let choices = [100, 150, 200].map(|percent| {
            item(
                &format!("output-limit-{percent}"),
                &format!("{percent}%"),
                Action::Close,
            )
        });
        assert!(is_output_limit_row(&choices));
        assert_eq!(buttons_row_height_for_items(&choices), BUTTON_HEIGHT);
        assert!(!is_output_limit_row(&choices[..2]));
        assert!(!is_profile_row(&choices));
    }

    #[test]
    fn profile_tiles_share_one_row_and_rate_labels_are_centered() {
        let profiles = vec![
            item("profile-power-saver", "Saver", Action::Close),
            item("profile-balanced", "Balanced", Action::Close),
            item("profile-performance", "Performance", Action::Close),
        ];
        assert!(is_profile_row(&profiles));
        assert_eq!(buttons_row_height_for_items(&profiles), TILE_HEIGHT);
        assert!(!is_profile_row(&[
            item("profile-balanced", "Balanced", Action::Close),
            item("session-lock", "Lock", Action::Close),
            item("other", "Other", Action::Close),
        ]));
        assert_eq!(
            profile_row_tile_width(),
            (CONTENT_WIDTH - 2.0 * BUTTON_GAP) / 3.0
        );
        assert!(is_rate_button(&item(
            "rate-eDP-1-60000",
            "60 Hz",
            Action::Close
        )));
        assert!(is_rate_button(&item(
            "rate-next-eDP-1",
            "Next",
            Action::Close
        )));
        assert!(!is_rate_button(&item("brightness-up", "+", Action::Close)));
        assert_eq!(
            buttons_row_height_for_items(&[
                item("rate-eDP-1-60000", "60 Hz", Action::Close),
                item("rate-eDP-1-120000", "120 Hz", Action::Close),
            ]),
            BUTTON_HEIGHT
        );
    }
    fn stepper_row(label: &str, verb: &str, value: i32, epoch: u64) -> Row {
        let mut command = Command::new(Service::Desktop, verb, "2");
        command.epoch = epoch;
        Row::Slider {
            label: label.into(),
            value,
            min: 5,
            max: 100,
            command,
        }
    }

    fn stepper_row_with(label: &str, value: i32, min: i32, max: i32, command: Command) -> Row {
        Row::Slider {
            label: label.into(),
            value,
            min,
            max,
            command,
        }
    }

    #[test]
    fn window_stepper_identity_ignores_value_but_tracks_epoch_target_range_and_label() {
        let width = stepper_row("Width", "width-step", 50, 7);
        let width_55 = stepper_row("Width", "width-step", 55, 7);
        assert!(is_window_menu_stepper("window-2", &width));
        assert!(!is_window_menu_stepper("audio", &width));
        let regular = Row::Slider {
            label: "Volume".into(),
            value: 50,
            min: 0,
            max: 100,
            command: Command::new(Service::Audio, "set-volume", "sink"),
        };
        assert!(!is_window_menu_stepper("window-2", &regular));

        let base = menu::window_stepper(&width, 1).unwrap();
        let changed_value = menu::window_stepper(&width_55, 1).unwrap();
        assert_eq!(
            stepper_semantic_hash(&base),
            stepper_semantic_hash(&changed_value)
        );

        let mut reconnected = Command::new(Service::Desktop, "width-step", "2");
        reconnected.epoch = 8;
        let row_epoch = stepper_row_with("Width", 50, 5, 100, reconnected);
        assert_ne!(
            stepper_semantic_hash(&base),
            stepper_semantic_hash(&menu::window_stepper(&row_epoch, 1).unwrap())
        );

        let mut other_target = Command::new(Service::Desktop, "width-step", "3");
        other_target.epoch = 7;
        let row_target = stepper_row_with("Width", 50, 5, 100, other_target);
        assert_ne!(
            stepper_semantic_hash(&base),
            stepper_semantic_hash(&menu::window_stepper(&row_target, 1).unwrap())
        );

        let mut same_command = Command::new(Service::Desktop, "width-step", "2");
        same_command.epoch = 7;
        let row_label = stepper_row_with("Height", 50, 5, 100, same_command.clone());
        let row_range = stepper_row_with("Width", 50, 10, 100, same_command);
        assert_ne!(
            stepper_semantic_hash(&base),
            stepper_semantic_hash(&menu::window_stepper(&row_label, 1).unwrap())
        );
        assert_ne!(
            stepper_semantic_hash(&base),
            stepper_semantic_hash(&menu::window_stepper(&row_range, 1).unwrap())
        );

        let panel = Panel {
            title: "Window 2".into(),
            radio: None,
            rows: vec![
                Row::Buttons(vec![item(
                    "window-2-focus",
                    "Focus",
                    Action::Send(Command::new(Service::Desktop, "focus", "2")),
                )]),
                width,
                stepper_row("Height", "height-step", 100, 7),
            ],
        };
        let mut updated = panel.clone();
        updated.rows[1] = width_55;
        assert_eq!(
            panel_button_layout_signature(&panel),
            panel_button_layout_signature(&updated)
        );
        updated.rows[1] = row_epoch;
        assert_ne!(
            panel_button_layout_signature(&panel),
            panel_button_layout_signature(&updated)
        );
    }

    #[test]
    fn stepper_semantic_selection_survives_percentage_updates() {
        let focus = item(
            "window-2-focus",
            "Focus",
            Action::Send(Command::new(Service::Desktop, "focus", "2")),
        );
        let close = item(
            "window-2-close",
            "Close",
            Action::Send(Command::new(Service::Desktop, "close", "2")),
        );
        let panel_before = Panel {
            title: "Window 2".into(),
            radio: None,
            rows: vec![
                Row::Buttons(vec![focus, close]),
                stepper_row("Width", "width-step", 50, 7),
                stepper_row("Height", "height-step", 100, 7),
            ],
        };
        let mut panel_after = panel_before.clone();
        panel_after.rows[1] = stepper_row("Width", "width-step", 55, 7);
        panel_after.rows[2] = stepper_row("Height", "height-step", 95, 7);
        let model_before = build_window_menu(&panel_before);
        let model_after = build_window_menu(&panel_after);
        assert_eq!(model_before.sections.len(), 3);
        assert_eq!(model_before.sections[1].len(), 2);
        let specs_before = menu_row_specs(1, &model_before);
        let specs_after = menu_row_specs(2, &model_after);
        let keys_before: Vec<MenuSemanticKey> = specs_before.iter().map(|spec| spec.key).collect();
        let keys_after: Vec<MenuSemanticKey> = specs_after.iter().map(|spec| spec.key).collect();
        assert_eq!(keys_before, keys_after);
        let children_before: Vec<usize> =
            specs_before.iter().map(|spec| spec.child_index).collect();
        let children_after: Vec<usize> = specs_after.iter().map(|spec| spec.child_index).collect();
        assert_eq!(children_before, children_after);
        assert_eq!(children_before, vec![0, 2, 3, 5]);
        let old_handles: Vec<(MenuSemanticKey, &str)> =
            keys_before.iter().map(|key| (*key, "handle")).collect();
        let width_key = keys_before[1];
        let rebind = plan_menu_focus_rebind(&old_handles, &keys_after, Some(width_key));
        assert!(!rebind.restore_to_root);
        assert_eq!(rebind.selected, Some(width_key));
        assert_eq!(rebind.handles[1], Some("handle"));
        assert_eq!(rebind.handles[2], Some("handle"));
        let values: Vec<i32> = model_after.sections[1]
            .iter()
            .filter_map(|entry| entry.stepper.as_ref().map(|stepper| stepper.value))
            .collect();
        assert_eq!(values, vec![55, 95]);
    }

    #[test]
    fn stepper_step_accepts_value_updates_and_rejects_stale_identity_or_generation() {
        let width = stepper_row("Width", "width-step", 50, 7);
        let row_index = 1;
        let base = menu::window_stepper(&width, row_index).unwrap();
        let hash = stepper_semantic_hash(&base);
        let action = stepper_step_action(
            3,
            3,
            Some(&width),
            row_index,
            hash,
            menu::StepperDirection::Decrease,
        )
        .unwrap();
        let Action::Send(command) = action else {
            panic!("expected a resize step command");
        };
        assert_eq!(command.value, -5);
        assert_eq!(command.epoch, 7);
        assert_eq!(command.target, "2");
        assert_eq!(command.verb, "width-step");
        assert_eq!(command.service, Service::Desktop);

        let increased = stepper_row("Width", "width-step", 55, 7);
        let action = stepper_step_action(
            3,
            3,
            Some(&increased),
            row_index,
            hash,
            menu::StepperDirection::Increase,
        )
        .unwrap();
        let Action::Send(command) = action else {
            panic!("expected a resize step command");
        };
        assert_eq!(command.value, 5);
        assert_eq!(command.epoch, 7);

        let at_min = stepper_row("Width", "width-step", 5, 7);
        assert!(
            stepper_step_action(
                3,
                3,
                Some(&at_min),
                row_index,
                hash,
                menu::StepperDirection::Decrease
            )
            .is_none()
        );
        assert!(
            stepper_step_action(
                3,
                3,
                Some(&at_min),
                row_index,
                hash,
                menu::StepperDirection::Increase
            )
            .is_some()
        );
        let at_max = stepper_row("Width", "width-step", 100, 7);
        assert!(
            stepper_step_action(
                3,
                3,
                Some(&at_max),
                row_index,
                hash,
                menu::StepperDirection::Increase
            )
            .is_none()
        );
        assert!(
            stepper_step_action(
                3,
                3,
                Some(&at_max),
                row_index,
                hash,
                menu::StepperDirection::Decrease
            )
            .is_some()
        );

        // A changed layout/button signature generation rejects the press.
        assert!(
            stepper_step_action(
                4,
                3,
                Some(&width),
                row_index,
                hash,
                menu::StepperDirection::Decrease
            )
            .is_none()
        );

        // Epoch and target changes reject even with the old generation.
        let mut reconnected = Command::new(Service::Desktop, "width-step", "2");
        reconnected.epoch = 8;
        let row_epoch = stepper_row_with("Width", 50, 5, 100, reconnected);
        assert!(
            stepper_step_action(
                3,
                3,
                Some(&row_epoch),
                row_index,
                hash,
                menu::StepperDirection::Decrease
            )
            .is_none()
        );
        let mut other_target = Command::new(Service::Desktop, "width-step", "3");
        other_target.epoch = 7;
        let row_target = stepper_row_with("Width", 50, 5, 100, other_target);
        assert!(
            stepper_step_action(
                3,
                3,
                Some(&row_target),
                row_index,
                hash,
                menu::StepperDirection::Decrease
            )
            .is_none()
        );

        // Removed or replaced rows reject stale gestures.
        assert!(
            stepper_step_action(
                3,
                3,
                None,
                row_index,
                hash,
                menu::StepperDirection::Decrease
            )
            .is_none()
        );
        let regular = Row::Slider {
            label: "Width".into(),
            value: 50,
            min: 5,
            max: 100,
            command: Command::new(Service::Audio, "set-volume", "sink"),
        };
        assert!(
            stepper_step_action(
                3,
                3,
                Some(&regular),
                row_index,
                hash,
                menu::StepperDirection::Decrease
            )
            .is_none()
        );
    }

    #[test]
    fn window_menu_sizes_compact_stepper_rows_without_changing_regular_panels() {
        let panel = Panel {
            title: "Window 2".into(),
            radio: None,
            rows: vec![
                Row::Buttons(vec![
                    item(
                        "window-2-focus",
                        "Focus",
                        Action::Send(Command::new(Service::Desktop, "focus", "2")),
                    ),
                    item(
                        "window-2-close",
                        "Close",
                        Action::Send(Command::new(Service::Desktop, "close", "2")),
                    ),
                ]),
                stepper_row("Width", "width-step", 50, 7),
                stepper_row("Height", "height-step", 100, 7),
            ],
        };
        let model = build_window_menu(&panel);
        assert_eq!(model.sections.len(), 3);
        assert_eq!(model.sections[1].len(), 2);
        let expected = menu::MENU_PADDING * 2.0
            + 4.0 * menu::MENU_ROW_HEIGHT
            + 2.0 * (menu::MENU_SEPARATOR_HEIGHT + 2.0 * menu::MENU_SEPARATOR_MARGIN);
        assert_eq!(popup_width("window-2"), 232.0);
        assert_eq!(popup_height("window-2", &panel, 1000.0), expected);
        assert_eq!(
            popup_height("audio", &panel, 1000.0),
            height(&panel, 1000.0)
        );
    }
}
