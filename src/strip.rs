//! GPUI window strip: equal-width task buttons, overflow scrolling, click and
//! drag gestures. Layout, hit testing and gesture decisions are kept free of
//! GPUI window state so they can be tested headlessly.
//!
//! # After-parity extensions and limits
//!
//! Ctrl+click multi-select and cross-output dragging are after-parity features
//! and are intentionally not wired into the current gesture set. Multi-select
//! state would need to be keyed by `(screen epoch, task id)` and invalidated on
//! reconnect/epoch change like every other transitory gesture, with group
//! moves expressed as explicit desktop commands. Cross-output drag cannot be
//! resolved inside a single strip surface: each strip only hit-tests its own
//! output-local bounds and GPUI does not provide a shared drag session across
//! layer-surface windows. Implementing it needs a shell-owned drag coordinator
//! that maps the pointer to an output and its active workspace before issuing a
//! destination command, cancelling on ambiguous targets, mixed scales or output
//! removal.
//!
//! # Link drags
//!
//! GPUI's Wayland backend reads `text/uri-list` on `wl_data_device::Enter` and
//! discards offers that yield no local file paths, including HTTPS links,
//! before emitting `FileDropEvent::Entered`. Drag `Motion` is also ignored
//! until a drag window is attached, and the Wayland data-device grab suppresses
//! ordinary pointer motion. The strip therefore cannot detect link drags from
//! independent motion events with current GPUI; supporting them needs an
//! upstream offer-active signal that does not expose the payload.

use crate::model::*;
use gpui::prelude::*;
use gpui::{
    Context, Font, Modifiers, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MouseUpEvent, Render, ScrollDelta, ScrollEvent, SharedString, Task as GpuiTask, TextRun,
    Window, canvas, div, px, rgb, rgba,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const PADDING_X: f32 = 7.0;
const ICON_SIZE: f32 = 16.0;
const ICON_GAP: f32 = 4.0;
const FONT_SIZE: f32 = 14.0;
const FONT_FAMILY: &str = "Noto Sans";

const SCROLL_CONTROL_WIDTH: f32 = 20.0;
const SPLIT_GLYPH_WIDTH: f32 = 24.0;
const SPLIT_GLYPH_MIN_BUTTON_WIDTH: f32 = 48.0;
const SPLIT_GLYPH_TOOLTIP: &str = "Click to split right · Right-click to split below";
const DROP_EDGE_FRACTION: f32 = 0.33;
const DRAG_THRESHOLD: f32 = 4.0;
const CYCLE_DELAY: Duration = Duration::from_millis(400);
const EXTERNAL_FOCUS_DELAY: Duration = Duration::from_millis(500);
const FEEDBACK_DURATION: Duration = Duration::from_millis(2500);
const WHEEL_LINE_PX: f32 = 40.0;

const BAR_BG: u32 = 0x0f1217;
const ACTIVE_BG: u32 = 0x171b22;
const HOVER_BG: u32 = 0x1c2430;
const ACCENT: u32 = 0x63e1a2;
const FOCUS_STRIPE: u32 = 0xf6c85f;
const FOCUS_STRIPE_HEIGHT: f32 = 2.0;
const GROUP_BG: u32 = 0x38485b;
const GROUP_TEXT: u32 = 0xe2eaf5;
const GROUP_HEIGHT: f32 = 14.0;
const TEXT: u32 = 0xf5f7fa;
const TEXT_DIM: u32 = 0xc8d0db;
const URGENT_TEXT: u32 = 0xff7b72;

const EPS: f32 = 0.01;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    fn intersect(&self, other: &Rect) -> Rect {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.w).min(other.x + other.w);
        let y1 = (self.y + self.h).min(other.y + other.h);
        Rect {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0.0),
            h: (y1 - y0).max(0.0),
        }
    }

    fn is_empty(&self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ButtonSlot {
    pub task_index: usize,
    pub task_id: u64,
    /// Unscrolled position inside the content area.
    pub content_x: f32,
    pub width: f32,
}

impl ButtonSlot {
    fn display_x(&self, layout: &StripLayout) -> f32 {
        layout.viewport.x + self.content_x - layout.scroll
    }

    fn display_rect(&self, layout: &StripLayout) -> Rect {
        Rect {
            x: self.display_x(layout),
            y: 0.0,
            w: self.width,
            h: layout.height,
        }
    }

    fn visible_rect(&self, layout: &StripLayout) -> Rect {
        self.display_rect(layout).intersect(&layout.viewport)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StripLayout {
    pub width: f32,
    pub height: f32,
    pub overflow: bool,
    /// Content clip rectangle in strip-local coordinates.
    pub viewport: Rect,
    pub left_control: Option<Rect>,
    pub right_control: Option<Rect>,
    pub workspace: Option<Rect>,
    pub buttons: Vec<ButtonSlot>,
    pub content_width: f32,
    pub max_scroll: f32,
    pub scroll: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Hit {
    Task {
        index: usize,
        id: u64,
        fraction: f32,
    },
    Workspace,
    ScrollLeft,
    ScrollRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DropZone {
    Before,
    After,
    Stack,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DropTarget {
    pub dest_id: u64,
    pub zone: DropZone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PressFocus {
    focused: Option<u64>,
    generation: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct PendingCycle {
    token: u64,
    task_id: u64,
    /// Maximize-only tasks still need the double-click window.
    cycle_on_timeout: bool,
    pointer_x: f32,
    epoch: u64,
}

#[derive(Clone, Debug)]
struct DragState {
    task_id: u64,
    start_local_x: f32,
    start_local_y: f32,
    active: bool,
    drop: Option<DropTarget>,
    down_modifiers: Modifiers,
    glyph_down: bool,
    double_click_down: bool,
    press_focus: PressFocus,
}

#[derive(Clone, Debug)]
struct ExternalHover {
    task_id: u64,
    token: u64,
    focused: bool,
    epoch: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct Feedback {
    token: u64,
    text: String,
    pointer_x: f32,
}

#[derive(Default)]
struct Effects {
    actions: Vec<(Action, f32)>,
    schedule_cycle: Option<(u64, Duration)>,
    schedule_external: Option<(u64, Duration)>,
    schedule_feedback: Option<(u64, Duration)>,
    cancel_cycle: bool,
    cancel_external: bool,
    cancel_feedback: bool,
    notify: bool,
}

impl Effects {
    fn action(&mut self, action: Action, pointer_x: f32) {
        if action != Action::None {
            self.actions.push((action, pointer_x));
        }
    }
}

#[derive(Default)]
struct SyncEffects {
    changed: bool,
    cancel_cycle: bool,
    cancel_external: bool,
    cancel_feedback: bool,
}

fn stamp_action(mut action: Action, epoch: u64) -> Action {
    match &mut action {
        Action::Send(command) | Action::Open(_, command) if command.service == Service::Desktop => {
            command.epoch = epoch;
        }
        _ => {}
    }
    action
}

fn distribute_widths(total: f32, count: usize) -> Vec<(f32, f32)> {
    let mut widths = Vec::with_capacity(count);
    if count == 0 || total <= 0.0 {
        for _ in 0..count {
            widths.push((0.0, 0.0));
        }
        return widths;
    }
    let mut prev = 0.0f32;
    for i in 0..count {
        let next = if i + 1 == count {
            total
        } else {
            (((i + 1) as f32) * total / count as f32).round()
        };
        widths.push((prev, (next - prev).max(0.0)));
        prev = next;
    }
    widths
}

fn estimate_text_width(text: &str) -> f32 {
    text.chars().count() as f32 * 7.5
}

pub(crate) fn workspace_width(item: &Item, min_button_width: f32) -> f32 {
    let has_icon = item.icon.is_some();
    let has_text = !item.text.is_empty();
    let icon_w = if has_icon { ICON_SIZE + ICON_GAP } else { 0.0 };
    let text_w = if has_text {
        estimate_text_width(&item.text)
    } else {
        0.0
    };
    let raw = PADDING_X * 2.0 + icon_w + text_w;
    raw.clamp(28.0_f32.min(min_button_width), 140.0)
}

pub(crate) fn compute_layout(
    width: f32,
    height: f32,
    tasks: &[Task],
    workspace: Option<&Item>,
    min_button_width: f32,
    scroll: f32,
) -> StripLayout {
    let width = width.max(0.0);
    let height = height.max(0.0);
    let min_bw = min_button_width.max(1.0);

    let mut area_width = width;
    let mut workspace_rect = None;
    if let Some(item) = workspace {
        let ws_w = workspace_width(item, min_bw).min(width);
        if ws_w > 0.0 {
            area_width = (width - ws_w).max(0.0);
            workspace_rect = Some(Rect {
                x: area_width,
                y: 0.0,
                w: ws_w,
                h: height,
            });
        }
    }

    let n = tasks.len();
    if n == 0 || area_width <= 0.0 {
        return StripLayout {
            width,
            height,
            overflow: false,
            viewport: Rect {
                x: 0.0,
                y: 0.0,
                w: area_width,
                h: height,
            },
            left_control: None,
            right_control: None,
            workspace: workspace_rect,
            buttons: Vec::new(),
            content_width: 0.0,
            max_scroll: 0.0,
            scroll: 0.0,
        };
    }

    let overflow = area_width < min_bw * n as f32;
    if !overflow {
        let pairs = distribute_widths(area_width, n);
        let buttons = tasks
            .iter()
            .enumerate()
            .zip(pairs)
            .map(
                |((task_index, task), (content_x, button_width))| ButtonSlot {
                    task_index,
                    task_id: task.id,
                    content_x,
                    width: button_width,
                },
            )
            .collect();
        return StripLayout {
            width,
            height,
            overflow: false,
            viewport: Rect {
                x: 0.0,
                y: 0.0,
                w: area_width,
                h: height,
            },
            left_control: None,
            right_control: None,
            workspace: workspace_rect,
            buttons,
            content_width: area_width,
            max_scroll: 0.0,
            scroll: 0.0,
        };
    }

    let control = SCROLL_CONTROL_WIDTH.min(area_width / 2.0).max(0.0);
    let viewport = Rect {
        x: control,
        y: 0.0,
        w: (area_width - 2.0 * control).max(0.0),
        h: height,
    };
    let content_width = min_bw * n as f32;
    let max_scroll = (content_width - viewport.w).max(0.0);
    let clamped_scroll = scroll.clamp(0.0, max_scroll);
    let buttons = tasks
        .iter()
        .enumerate()
        .map(|(task_index, task)| ButtonSlot {
            task_index,
            task_id: task.id,
            content_x: task_index as f32 * min_bw,
            width: min_bw,
        })
        .collect();
    StripLayout {
        width,
        height,
        overflow: true,
        viewport,
        left_control: (control > 0.0).then_some(Rect {
            x: 0.0,
            y: 0.0,
            w: control,
            h: height,
        }),
        right_control: (control > 0.0).then_some(Rect {
            x: area_width - control,
            y: 0.0,
            w: control,
            h: height,
        }),
        workspace: workspace_rect,
        buttons,
        content_width,
        max_scroll,
        scroll: clamped_scroll,
    }
}

pub(crate) fn hit_test(layout: &StripLayout, x: f32, y: f32) -> Option<Hit> {
    if x < 0.0 || y < 0.0 || x >= layout.width || y >= layout.height {
        return None;
    }
    if layout
        .workspace
        .as_ref()
        .is_some_and(|rect| rect.contains(x, y))
    {
        return Some(Hit::Workspace);
    }
    if layout
        .left_control
        .as_ref()
        .is_some_and(|rect| rect.contains(x, y))
    {
        return Some(Hit::ScrollLeft);
    }
    if layout
        .right_control
        .as_ref()
        .is_some_and(|rect| rect.contains(x, y))
    {
        return Some(Hit::ScrollRight);
    }
    if !layout.viewport.contains(x, y) {
        return None;
    }
    for slot in &layout.buttons {
        let display = slot.display_rect(layout);
        let visible = slot.visible_rect(layout);
        if visible.is_empty() {
            continue;
        }
        if visible.contains(x, y) {
            let fraction = if slot.width > 0.0 {
                ((x - display.x) / slot.width).clamp(0.0, 1.0)
            } else {
                0.0
            };
            return Some(Hit::Task {
                index: slot.task_index,
                id: slot.task_id,
                fraction,
            });
        }
    }
    None
}

fn drop_zone_supported(source: &Task, dest: &Task, zone: DropZone) -> bool {
    if source.floating || dest.floating {
        return false;
    }
    match zone {
        DropZone::Before | DropZone::After => source.actions.reorder && dest.actions.reorder,
        DropZone::Stack => source.actions.stack && dest.actions.stack,
    }
}

pub(crate) fn drop_target_at(
    layout: &StripLayout,
    tasks: &[Task],
    source_id: u64,
    x: f32,
    y: f32,
) -> Option<DropTarget> {
    let source = tasks.iter().find(|task| task.id == source_id)?;
    if source.floating {
        return None;
    }
    match hit_test(layout, x, y)? {
        Hit::Task { id, fraction, .. } => {
            if id == source_id {
                return None;
            }
            let dest = tasks.iter().find(|task| task.id == id)?;
            if dest.floating {
                return None;
            }
            let zone = if fraction < DROP_EDGE_FRACTION {
                DropZone::Before
            } else if fraction > 1.0 - DROP_EDGE_FRACTION {
                DropZone::After
            } else {
                DropZone::Stack
            };
            drop_zone_supported(source, dest, zone).then_some(DropTarget { dest_id: id, zone })
        }
        _ => None,
    }
}

/// Painted/clickable split glyph rectangle for a task button, clipped to the
/// button's visible bounds. Returns `None` for focused/floating buttons, when
/// no tiled focused window exists, or on tiny targets.
#[cfg(test)]
pub(crate) fn split_glyph_rect(
    layout: &StripLayout,
    tasks: &[Task],
    slot: &ButtonSlot,
) -> Option<Rect> {
    let fallback = tasks.iter().find(|task| task.focused).map(|task| task.id);
    split_glyph_rect_for(layout, tasks, fallback, slot)
}

fn split_glyph_rect_for(
    layout: &StripLayout,
    tasks: &[Task],
    focused_id: Option<u64>,
    slot: &ButtonSlot,
) -> Option<Rect> {
    let task = tasks.get(slot.task_index)?;
    let focused_id = focused_id.or_else(|| tasks.iter().find(|task| task.focused).map(|t| t.id));
    if Some(task.id) == focused_id || task.focused || task.floating {
        return None;
    }
    let focused = tasks.iter().find(|task| Some(task.id) == focused_id)?;
    if focused.floating || focused.id == task.id {
        return None;
    }
    if !split_offered(task) || !split_offered(focused) {
        return None;
    }
    if slot.width < SPLIT_GLYPH_MIN_BUTTON_WIDTH {
        return None;
    }
    let visible = slot.visible_rect(layout);
    if visible.is_empty() || visible.w < SPLIT_GLYPH_WIDTH {
        return None;
    }
    let display_right = slot.display_x(layout) + slot.width;
    let full = Rect {
        x: display_right - SPLIT_GLYPH_WIDTH,
        y: 0.0,
        w: SPLIT_GLYPH_WIDTH,
        h: layout.height,
    };
    let clipped = full.intersect(&visible);
    (!clipped.is_empty()).then_some(clipped)
}

fn split_glyph_task_at(
    layout: &StripLayout,
    tasks: &[Task],
    focused_id: Option<u64>,
    x: f32,
    y: f32,
) -> Option<u64> {
    let Hit::Task { index, id, .. } = hit_test(layout, x, y)? else {
        return None;
    };
    let slot = layout
        .buttons
        .iter()
        .find(|slot| slot.task_index == index)?;
    let glyph = split_glyph_rect_for(layout, tasks, focused_id, slot)?;
    glyph.contains(x, y).then_some(id)
}

pub(crate) fn reveal_scroll(layout: &StripLayout, focused_index: usize, scroll: f32) -> f32 {
    if !layout.overflow || layout.viewport.w <= 0.0 {
        return 0.0;
    }
    let max_scroll = layout.max_scroll;
    let clamped = scroll.clamp(0.0, max_scroll);
    let Some(focused) = layout
        .buttons
        .iter()
        .find(|slot| slot.task_index == focused_index)
    else {
        return clamped;
    };
    let vw = layout.viewport.w;
    let start = focused.content_x;
    let end = focused.content_x + focused.width;

    let visible_range = |lo_x: f32, hi_x: f32| -> Option<(f32, f32)> {
        let lo = (hi_x - vw).max(0.0);
        let hi = lo_x.min(max_scroll);
        (lo <= hi + EPS).then_some((lo, hi))
    };
    let contains = |range: Option<(f32, f32)>, s: f32| {
        range.is_some_and(|(lo, hi)| s >= lo - EPS && s <= hi + EPS)
    };

    let focus_only = visible_range(start, end);
    let left_context = focused
        .task_index
        .checked_sub(1)
        .and_then(|idx| layout.buttons.iter().find(|slot| slot.task_index == idx))
        .and_then(|prev| visible_range(prev.content_x, end));
    let right_context = layout
        .buttons
        .iter()
        .find(|slot| slot.task_index == focused.task_index + 1)
        .and_then(|next| visible_range(start, next.content_x + next.width));

    let contexts = [left_context, right_context];

    if contains(focus_only, clamped) {
        if contexts.iter().any(|range| contains(*range, clamped)) {
            return clamped;
        }
        let mut best: Option<f32> = None;
        for (lo, hi) in contexts.into_iter().flatten() {
            let candidate = clamped.clamp(lo, hi);
            if best.is_none_or(|b| (candidate - clamped).abs() < (b - clamped).abs()) {
                best = Some(candidate);
            }
        }
        return best.unwrap_or(clamped).clamp(0.0, max_scroll);
    }

    let revealing_left = start < clamped;
    let ordered = if revealing_left {
        [left_context, right_context]
    } else {
        [right_context, left_context]
    };
    if let Some((lo, hi)) = ordered.into_iter().flatten().next() {
        let candidate = if revealing_left { hi } else { lo };
        return candidate.clamp(0.0, max_scroll);
    }
    if let Some((lo, hi)) = focus_only {
        let candidate = if revealing_left { hi } else { lo };
        return candidate.clamp(lo, hi).clamp(0.0, max_scroll);
    }
    clamped
}

fn focused_task_id(screen: &Screen) -> Option<u64> {
    screen
        .global_focus
        .or_else(|| screen.tasks.iter().find(|task| task.focused).map(|t| t.id))
}

fn split_offered(task: &Task) -> bool {
    task.actions.split != SplitSupport::Unsupported
}

fn split_rejection(target: &Task, focused: &Task) -> Option<&'static str> {
    if focused.id == target.id {
        Some("Choose another window to split with")
    } else if target.floating || focused.floating {
        Some("Floating windows cannot be split")
    } else if target.actions.split == SplitSupport::Stacked
        || focused.actions.split == SplitSupport::Stacked
    {
        Some("Stacked windows cannot be split")
    } else if target.workspace != focused.workspace
        && (target.actions.split != SplitSupport::AcrossWorkspaces
            || focused.actions.split != SplitSupport::AcrossWorkspaces)
    {
        Some("Both windows must be on the same workspace")
    } else if target.actions.split == SplitSupport::Unsupported
        || focused.actions.split == SplitSupport::Unsupported
    {
        Some("Splitting is not supported")
    } else if target.actions.split == SplitSupport::Unknown
        || focused.actions.split == SplitSupport::Unknown
    {
        Some("Cannot split windows with unknown layout")
    } else {
        None
    }
}

fn wheel_scroll_delta(delta: ScrollDelta) -> f32 {
    let (dx, dy) = match delta {
        ScrollDelta::Pixels(delta) => (delta.x.as_f32(), delta.y.as_f32()),
        ScrollDelta::Lines(delta) => (delta.x * WHEEL_LINE_PX, delta.y * WHEEL_LINE_PX),
    };
    let signed = if dx.abs() > dy.abs() { dx } else { dy };
    // GPUI Linux reports wheel-up as positive and wheel-down as negative.
    // Negate so wheel-down scrolls the button strip forward.
    -signed
}

struct GroupBadge {
    text: SharedString,
    width: f32,
}

// Number groups in task order, independent of backend IDs and of which
// buttons are currently scrolled into view. A lone visible member needs no badge.
fn group_badges(tasks: &[Task]) -> HashMap<u64, GroupBadge> {
    let mut counts = HashMap::<u64, usize>::new();
    for id in tasks.iter().filter_map(|task| task.group) {
        *counts.entry(id).or_default() += 1;
    }
    let mut badges = HashMap::new();
    for task in tasks {
        let Some(id) = task.group else { continue };
        if task.in_view.is_some() || counts[&id] > 1 {
            let next = badges.len() + 1;
            badges.entry(id).or_insert_with(|| {
                let text = next.to_string();
                GroupBadge {
                    width: 8.0 + 7.0 * text.len() as f32,
                    text: text.into(),
                }
            });
        }
    }
    badges
}

impl GroupBadge {
    fn element(&self) -> gpui::Div {
        div()
            .flex_none()
            .w(px(self.width))
            .h(px(GROUP_HEIGHT))
            .rounded(px(4.0))
            .bg(rgb(GROUP_BG))
            .text_color(rgb(GROUP_TEXT))
            .text_size(px(11.))
            .line_height(px(GROUP_HEIGHT))
            .text_center()
            .child(self.text.clone())
    }
}

struct StripModel {
    screen: Screen,
    badges: HashMap<u64, GroupBadge>,
    config: Arc<Config>,
    origin_x: f32,
    origin_y: f32,
    width: f32,
    height: f32,
    scroll: f32,
    previous_focus: Option<u64>,
    previous_focus_revision: u64,
    reveal_pending: bool,
    pending_cycle: Option<PendingCycle>,
    drag: Option<DragState>,
    right_split: Option<(u64, PressFocus)>,
    external: Option<ExternalHover>,
    feedback: Option<Feedback>,
    hovered_task: Option<u64>,
    focus_generation: u64,
    #[allow(dead_code)]
    menu_original_focus: Option<u64>,
    next_token: u64,
}

impl StripModel {
    fn new(screen: Screen, config: Arc<Config>) -> Self {
        let focus = focused_task_id(&screen);
        let focus_revision = screen.focus_revision;
        let height = config.bar.height as f32;
        Self {
            badges: group_badges(&screen.tasks),
            screen,
            config,
            origin_x: 0.0,
            origin_y: 0.0,
            width: 0.0,
            height,
            scroll: 0.0,
            previous_focus: focus,
            previous_focus_revision: focus_revision,
            reveal_pending: focus.is_some(),
            pending_cycle: None,
            drag: None,
            right_split: None,
            external: None,
            feedback: None,
            hovered_task: None,
            focus_generation: 0,
            menu_original_focus: None,
            next_token: 0,
        }
    }

    fn next_token(&mut self) -> u64 {
        self.next_token = self.next_token.wrapping_add(1);
        if self.next_token == 0 {
            self.next_token = 1;
        }
        self.next_token
    }

    fn desktop(&self, verb: &str, target: impl Into<String>) -> Action {
        let mut command = Command::new(Service::Desktop, verb, target);
        command.epoch = self.screen.epoch;
        Action::Send(command)
    }

    fn stamp(&self, action: Action) -> Action {
        stamp_action(action, self.screen.epoch)
    }

    fn clear_feedback(&mut self, effects: &mut Effects) {
        if self.feedback.take().is_some() {
            effects.cancel_feedback = true;
            effects.notify = true;
        }
    }

    fn show_feedback(&mut self, text: impl Into<String>, pointer_x: f32, effects: &mut Effects) {
        let token = self.next_token();
        self.feedback = Some(Feedback {
            token,
            text: text.into(),
            pointer_x,
        });
        effects.cancel_feedback = true;
        effects.schedule_feedback = Some((token, FEEDBACK_DURATION));
        effects.notify = true;
    }

    fn fire_feedback(&mut self, token: u64) -> bool {
        if self.feedback.as_ref().is_some_and(|f| f.token == token) {
            self.feedback = None;
            true
        } else {
            false
        }
    }

    fn layout(&self) -> StripLayout {
        compute_layout(
            self.width,
            self.height,
            &self.screen.tasks,
            self.screen.workspace.as_ref(),
            self.config.bar.button_min_width as f32,
            self.scroll,
        )
    }

    fn current_focus(&self) -> Option<u64> {
        focused_task_id(&self.screen)
    }

    fn focused_index(&self) -> Option<usize> {
        let focused = self.current_focus()?;
        self.screen.tasks.iter().position(|task| task.id == focused)
    }

    fn task(&self, id: u64) -> Option<&Task> {
        self.screen.tasks.iter().find(|task| task.id == id)
    }

    fn local_coords(&self, window_x: f32, window_y: f32) -> (f32, f32) {
        (window_x - self.origin_x, window_y - self.origin_y)
    }

    #[cfg(test)]
    fn hit_at(&self, window_x: f32, window_y: f32) -> Option<Hit> {
        let layout = self.layout();
        let (x, y) = self.local_coords(window_x, window_y);
        hit_test(&layout, x, y)
    }

    fn apply_layout_state(&mut self) -> bool {
        let mut changed = false;
        let layout = self.layout();
        if (self.scroll - layout.scroll).abs() > EPS {
            self.scroll = layout.scroll;
            changed = true;
        }
        if !layout.overflow && self.scroll != 0.0 {
            self.scroll = 0.0;
            changed = true;
        }
        if self.width > 0.0 && self.reveal_pending {
            self.reveal_pending = false;
            if layout.overflow
                && let Some(index) = self.focused_index()
            {
                let revealed = reveal_scroll(&layout, index, self.scroll);
                if (revealed - self.scroll).abs() > EPS {
                    self.scroll = revealed;
                    changed = true;
                }
            }
        }
        changed
    }

    fn sync(&mut self, screen: Screen, config: Arc<Config>) -> SyncEffects {
        let mut effects = SyncEffects::default();
        let epoch_changed = self.screen.epoch != screen.epoch;
        let focus_revision_changed = self.previous_focus_revision != screen.focus_revision;
        let changed = epoch_changed || self.screen != screen || *self.config != *config;
        if self.config.bar.height != config.bar.height {
            self.height = config.bar.height as f32;
        }
        if epoch_changed {
            self.focus_generation = self.focus_generation.wrapping_add(1);
            // A reconnect starts a fresh compositor epoch. Even reused window
            // IDs may refer to different windows, so drop every in-flight
            // gesture, selection/drag preview and timer instead of trying to
            // reconcile it with the old connection.
            self.previous_focus = None;
            self.reveal_pending = false;
            self.scroll = 0.0;
            self.menu_original_focus = None;
            self.right_split = None;
            self.hovered_task = None;
            if self.pending_cycle.take().is_some() {
                effects.cancel_cycle = true;
            }
            if self.drag.take().is_some() {
                effects.changed = true;
            }
            if self.external.take().is_some() {
                effects.cancel_external = true;
            }
            if self.feedback.take().is_some() {
                effects.cancel_feedback = true;
            }
            effects.changed = true;
        }
        if changed {
            if self.drag.as_ref().is_some_and(|drag| drag.active)
                && self.screen.tasks.iter().any(|t| t.in_view.is_some())
                && self
                    .screen
                    .tasks
                    .iter()
                    .map(|t| (t.id, t.workspace))
                    .ne(screen.tasks.iter().map(|t| (t.id, t.workspace)))
            {
                // A workspace edit can replace the preview under the pointer.
                self.drag = None;
            }
            self.badges = group_badges(&screen.tasks);
        }
        self.screen = screen;
        self.config = config;
        effects.changed |= changed;
        if focus_revision_changed {
            // The compositor reported real focus transitions that coalesced
            // back to the same focused ID. Invalidate press-captured split
            // gestures, but leave manual scroll/reveal state untouched.
            self.previous_focus_revision = self.screen.focus_revision;
            self.focus_generation = self.focus_generation.wrapping_add(1);
        }

        let focus = self.current_focus();
        if focus != self.previous_focus {
            self.previous_focus = focus;
            self.reveal_pending = focus.is_some();
            self.focus_generation = self.focus_generation.wrapping_add(1);
        }

        let pending_unsupported = self.pending_cycle.as_ref().is_some_and(|pending| {
            self.task(pending.task_id).is_none_or(|task| {
                if pending.cycle_on_timeout {
                    !task.actions.cycle
                } else {
                    !task.actions.maximize
                }
            })
        });
        if pending_unsupported {
            self.pending_cycle = None;
            effects.cancel_cycle = true;
            effects.changed = true;
        }

        if self
            .right_split
            .is_some_and(|(id, _)| self.task(id).is_none())
        {
            self.right_split = None;
        }
        let drag_missing = self
            .drag
            .as_ref()
            .is_some_and(|drag| !self.screen.tasks.iter().any(|t| t.id == drag.task_id));
        if drag_missing {
            self.drag = None;
            effects.changed = true;
        }
        let drop_invalid = self
            .drag
            .as_ref()
            .and_then(|drag| drag.drop.map(|drop| (drag.task_id, drop)))
            .is_some_and(|(source_id, drop)| {
                let source = self.screen.tasks.iter().find(|t| t.id == source_id);
                let dest = self.screen.tasks.iter().find(|t| t.id == drop.dest_id);
                match (source, dest) {
                    (Some(source), Some(dest)) => !drop_zone_supported(source, dest, drop.zone),
                    _ => true,
                }
            });
        if drop_invalid {
            // Do not recompute against the shifted layout on release: the
            // previewed destination disappeared or lost the advertised
            // operation, so cancel the drag entirely.
            self.drag = None;
            effects.changed = true;
        }

        let external_missing = self
            .external
            .as_ref()
            .is_some_and(|external| !self.screen.tasks.iter().any(|t| t.id == external.task_id));
        if external_missing {
            self.external = None;
            effects.cancel_external = true;
            effects.changed = true;
        }

        let hovered_missing = self
            .hovered_task
            .is_some_and(|id| !self.screen.tasks.iter().any(|t| t.id == id));
        if hovered_missing {
            self.hovered_task = None;
            effects.changed = true;
        }

        if self.apply_layout_state() {
            effects.changed = true;
        }
        effects
    }

    fn set_bounds(&mut self, origin_x: f32, origin_y: f32, width: f32, height: f32) -> bool {
        let geometry_changed = (self.width - width).abs() > EPS
            || (self.height - height).abs() > EPS
            || (self.origin_x - origin_x).abs() > EPS
            || (self.origin_y - origin_y).abs() > EPS;
        self.origin_x = origin_x;
        self.origin_y = origin_y;
        self.width = width.max(0.0);
        self.height = height.max(0.0);
        let layout_changed = self.apply_layout_state();
        layout_changed || geometry_changed
    }

    fn mouse_down_left(
        &mut self,
        window_x: f32,
        window_y: f32,
        modifiers: Modifiers,
        click_count: usize,
    ) -> Effects {
        self.right_split = None;
        let mut effects = Effects::default();
        self.clear_feedback(&mut effects);
        let layout = self.layout();
        let (x, y) = self.local_coords(window_x, window_y);

        match hit_test(&layout, x, y) {
            Some(Hit::Workspace) => {
                let action = self
                    .screen
                    .workspace
                    .as_ref()
                    .map(|item| item.left.clone())
                    .unwrap_or(Action::None);
                let action = self.stamp(action);
                effects.action(action, window_x);
                if self.drag.take().is_some() {
                    effects.notify = true;
                }
            }
            Some(Hit::ScrollLeft) | Some(Hit::ScrollRight) => {
                let left = matches!(hit_test(&layout, x, y), Some(Hit::ScrollLeft));
                let page = layout.viewport.w.max(1.0);
                let target = if left {
                    (layout.scroll - page).max(0.0)
                } else {
                    (layout.scroll + page).min(layout.max_scroll)
                };
                if (target - self.scroll).abs() > EPS {
                    self.scroll = target;
                    self.reveal_pending = false;
                    effects.notify = true;
                }
                if self.drag.take().is_some() {
                    effects.notify = true;
                }
            }
            Some(Hit::Task { id, .. }) => {
                let _ = click_count;
                let press_focus = PressFocus {
                    focused: self.current_focus(),
                    generation: self.focus_generation,
                };
                let focused_id = press_focus.focused;
                let glyph_down =
                    split_glyph_task_at(&layout, &self.screen.tasks, focused_id, x, y) == Some(id);
                let split_intent = modifiers.shift || glyph_down;
                let matches_pending = self.pending_cycle.as_ref().is_some_and(|pending| {
                    pending.task_id == id && pending.epoch == self.screen.epoch
                });
                if matches_pending || (split_intent && self.pending_cycle.is_some()) {
                    // The second press confirms a double-click before mouse-up
                    // (or starts a split gesture); cancel the deferred width
                    // cycle even if the button is held.
                    self.pending_cycle = None;
                    effects.cancel_cycle = true;
                }
                let double_click_down = matches_pending && !modifiers.shift;
                self.drag = Some(DragState {
                    task_id: id,
                    start_local_x: x,
                    start_local_y: y,
                    active: false,
                    drop: None,
                    down_modifiers: modifiers,
                    glyph_down,
                    double_click_down,
                    press_focus,
                });
            }
            None => {
                if self.drag.take().is_some() {
                    effects.notify = true;
                }
            }
        }
        effects
    }

    fn mouse_down_aux(&mut self, window_x: f32, window_y: f32, button: MouseButton) -> Effects {
        self.right_split = None;
        let mut effects = Effects::default();
        self.clear_feedback(&mut effects);
        if self.drag.take().is_some() {
            effects.notify = true;
        }
        let layout = self.layout();
        let (x, y) = self.local_coords(window_x, window_y);
        match hit_test(&layout, x, y) {
            Some(Hit::Workspace) => {
                let action = match &self.screen.workspace {
                    Some(item) => match button {
                        MouseButton::Middle => item.middle.clone(),
                        MouseButton::Right => item.right.clone(),
                        _ => Action::None,
                    },
                    None => Action::None,
                };
                let action = self.stamp(action);
                effects.action(action, window_x);
            }
            Some(Hit::Task { id, .. }) => match button {
                MouseButton::Middle => {
                    effects.action(self.desktop("close", id.to_string()), window_x);
                }
                MouseButton::Right => {
                    let focused = self.current_focus();
                    if split_glyph_task_at(&layout, &self.screen.tasks, focused, x, y) == Some(id) {
                        self.right_split = Some((
                            id,
                            PressFocus {
                                focused,
                                generation: self.focus_generation,
                            },
                        ));
                        effects.cancel_cycle = self.pending_cycle.take().is_some();
                    } else {
                        self.menu_original_focus = focused;
                        effects.action(Action::Panel(format!("window-{id}")), window_x);
                    }
                }
                _ => {}
            },
            _ => {}
        }
        effects
    }

    fn mouse_up_right(&mut self, window_x: f32, window_y: f32) -> Effects {
        let mut effects = Effects::default();
        if let Some((id, press)) = self.right_split.take() {
            let (x, y) = self.local_coords(window_x, window_y);
            if split_glyph_task_at(&self.layout(), &self.screen.tasks, press.focused, x, y)
                == Some(id)
            {
                self.handle_task_split(id, window_x, press, "split-below", &mut effects);
            }
        }
        effects
    }

    fn mouse_move(&mut self, window_x: f32, window_y: f32, external: bool) -> Effects {
        let mut effects = Effects::default();
        let layout = self.layout();
        let (x, y) = self.local_coords(window_x, window_y);
        let hovered = match hit_test(&layout, x, y) {
            Some(Hit::Task { id, .. }) if self.task(id).is_some() => Some(id),
            _ => None,
        };
        if self.hovered_task != hovered {
            self.hovered_task = hovered;
            effects.notify = true;
        }

        if external {
            self.right_split = None;
            if self.drag.take().is_some() {
                effects.notify = true;
            }
            self.handle_external_move(window_x, window_y, &mut effects);
            return effects;
        }

        if self.drag.is_none() {
            return effects;
        }
        let drag = self.drag.as_mut().expect("checked above");
        let dx = x - drag.start_local_x;
        let dy = y - drag.start_local_y;
        if !drag.active && (dx * dx + dy * dy).sqrt() > DRAG_THRESHOLD {
            drag.active = true;
            effects.notify = true;
            if self
                .pending_cycle
                .as_ref()
                .is_some_and(|pending| pending.task_id == drag.task_id)
            {
                self.pending_cycle = None;
                effects.cancel_cycle = true;
            }
        }
        if drag.active {
            let drop = drop_target_at(&layout, &self.screen.tasks, drag.task_id, x, y);
            if drag.drop != drop {
                drag.drop = drop;
                effects.notify = true;
            }
        }
        effects
    }

    fn handle_external_move(&mut self, window_x: f32, window_y: f32, effects: &mut Effects) {
        let layout = self.layout();
        let (x, y) = self.local_coords(window_x, window_y);
        let target = match hit_test(&layout, x, y) {
            Some(Hit::Task { id, .. }) if self.task(id).is_some() => Some(id),
            _ => None,
        };
        match target {
            Some(task_id) => {
                if self.external.as_ref().map(|hover| hover.task_id) != Some(task_id) {
                    let token = self.next_token();
                    self.external = Some(ExternalHover {
                        task_id,
                        token,
                        focused: false,
                        epoch: self.screen.epoch,
                    });
                    effects.cancel_external = true;
                    effects.schedule_external = Some((token, EXTERNAL_FOCUS_DELAY));
                    effects.notify = true;
                }
            }
            None => {
                if self.external.take().is_some() {
                    effects.cancel_external = true;
                    effects.notify = true;
                }
            }
        }
    }

    fn mouse_up_left(
        &mut self,
        window_x: f32,
        window_y: f32,
        modifiers: Modifiers,
        click_count: usize,
        external: bool,
    ) -> Effects {
        let mut effects = Effects::default();
        if external {
            if self.external.take().is_some() {
                effects.cancel_external = true;
                effects.notify = true;
            }
            if self.drag.take().is_some() {
                effects.notify = true;
            }
            return effects;
        }

        let Some(drag) = self.drag.take() else {
            return effects;
        };
        effects.notify = true;
        let layout = self.layout();
        let (x, y) = self.local_coords(window_x, window_y);

        if drag.active {
            let drop = drop_target_at(&layout, &self.screen.tasks, drag.task_id, x, y);
            if let Some(target) = drop {
                let verb = match target.zone {
                    DropZone::Before => "move-before",
                    DropZone::After => "move-after",
                    DropZone::Stack => "stack",
                };
                let target_ids = format!("{},{}", drag.task_id, target.dest_id);
                effects.action(self.desktop(verb, target_ids), window_x);
            }
            return effects;
        }

        let clicked = match hit_test(&layout, x, y) {
            Some(Hit::Task { id, .. }) if id == drag.task_id => Some(id),
            _ => None,
        };
        if let Some(id) = clicked {
            let focused_id = drag.press_focus.focused;
            let glyph_up =
                split_glyph_task_at(&layout, &self.screen.tasks, focused_id, x, y) == Some(id);
            let shift = modifiers.shift || drag.down_modifiers.shift;
            if drag.glyph_down || glyph_up {
                // A glyph click must start and end inside the same glyph region;
                // mismatched down/up is cancelled instead of falling back to focus.
                if drag.glyph_down && glyph_up {
                    self.handle_task_split(
                        id,
                        window_x,
                        drag.press_focus,
                        if shift { "split" } else { "split-right" },
                        &mut effects,
                    );
                }
                return effects;
            }
            if drag.double_click_down && self.task(id).is_some_and(|task| task.actions.maximize) {
                effects.action(self.desktop("maximize", id.to_string()), window_x);
                return effects;
            }
            self.handle_task_click(
                id,
                window_x,
                shift,
                click_count,
                drag.press_focus,
                &mut effects,
            );
        }
        effects
    }

    fn handle_task_split(
        &mut self,
        id: u64,
        window_x: f32,
        press_focus: PressFocus,
        verb: &'static str,
        effects: &mut Effects,
    ) {
        let Some(task) = self.task(id).cloned() else {
            return;
        };
        if self.current_focus() != press_focus.focused
            || self.focus_generation != press_focus.generation
        {
            self.show_feedback("Focus changed before split", window_x, effects);
            return;
        }
        let Some(focused_id) = press_focus.focused else {
            self.show_feedback("No focused window to split with", window_x, effects);
            return;
        };
        let Some(focused) = self.task(focused_id).cloned() else {
            self.show_feedback("No focused window to split with", window_x, effects);
            return;
        };
        let rejection = split_rejection(&task, &focused);
        if let Some(reason) = rejection {
            self.show_feedback(reason, window_x, effects);
            return;
        }
        if self.pending_cycle.take().is_some() {
            effects.cancel_cycle = true;
        }
        // The desktop executor restores the original focus after a split.
        // Never send a follow-up focus command here: it would race with
        // validation failures and could override a conflict. Carry the
        // originally focused window ID in `input` for its validation.
        let mut command = Command::new(Service::Desktop, verb, id.to_string());
        command.input = focused.id.to_string();
        command.epoch = self.screen.epoch;
        effects.action(Action::Send(command), window_x);
    }

    fn handle_task_click(
        &mut self,
        id: u64,
        window_x: f32,
        shift: bool,
        click_count: usize,
        press_focus: PressFocus,
        effects: &mut Effects,
    ) {
        let Some(task) = self.task(id).cloned() else {
            return;
        };

        if shift {
            self.handle_task_split(id, window_x, press_focus, "split", effects);
            return;
        }

        if let Some(pending) = self.pending_cycle.as_ref() {
            if pending.task_id == id {
                self.pending_cycle = None;
                effects.cancel_cycle = true;
                if task.actions.maximize {
                    effects.action(self.desktop("maximize", id.to_string()), window_x);
                    return;
                }
            } else {
                let old_id = pending.task_id;
                if pending.cycle_on_timeout
                    && self.task(old_id).is_some_and(|old| old.actions.cycle)
                {
                    effects.action(self.desktop("cycle", old_id.to_string()), window_x);
                }
                self.pending_cycle = None;
                effects.cancel_cycle = true;
            }
        }

        if click_count >= 2 && task.actions.maximize {
            effects.action(self.desktop("maximize", id.to_string()), window_x);
            return;
        }

        if !task.focused || task.in_view.is_some() {
            effects.action(self.desktop("focus", id.to_string()), window_x);
            return;
        }

        if task.actions.cycle || task.actions.maximize {
            let token = self.next_token();
            self.pending_cycle = Some(PendingCycle {
                token,
                task_id: id,
                cycle_on_timeout: task.actions.cycle,
                pointer_x: window_x,
                epoch: self.screen.epoch,
            });
            effects.schedule_cycle = Some((token, CYCLE_DELAY));
        }
    }

    fn fire_cycle(&mut self, token: u64) -> Option<(Action, f32)> {
        if self.pending_cycle.as_ref()?.token != token {
            return None;
        }
        if self
            .pending_cycle
            .as_ref()
            .is_some_and(|pending| pending.epoch != self.screen.epoch)
        {
            self.pending_cycle = None;
            return None;
        }
        let pending = self.pending_cycle.take()?;
        let task = self.task(pending.task_id)?;
        if !pending.cycle_on_timeout || !task.actions.cycle {
            return None;
        }
        Some((
            self.desktop("cycle", pending.task_id.to_string()),
            pending.pointer_x,
        ))
    }

    fn fire_external(
        &mut self,
        token: u64,
        active_drag: bool,
        pointer: Option<(f32, f32)>,
    ) -> (Option<(Action, f32)>, bool) {
        let Some(external) = self.external.as_ref() else {
            return (None, false);
        };
        if external.token != token {
            return (None, false);
        }
        if external.epoch != self.screen.epoch {
            self.external = None;
            return (None, true);
        }
        if !active_drag {
            self.external = None;
            return (None, true);
        }
        if external.focused {
            return (None, false);
        }
        // Re-hit-test the current pointer position against the current layout
        // at expiry. GPUI may suppress hover events while an external drag
        // leaves the strip, and a reorder can put another window under the
        // stationary pointer, so the task captured on entry can be stale.
        let Some((window_x, window_y)) = pointer else {
            self.external = None;
            return (None, true);
        };
        let layout = self.layout();
        let (x, y) = self.local_coords(window_x, window_y);
        let Some(Hit::Task { id, .. }) = hit_test(&layout, x, y) else {
            self.external = None;
            return (None, true);
        };
        if !self.screen.tasks.iter().any(|task| task.id == id) {
            self.external = None;
            return (None, true);
        }
        if let Some(external) = self.external.as_mut() {
            external.task_id = id;
            external.focused = true;
        }
        let action = self.desktop("focus", id.to_string());
        (Some((action, window_x)), false)
    }

    fn scroll_wheel(&mut self, delta_px: f32) -> Effects {
        let mut effects = Effects::default();
        if !delta_px.is_finite() || delta_px == 0.0 {
            return effects;
        }
        let layout = self.layout();
        if !layout.overflow {
            return effects;
        }
        let target = (layout.scroll + delta_px).clamp(0.0, layout.max_scroll);
        if (target - self.scroll).abs() > EPS {
            self.scroll = target;
            self.reveal_pending = false;
            effects.notify = true;
        }
        effects
    }

    fn cancel_external(&mut self) -> Effects {
        let mut effects = Effects::default();
        if self.external.take().is_some() {
            effects.cancel_external = true;
            effects.notify = true;
        }
        if self.hovered_task.take().is_some() {
            effects.notify = true;
        }
        effects
    }

    fn cancel_pointer_gesture(&mut self) -> Effects {
        self.right_split = None;
        let mut effects = Effects::default();
        if self.drag.take().is_some() {
            effects.notify = true;
        }
        if self.external.take().is_some() {
            effects.cancel_external = true;
            effects.notify = true;
        }
        if self.hovered_task.take().is_some() {
            effects.notify = true;
        }
        effects
    }
}

/// A persistent GPUI window strip entity owned by the shell.
pub struct Strip {
    model: StripModel,
    dispatch: Dispatch,
    icons: IconView,
    cycle_task: Option<GpuiTask<()>>,
    external_task: Option<GpuiTask<()>>,
    feedback_task: Option<GpuiTask<()>>,
}

impl Strip {
    pub fn new(
        screen: Screen,
        config: Arc<Config>,
        dispatch: Dispatch,
        icons: IconView,
        cx: &mut Context<Self>,
    ) -> Self {
        let _ = cx;
        Self {
            model: StripModel::new(screen, config),
            dispatch,
            icons,
            cycle_task: None,
            external_task: None,
            feedback_task: None,
        }
    }

    pub fn sync(&mut self, screen: Screen, config: Arc<Config>, cx: &mut Context<Self>) {
        let effects = self.model.sync(screen, config);
        if effects.cancel_cycle {
            self.cycle_task = None;
        }
        if effects.cancel_external {
            self.external_task = None;
        }
        if effects.cancel_feedback {
            self.feedback_task = None;
        }
        if effects.changed {
            cx.notify();
        }
    }

    fn tooltip_text_at(&self, window: &Window, window_x: f32, window_y: f32) -> Option<String> {
        let layout = self.model.layout();
        let (x, y) = self.model.local_coords(window_x, window_y);
        let hit = hit_test(&layout, x, y)?;
        match hit {
            Hit::Task { index, .. } => {
                let slot = layout
                    .buttons
                    .iter()
                    .find(|slot| slot.task_index == index)?;
                if let Some(glyph) = split_glyph_rect_for(
                    &layout,
                    &self.model.screen.tasks,
                    self.model.current_focus(),
                    slot,
                ) && glyph.contains(x, y)
                {
                    return Some(SPLIT_GLYPH_TOOLTIP.to_string());
                }
                let task = self.model.screen.tasks.get(index)?;
                let label = sanitize_label(&task.title);
                if label.is_empty() {
                    return None;
                }
                let text_width = measure_text_width(window, &label);
                let badge_width = task
                    .group
                    .and_then(|id| self.model.badges.get(&id))
                    .map_or(0.0, |badge| badge.width + ICON_GAP);
                let available_text =
                    slot.width - PADDING_X * 2.0 - ICON_SIZE - ICON_GAP - badge_width;
                (text_width > available_text.max(0.0) + 0.5).then(|| task.title.clone())
            }
            Hit::Workspace => {
                let workspace = self.model.screen.workspace.as_ref()?;
                let text = if workspace.tooltip.is_empty() {
                    &workspace.text
                } else {
                    &workspace.tooltip
                };
                (!text.is_empty()).then(|| text.clone())
            }
            _ => None,
        }
    }

    fn pointer_within_strip(&self, window: &Window) -> bool {
        let mouse = window.mouse_position();
        let (x, y) = self.model.local_coords(mouse.x.as_f32(), mouse.y.as_f32());
        x >= 0.0 && y >= 0.0 && x < self.model.width && y < self.model.height
    }

    fn clear_hover_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut effects = self.model.cancel_external();
        effects.notify = true;
        self.apply_effects(effects, window, cx);
    }

    fn handle_hover_leave(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // On a window leave the last pointer position is still inside the
        // strip; the bar root's MouseExit handler hides the tooltip once. Only
        // hide here when the pointer left the strip for a sibling in the same
        // window (e.g. the clock), where no window-level exit is dispatched.
        if !self.pointer_within_strip(window) {
            let pointer_x = f32::from(window.mouse_position().x);
            crate::shell::tooltip(window, cx, None, pointer_x);
        }
        self.clear_hover_state(window, cx);
    }

    fn emit(&self, action: Action, pointer_x: f32, window: &mut Window, cx: &mut Context<Self>) {
        let action = stamp_action(action, self.model.screen.epoch);
        (self.dispatch)(action, pointer_x, window, cx);
    }

    fn apply_effects(&mut self, effects: Effects, window: &mut Window, cx: &mut Context<Self>) {
        let Effects {
            actions,
            schedule_cycle,
            schedule_external,
            schedule_feedback,
            cancel_cycle,
            cancel_external,
            cancel_feedback,
            notify,
        } = effects;
        if cancel_cycle {
            self.cycle_task = None;
        }
        if cancel_external {
            self.external_task = None;
        }
        if cancel_feedback {
            self.feedback_task = None;
        }
        if let Some((token, delay)) = schedule_cycle {
            let timer = cx.background_executor().timer(delay);
            let task = cx.spawn_in(window, async move |this, cx| {
                timer.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if let Some((action, pointer_x)) = this.model.fire_cycle(token) {
                        this.emit(action, pointer_x, window, cx);
                        cx.notify();
                    }
                });
            });
            self.cycle_task = Some(task);
        }
        if let Some((token, delay)) = schedule_external {
            let timer = cx.background_executor().timer(delay);
            let task = cx.spawn_in(window, async move |this, cx| {
                timer.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    let active_drag = cx.has_active_drag();
                    let mouse = window.mouse_position();
                    let pointer = Some((mouse.x.as_f32(), mouse.y.as_f32()));
                    let (action, notify) = this.model.fire_external(token, active_drag, pointer);
                    if let Some((action, pointer_x)) = action {
                        this.emit(action, pointer_x, window, cx);
                    }
                    if notify {
                        cx.notify();
                    }
                });
            });
            self.external_task = Some(task);
        }
        if let Some((token, delay)) = schedule_feedback {
            let timer = cx.background_executor().timer(delay);
            let task = cx.spawn_in(window, async move |this, cx| {
                timer.await;
                let _ = this.update_in(cx, |this, _window, cx| {
                    if this.model.fire_feedback(token) {
                        cx.notify();
                    }
                });
            });
            self.feedback_task = Some(task);
        }
        for (action, pointer_x) in actions {
            self.emit(action, pointer_x, window, cx);
        }
        if notify {
            cx.notify();
        }
    }
}

fn sanitize_label(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\n' | '\r' | '\t' => ' ',
            other => other,
        })
        .collect()
}

fn measure_text_width(window: &Window, text: &str) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let font = Font {
        family: FONT_FAMILY.into(),
        ..Default::default()
    };
    let run = TextRun {
        len: text.len(),
        font,
        color: rgb(TEXT).into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .layout_line(text, px(FONT_SIZE), &[run], None)
        .width
        .as_f32()
}

impl Render for Strip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hover_enabled = window.is_window_hovered();
        let layout = self.model.layout();
        let height = layout.height.max(1.0);
        let weak = cx.entity().downgrade();
        let previous_bounds = (
            self.model.origin_x,
            self.model.origin_y,
            self.model.width,
            self.model.height,
        );

        let measure = canvas(
            move |bounds, window, cx| {
                let next_bounds = (
                    bounds.origin.x.as_f32(),
                    bounds.origin.y.as_f32(),
                    bounds.size.width.as_f32(),
                    bounds.size.height.as_f32(),
                );
                let differs = (next_bounds.0 - previous_bounds.0).abs() > EPS
                    || (next_bounds.1 - previous_bounds.1).abs() > EPS
                    || (next_bounds.2 - previous_bounds.2).abs() > EPS
                    || (next_bounds.3 - previous_bounds.3).abs() > EPS;
                if differs {
                    let weak = weak.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if this.model.set_bounds(
                                next_bounds.0,
                                next_bounds.1,
                                next_bounds.2,
                                next_bounds.3,
                            ) {
                                window.refresh();
                                cx.notify();
                            }
                        });
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        let mut root = div()
            .id("strip-root")
            .flex_1()
            .min_w_0()
            .h(px(height))
            .relative()
            .overflow_hidden()
            .bg(rgb(BAR_BG))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    let pointer_x = ev.position.x.as_f32();
                    crate::shell::tooltip(window, cx, None, pointer_x);
                    let effects = this.model.mouse_down_left(
                        pointer_x,
                        ev.position.y.as_f32(),
                        ev.modifiers,
                        ev.click_count,
                    );
                    this.apply_effects(effects, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    let pointer_x = ev.position.x.as_f32();
                    crate::shell::tooltip(window, cx, None, pointer_x);
                    let effects = this.model.mouse_down_aux(
                        pointer_x,
                        ev.position.y.as_f32(),
                        MouseButton::Middle,
                    );
                    this.apply_effects(effects, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    let pointer_x = ev.position.x.as_f32();
                    crate::shell::tooltip(window, cx, None, pointer_x);
                    let effects = this.model.mouse_down_aux(
                        pointer_x,
                        ev.position.y.as_f32(),
                        MouseButton::Right,
                    );
                    this.apply_effects(effects, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    let effects = this
                        .model
                        .mouse_up_right(ev.position.x.as_f32(), ev.position.y.as_f32());
                    this.apply_effects(effects, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Right,
                cx.listener(|this, _ev: &MouseUpEvent, _, _| {
                    this.model.right_split = None;
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    let external = cx.has_active_drag();
                    let effects = this.model.mouse_up_left(
                        ev.position.x.as_f32(),
                        ev.position.y.as_f32(),
                        ev.modifiers,
                        ev.click_count,
                        external,
                    );
                    this.apply_effects(effects, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, window, cx| {
                    let effects = this.model.cancel_pointer_gesture();
                    this.apply_effects(effects, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                let pointer_x = ev.position.x.as_f32();
                let pointer_y = ev.position.y.as_f32();
                let external = cx.has_active_drag();
                let effects = this.model.mouse_move(pointer_x, pointer_y, external);
                let tooltip =
                    if external || this.model.drag.is_some() || this.model.right_split.is_some() {
                        None
                    } else {
                        this.tooltip_text_at(window, pointer_x, pointer_y)
                    };
                crate::shell::tooltip(window, cx, tooltip, pointer_x);
                this.apply_effects(effects, window, cx);
            }))
            .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                if !*hovered {
                    this.handle_hover_leave(window, cx);
                }
            }))
            .on_mouse_exit(cx.listener(|this, _ev: &MouseExitEvent, window, cx| {
                this.clear_hover_state(window, cx);
            }))
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                let effects = this.model.scroll_wheel(wheel_scroll_delta(ev.delta));
                this.apply_effects(effects, window, cx);
            }))
            .on_file_drop_exit(cx.listener(|this, _ev: &gpui::FileDropEvent, window, cx| {
                let pointer_x = f32::from(window.mouse_position().x);
                crate::shell::tooltip(window, cx, None, pointer_x);
                let effects = this.model.cancel_external();
                this.apply_effects(effects, window, cx);
            }))
            .child(measure);

        let viewport_rect = layout.viewport;
        let mut viewport = div()
            .absolute()
            .left(px(viewport_rect.x))
            .top(px(0.0))
            .w(px(viewport_rect.w))
            .h(px(height))
            .overflow_hidden();

        let drag_active = self
            .model
            .drag
            .as_ref()
            .filter(|drag| drag.active)
            .map(|drag| drag.task_id);
        let drop_target = self
            .model
            .drag
            .as_ref()
            .filter(|drag| drag.active)
            .and_then(|drag| drag.drop);
        let external_target = self.model.external.as_ref().map(|hover| hover.task_id);

        let mut split_glyphs: Vec<(u64, Rect)> = Vec::new();
        for slot in &layout.buttons {
            let visible = slot.visible_rect(&layout);
            if visible.is_empty() {
                continue;
            }
            let Some(task) = self.model.screen.tasks.get(slot.task_index) else {
                continue;
            };
            let local_x = slot.content_x - layout.scroll;
            let focused = task.focused;
            let urgent = task.urgent && !focused;
            let label = sanitize_label(&task.title);
            let icon_data = Icon::Name(task.app_id.clone());
            let badge = task.group.and_then(|id| self.model.badges.get(&id));
            // Keep the membership number legible in a narrow slot even
            // when the split control occupies the right edge.
            let compact = badge.is_some_and(|b| {
                slot.width < b.width + PADDING_X + ICON_SIZE + ICON_GAP + SPLIT_GLYPH_WIDTH
            });
            let icon_element = (!compact).then(|| (self.icons)(&icon_data, ICON_SIZE, cx));
            let text_color = if focused {
                TEXT
            } else if urgent {
                URGENT_TEXT
            } else if task.in_view == Some(false) {
                0x97a5b3
            } else {
                TEXT_DIM
            };
            let button_bg = if focused {
                ACTIVE_BG
            } else if task.in_view == Some(true) {
                0x23303b
            } else {
                BAR_BG
            };
            let hover_bg = if focused { 0x1d222b } else { HOVER_BG };
            let hovered =
                self.model.drag.as_ref().is_some_and(|drag| {
                    drag.active && drag.drop.is_some_and(|d| d.dest_id == task.id)
                });
            let stack_target =
                drop_target.is_some_and(|d| d.dest_id == task.id && d.zone == DropZone::Stack);
            let is_source = drag_active == Some(task.id);

            let button = div()
                .id(("window-button", task.id))
                .absolute()
                .left(px(local_x))
                .top(px(0.0))
                .w(px(slot.width))
                .h(px(height))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(ICON_GAP))
                .px(px(if compact { 2.0 } else { PADDING_X }))
                .overflow_hidden()
                .bg(rgb(if stack_target {
                    0x1c332a
                } else if hovered {
                    hover_bg
                } else {
                    button_bg
                }))
                .text_color(rgb(text_color))
                .font_family(FONT_FAMILY)
                .text_size(px(FONT_SIZE))
                .when(hover_enabled, move |button| {
                    button.hover(move |style| style.bg(rgb(hover_bg)))
                })
                .when(is_source, |this| this.opacity(0.55))
                .when(focused, |button| {
                    button.child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .top(px(0.0))
                            .w(px(slot.width))
                            .h(px(FOCUS_STRIPE_HEIGHT))
                            .bg(rgb(FOCUS_STRIPE)),
                    )
                })
                .when_some(icon_element, |button, icon| {
                    button.child(
                        div()
                            .flex_none()
                            .size(px(ICON_SIZE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon),
                    )
                })
                .when_some(badge, |button, group| button.child(group.element()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(label)),
                );

            if hover_enabled
                && drag_active.is_none()
                && external_target.is_none()
                && self.model.hovered_task == Some(task.id)
                && let Some(glyph) = split_glyph_rect_for(
                    &layout,
                    &self.model.screen.tasks,
                    self.model.current_focus(),
                    slot,
                )
            {
                split_glyphs.push((task.id, glyph));
            }
            viewport = viewport.child(button);
        }
        root = root.child(viewport);

        if let Some(workspace) = self.model.screen.workspace.as_ref()
            && let Some(rect) = layout.workspace
            && rect.w > 0.0
        {
            let foreground = workspace.foreground.map(rgb).unwrap_or_else(|| rgb(TEXT));
            let background = workspace.background.map(rgb).unwrap_or_else(|| rgb(BAR_BG));
            let label = sanitize_label(&workspace.text);
            let icon_element = workspace
                .icon
                .as_ref()
                .map(|icon| (self.icons)(icon, ICON_SIZE, cx));
            let mut control = div()
                .id(("workspace-control", 0usize))
                .absolute()
                .left(px(rect.x))
                .top(px(0.0))
                .w(px(rect.w))
                .h(px(height))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(ICON_GAP))
                .px(px(PADDING_X))
                .overflow_hidden()
                .bg(background)
                .text_color(foreground)
                .font_family(FONT_FAMILY)
                .text_size(px(FONT_SIZE))
                .when(hover_enabled, |control| {
                    control.hover(|style| style.bg(rgb(HOVER_BG)))
                });
            if let Some(icon_element) = icon_element {
                control = control.child(
                    div()
                        .flex_none()
                        .size(px(ICON_SIZE))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon_element),
                );
            }
            if !label.is_empty() {
                control = control.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(label)),
                );
            }
            root = root.child(control);
        }

        if layout.overflow {
            if let Some(rect) = layout.left_control {
                let active = layout.scroll > EPS;
                root = root.child(
                    div()
                        .absolute()
                        .left(px(rect.x))
                        .top(px(0.0))
                        .w(px(rect.w))
                        .h(px(rect.h))
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family(FONT_FAMILY)
                        .text_size(px(16.0))
                        .bg(rgb(BAR_BG))
                        .text_color(rgb(if active { ACCENT } else { 0x4a5462 }))
                        .when(hover_enabled, |control| {
                            control.hover(|style| style.bg(rgb(HOVER_BG)))
                        })
                        .id(("strip-scroll-left", 0usize))
                        .child("‹"),
                );
            }
            if let Some(rect) = layout.right_control {
                let active = layout.scroll < layout.max_scroll - EPS;
                root = root.child(
                    div()
                        .absolute()
                        .left(px(rect.x))
                        .top(px(0.0))
                        .w(px(rect.w))
                        .h(px(rect.h))
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family(FONT_FAMILY)
                        .text_size(px(16.0))
                        .bg(rgb(BAR_BG))
                        .text_color(rgb(if active { ACCENT } else { 0x4a5462 }))
                        .when(hover_enabled, |control| {
                            control.hover(|style| style.bg(rgb(HOVER_BG)))
                        })
                        .id(("strip-scroll-right", 0usize))
                        .child("›"),
                );
            }
        }

        for (task_id, glyph) in split_glyphs {
            root = root.child(
                div()
                    .id(("window-split-glyph", task_id))
                    .absolute()
                    .left(px(glyph.x))
                    .top(px(glyph.y))
                    .w(px(glyph.w))
                    .h(px(glyph.h))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .bg(rgb(0x414a56))
                    .text_color(rgb(TEXT))
                    .font_family(FONT_FAMILY)
                    .text_size(px(16.0))
                    .when(hover_enabled, |glyph| {
                        glyph.hover(|style| style.bg(rgb(0x545e6b)))
                    })
                    .child("◫"),
            );
        }

        if let Some(task_id) = external_target
            && let Some(slot) = layout.buttons.iter().find(|slot| slot.task_id == task_id)
        {
            let visible = slot.visible_rect(&layout);
            if !visible.is_empty() {
                root = root.child(
                    div()
                        .absolute()
                        .left(px(visible.x))
                        .top(px(visible.y))
                        .w(px(visible.w))
                        .h(px(visible.h))
                        .border_2()
                        .border_color(rgb(ACCENT))
                        .bg(rgba(0x63e1a226)),
                );
            }
        }

        if let Some(target) = drop_target
            && let Some(slot) = layout
                .buttons
                .iter()
                .find(|slot| slot.task_id == target.dest_id)
        {
            let visible = slot.visible_rect(&layout);
            if !visible.is_empty() {
                match target.zone {
                    DropZone::Stack => {
                        root = root.child(
                            div()
                                .absolute()
                                .left(px(visible.x))
                                .top(px(visible.y))
                                .w(px(visible.w))
                                .h(px(visible.h))
                                .border_2()
                                .border_color(rgb(ACCENT))
                                .bg(rgba(0x63e1a240))
                                .id(("strip-drop-stack", 0usize)),
                        );
                    }
                    DropZone::Before | DropZone::After => {
                        let boundary = if target.zone == DropZone::Before {
                            slot.display_x(&layout)
                        } else {
                            slot.display_x(&layout) + slot.width
                        };
                        let min_x = layout.viewport.x;
                        let max_x = (layout.viewport.x + layout.viewport.w - 2.0).max(min_x);
                        let marker_x = (boundary - 1.0).clamp(min_x, max_x);
                        root = root.child(
                            div()
                                .absolute()
                                .left(px(marker_x))
                                .top(px(0.0))
                                .w(px(2.0))
                                .h(px(height))
                                .bg(rgb(ACCENT))
                                .id(("strip-drop-marker", 0usize)),
                        );
                    }
                }
            }
        }

        if let Some(feedback) = self.model.feedback.as_ref() {
            let badge_w = (estimate_text_width(&feedback.text) + 20.0).min(layout.width.max(0.0));
            if badge_w > 0.0 {
                let pointer_local = feedback.pointer_x - self.model.origin_x;
                let left =
                    (pointer_local - badge_w / 2.0).clamp(0.0, (layout.width - badge_w).max(0.0));
                let badge_h = 24.0_f32.min(height);
                let top = ((height - badge_h) / 2.0).max(0.0);
                root = root.child(
                    div()
                        .id(("strip-feedback", 0usize))
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(badge_w))
                        .h(px(badge_h))
                        .flex()
                        .items_center()
                        .justify_center()
                        .px(px(8.0))
                        .rounded(px(4.0))
                        .bg(rgb(0x2a1c1c))
                        .border_1()
                        .border_color(rgb(URGENT_TEXT))
                        .text_color(rgb(TEXT))
                        .font_family(FONT_FAMILY)
                        .text_size(px(13.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(SharedString::from(feedback.text.clone())),
                );
            }
        }

        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_actions() -> TaskActions {
        TaskActions {
            cycle: true,
            maximize: true,
            reorder: true,
            stack: true,
            split: SplitSupport::Available,
        }
    }

    fn task(id: u64, title: &str, focused: bool) -> Task {
        Task {
            id,
            title: title.to_string(),
            app_id: "test.app".to_string(),
            workspace: 1,
            actions: full_actions(),
            focused,
            ..Default::default()
        }
    }

    fn plain_task(id: u64, title: &str, focused: bool) -> Task {
        Task {
            actions: TaskActions::default(),
            ..task(id, title, focused)
        }
    }

    fn screen(tasks: Vec<Task>) -> Screen {
        Screen {
            name: "eDP-1".to_string(),
            width: 1920,
            height: 1080,
            tasks,
            ..Default::default()
        }
    }

    fn model_with(tasks: Vec<Task>, width: f32) -> StripModel {
        let mut model = StripModel::new(screen(tasks), Arc::new(Config::default()));
        model.set_bounds(0.0, 0.0, width, 30.0);
        model
    }

    #[test]
    fn group_numbers_follow_visible_task_order_and_skip_singletons() {
        let mut tasks: Vec<_> = [None, Some(9), Some(72), Some(3), Some(3), Some(72)]
            .into_iter()
            .enumerate()
            .map(|(i, group)| Task {
                group,
                ..task(i as u64 + 1, "Editor", i == 2)
            })
            .collect();
        let mut model = model_with(tasks.clone(), 160.0);
        assert_eq!(model.badges.len(), 2);
        assert_eq!(&*model.badges[&72].text, "1");
        assert_eq!(&*model.badges[&3].text, "2");
        // Changing focus or scrolling to the other end does not renumber.
        tasks[2].focused = false;
        tasks[4].focused = true;
        model.sync(screen(tasks.clone()), model.config.clone());
        model.scroll = 240.;
        assert_eq!(&*model.badges[&3].text, "2");
        tasks.pop();
        model.sync(screen(tasks), model.config.clone());
        assert_eq!(model.badges.len(), 1);
        assert_eq!(&*model.badges[&3].text, "1");
    }

    #[test]
    fn group_badges_fit_double_digits_and_do_not_change_hit_targets() {
        let plain: Vec<_> = (1..=20).map(|id| task(id, "Title", id == 1)).collect();
        let mut model = model_with(plain.clone(), 1800.);
        let before = model.layout();
        assert!(model.badges.is_empty());
        let mut grouped = plain;
        for (index, task) in grouped.iter_mut().enumerate() {
            task.group = Some((index / 2) as u64);
        }
        model.sync(screen(grouped), model.config.clone());
        assert_eq!(&*model.badges[&9].text, "10");
        assert!(model.badges[&9].width > model.badges[&0].width);
        assert_eq!(model.layout().buttons, before.buttons);
    }

    fn screen_with_epoch(tasks: Vec<Task>, epoch: u64) -> Screen {
        let mut state = screen(tasks);
        state.epoch = epoch;
        state
    }

    fn model_with_epoch(tasks: Vec<Task>, width: f32, epoch: u64) -> StripModel {
        let mut model =
            StripModel::new(screen_with_epoch(tasks, epoch), Arc::new(Config::default()));
        model.set_bounds(0.0, 0.0, width, 30.0);
        model
    }

    fn sent_commands(effects: &Effects) -> Vec<Command> {
        effects
            .actions
            .iter()
            .filter_map(|(action, _)| match action {
                Action::Send(command) => Some(command.clone()),
                _ => None,
            })
            .collect()
    }

    fn sent(effects: &Effects) -> Vec<(Service, String, String)> {
        effects
            .actions
            .iter()
            .filter_map(|(action, _)| match action {
                Action::Send(command) => Some((
                    command.service,
                    command.verb.clone(),
                    command.target.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    fn panels(effects: &Effects) -> Vec<String> {
        effects
            .actions
            .iter()
            .filter_map(|(action, _)| match action {
                Action::Panel(key) => Some(key.clone()),
                _ => None,
            })
            .collect()
    }

    fn assert_sent(effects: &Effects, expected: &[(Service, &str, &str)]) {
        let actual = sent(effects);
        assert_eq!(actual.len(), expected.len(), "action count mismatch");
        for (i, (service, verb, target)) in expected.iter().enumerate() {
            assert_eq!(actual[i].0, *service, "service mismatch at {i}");
            assert_eq!(actual[i].1, *verb, "verb mismatch at {i}");
            assert_eq!(actual[i].2, *target, "target mismatch at {i}");
        }
    }

    fn click(model: &mut StripModel, x: f32, y: f32, modifiers: Modifiers) -> Effects {
        let down = model.mouse_down_left(x, y, modifiers, 1);
        assert!(sent(&down).is_empty());
        model.mouse_up_left(x, y, modifiers, 1, false)
    }

    #[test]
    fn layout_equal_widths_and_boundaries() {
        let tasks = vec![
            task(1, "Editor", true),
            task(2, "Files", false),
            task(3, "Browser", false),
        ];
        let layout = compute_layout(1000.0, 30.0, &tasks, None, 80.0, 0.0);
        assert!(!layout.overflow);
        assert_eq!(
            layout.viewport,
            Rect {
                x: 0.0,
                y: 0.0,
                w: 1000.0,
                h: 30.0
            }
        );
        let widths: Vec<f32> = layout.buttons.iter().map(|b| b.width).collect();
        assert_eq!(widths, vec![333.0, 334.0, 333.0]);
        assert_eq!(widths.iter().sum::<f32>(), 1000.0);
        let xs: Vec<f32> = layout
            .buttons
            .iter()
            .map(|b| b.display_x(&layout))
            .collect();
        assert_eq!(xs, vec![0.0, 333.0, 667.0]);
        assert_eq!(layout.buttons[0].content_x, 0.0);
        assert!(layout.left_control.is_none());
        assert!(layout.right_control.is_none());
        assert_eq!(layout.max_scroll, 0.0);
    }

    #[test]
    fn layout_overflow_threshold_reserves_controls() {
        let tasks: Vec<Task> = (1..=4).map(|id| task(id, "Win", false)).collect();
        let exact = compute_layout(320.0, 30.0, &tasks, None, 80.0, 0.0);
        assert!(!exact.overflow);
        assert!(exact.buttons.iter().all(|b| (b.width - 80.0).abs() < EPS));

        let tight = compute_layout(319.0, 30.0, &tasks, None, 80.0, 50.0);
        assert!(tight.overflow);
        assert_eq!(
            tight.left_control,
            Some(Rect {
                x: 0.0,
                y: 0.0,
                w: 20.0,
                h: 30.0
            })
        );
        assert_eq!(
            tight.right_control,
            Some(Rect {
                x: 299.0,
                y: 0.0,
                w: 20.0,
                h: 30.0
            })
        );
        assert_eq!(
            tight.viewport,
            Rect {
                x: 20.0,
                y: 0.0,
                w: 279.0,
                h: 30.0
            }
        );
        assert!(tight.buttons.iter().all(|b| (b.width - 80.0).abs() < EPS));
        assert_eq!(tight.content_width, 320.0);
        assert_eq!(tight.max_scroll, 41.0);
        assert_eq!(tight.scroll, 41.0);
        let xs: Vec<f32> = tight.buttons.iter().map(|b| b.display_x(&tight)).collect();
        assert_eq!(xs, vec![-21.0, 59.0, 139.0, 219.0]);
    }

    #[test]
    fn hit_testing_respects_clipping_and_controls() {
        let tasks: Vec<Task> = (1..=8).map(|id| task(id, "Win", id == 1)).collect();
        let mut layout = compute_layout(300.0, 30.0, &tasks, None, 80.0, 0.0);
        assert_eq!(
            layout.viewport,
            Rect {
                x: 20.0,
                y: 0.0,
                w: 260.0,
                h: 30.0
            }
        );
        assert_eq!(hit_test(&layout, 10.0, 15.0), Some(Hit::ScrollLeft));
        assert_eq!(hit_test(&layout, 290.0, 15.0), Some(Hit::ScrollRight));
        match hit_test(&layout, 35.0, 15.0) {
            Some(Hit::Task {
                index,
                id,
                fraction,
            }) => {
                assert_eq!((index, id), (0, 1));
                assert!((fraction - 0.1875).abs() < 0.001);
            }
            other => panic!("unexpected hit: {other:?}"),
        }
        assert_eq!(hit_test(&layout, 35.0, 40.0), None);
        assert_eq!(hit_test(&layout, -1.0, 5.0), None);

        layout = compute_layout(300.0, 30.0, &tasks, None, 80.0, 80.0);
        // Button 0 is scrolled completely under the left control; it must not
        // receive clicks even though its content position still exists.
        match hit_test(&layout, 25.0, 15.0) {
            Some(Hit::Task { id, .. }) => assert_eq!(id, 2),
            other => panic!("unexpected hit: {other:?}"),
        }
    }

    #[test]
    fn scroll_wheel_is_logical_and_clamped() {
        let tasks: Vec<Task> = (1..=8).map(|id| task(id, "Win", id == 1)).collect();
        let mut model = model_with(tasks, 300.0);
        let effects = model.scroll_wheel(WHEEL_LINE_PX);
        assert!(effects.notify);
        assert_eq!(model.scroll, 40.0);
        assert!(sent(&effects).is_empty());

        model.scroll_wheel(10_000.0);
        assert_eq!(model.scroll, 380.0);
        model.scroll_wheel(-10_000.0);
        assert_eq!(model.scroll, 0.0);
        model.scroll_wheel(f32::NAN);
        assert_eq!(model.scroll, 0.0);

        let mut small = model_with(vec![task(1, "A", true), task(2, "B", false)], 400.0);
        let effects = small.scroll_wheel(100.0);
        assert!(!effects.notify);
        assert_eq!(small.scroll, 0.0);
    }

    #[test]
    fn auto_reveal_only_on_changed_focus() {
        let base: Vec<Task> = (1..=8).map(|id| task(id, "Win", id == 1)).collect();
        let mut model = model_with(base.clone(), 300.0);
        assert_eq!(model.scroll, 0.0);
        model.scroll_wheel(200.0);
        assert_eq!(model.scroll, 200.0);

        let mut renamed = base.clone();
        renamed[0].title = "Renamed".to_string();
        model.sync(screen(renamed), Arc::new(Config::default()));
        assert_eq!(
            model.scroll, 200.0,
            "title change must not pull the strip back"
        );

        let mut focus6 = base;
        focus6[0].focused = false;
        focus6[6].focused = true;
        model.sync(screen(focus6.clone()), Arc::new(Config::default()));
        assert_eq!(
            model.scroll, 380.0,
            "new focus reveals with neighbor context"
        );

        model.scroll_wheel(-380.0);
        assert_eq!(model.scroll, 0.0);
        let mut focus6_renamed = focus6;
        focus6_renamed[6].title = "Renamed again".to_string();
        model.sync(screen(focus6_renamed), Arc::new(Config::default()));
        assert_eq!(model.scroll, 0.0, "same focus must keep manual scroll");

        let mut focus3: Vec<Task> = (1..=8).map(|id| task(id, "Win", false)).collect();
        focus3[2].focused = true;
        model.scroll_wheel(380.0);
        model.sync(screen(focus3), Arc::new(Config::default()));
        assert_eq!(
            model.scroll, 80.0,
            "reveal to the left leaves the left neighbor visible"
        );
    }

    #[test]
    fn initial_focus_reveals_when_width_arrives() {
        let mut tasks: Vec<Task> = (1..=8).map(|id| task(id, "Win", false)).collect();
        tasks[6].focused = true;
        let mut model = StripModel::new(screen(tasks), Arc::new(Config::default()));
        assert_eq!(model.scroll, 0.0);
        model.set_bounds(0.0, 0.0, 300.0, 30.0);
        assert_eq!(model.scroll, 380.0);
    }

    #[test]
    fn click_unfocused_focuses_immediately() {
        let mut model = model_with(vec![task(1, "A", false), task(2, "B", true)], 400.0);
        let effects = click(&mut model, 40.0, 15.0, Modifiers::none());
        assert_sent(&effects, &[(Service::Desktop, "focus", "1")]);
        assert!(effects.schedule_cycle.is_none());

        // Releasing on another button is not a click on either.
        let mut model2 = model_with(vec![task(1, "A", false), task(2, "B", true)], 400.0);
        model2.mouse_down_left(40.0, 15.0, Modifiers::none(), 1);
        let effects = model2.mouse_up_left(240.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());
    }

    #[test]
    fn focused_click_cycle_is_deferred_and_double_click_maximizes() {
        let tasks = vec![task(1, "A", true), task(2, "B", false)];
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 40.0, 15.0, Modifiers::none());
        assert!(sent(&effects).is_empty());
        let (token, delay) = effects.schedule_cycle.expect("cycle should be deferred");
        assert_eq!(delay, CYCLE_DELAY);
        assert_eq!(model.pending_cycle.as_ref().map(|p| p.token), Some(token));

        let (action, x) = model.fire_cycle(token).expect("timer fires cycle");
        assert_eq!(x, 40.0);
        match action {
            Action::Send(cmd) => {
                assert_eq!(cmd.service, Service::Desktop);
                assert_eq!(cmd.verb, "cycle");
                assert_eq!(cmd.target, "1");
            }
            _ => panic!("expected send"),
        }
        assert!(model.fire_cycle(token).is_none());

        let effects = click(&mut model, 40.0, 15.0, Modifiers::none());
        let (token, _) = effects.schedule_cycle.expect("second click defers again");
        let down = model.mouse_down_left(40.0, 15.0, Modifiers::none(), 1);
        assert!(
            down.cancel_cycle,
            "matching second mouse down cancels cycle"
        );
        assert!(model.pending_cycle.is_none());
        assert!(
            model.fire_cycle(token).is_none(),
            "timer cancelled by double click"
        );
        let effects = model.mouse_up_left(40.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "maximize", "1")]);

        let mut platform_double = model_with(tasks, 400.0);
        platform_double.mouse_down_left(40.0, 15.0, Modifiers::none(), 2);
        let effects = platform_double.mouse_up_left(40.0, 15.0, Modifiers::none(), 2, false);
        assert_sent(&effects, &[(Service::Desktop, "maximize", "1")]);
    }

    #[test]
    fn held_second_press_cancels_cycle_before_release() {
        let tasks = vec![task(1, "A", true), task(2, "B", false)];
        let mut model = model_with(tasks, 400.0);
        let effects = click(&mut model, 40.0, 15.0, Modifiers::none());
        let (token, delay) = effects.schedule_cycle.expect("deferred cycle");
        assert_eq!(delay, Duration::from_millis(400));
        assert_eq!(delay, CYCLE_DELAY);

        // First click + 350 ms (< 400 ms) then the second press is held:
        // mouse-down itself cancels the pending cycle even before release.
        let down = model.mouse_down_left(40.0, 15.0, Modifiers::none(), 1);
        assert!(down.cancel_cycle);
        assert!(model.pending_cycle.is_none());
        assert!(
            model.fire_cycle(token).is_none(),
            "no width cycle while second press is held"
        );
        let up = model.mouse_up_left(40.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&up, &[(Service::Desktop, "maximize", "1")]);
    }

    #[test]
    fn valid_split_sets_input_to_originally_focused_id() {
        let tasks = vec![task(5, "Focused", true), task(9, "Partner", false)];
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 260.0, 15.0, shift);
        let commands = sent_commands(&effects);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].service, Service::Desktop);
        assert_eq!(commands[0].verb, "split");
        assert_eq!(commands[0].target, "9");
        assert_eq!(commands[0].input, "5");

        // Glyph split path carries the same input field.
        let mut glyph = model_with(tasks, 400.0);
        glyph.mouse_move(388.0, 15.0, false);
        let effects = click(&mut glyph, 388.0, 15.0, Modifiers::none());
        let commands = sent_commands(&effects);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].verb, "split-right");
        assert_eq!(commands[0].target, "9");
        assert_eq!(commands[0].input, "5");
    }

    #[test]
    fn shift_click_splits_without_followup_focus_and_explains_rejections() {
        let tasks = vec![task(1, "Editor", true), task(2, "Browser", false)];
        let mut model = model_with(tasks, 400.0);
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let effects = click(&mut model, 260.0, 15.0, shift);
        assert_sent(&effects, &[(Service::Desktop, "split", "2")]);
        assert!(model.feedback.is_none());

        // Clicking the focused window with Shift is rejected with an
        // explanation and never dispatches focus or split.
        let mut same = model_with(vec![task(1, "Editor", true)], 400.0);
        let effects = click(&mut same, 40.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        let feedback = same.feedback.as_ref().expect("rejection feedback");
        assert_eq!(feedback.text, "Choose another window to split with");
        let (feedback_token, _) = effects.schedule_feedback.expect("feedback timer");
        assert_eq!(feedback.token, feedback_token);
        assert!(same.fire_feedback(feedback_token));
        assert!(same.feedback.is_none());
        assert!(!same.fire_feedback(feedback_token));

        // Feedback clears on the next pointer gesture.
        click(&mut same, 40.0, 15.0, shift);
        assert!(same.feedback.is_some());
        same.mouse_down_left(40.0, 15.0, Modifiers::none(), 1);
        assert!(same.feedback.is_none());

        // No focused window is rejected with an explanation.
        let mut none = model_with(vec![task(1, "A", false), task(2, "B", false)], 400.0);
        let effects = click(&mut none, 260.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            none.feedback.as_ref().map(|f| f.text.as_str()),
            Some("No focused window to split with")
        );

        // Floating and cross-workspace targets are rejected with reasons.
        let mut float_tasks = vec![task(1, "Editor", true), task(2, "Float", false)];
        float_tasks[1].floating = true;
        let mut float_model = model_with(float_tasks, 400.0);
        let effects = click(&mut float_model, 260.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            float_model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Floating windows cannot be split")
        );

        let mut ws_tasks = vec![task(1, "Editor", true), task(2, "Other", false)];
        ws_tasks[1].workspace = 2;
        let mut ws_model = model_with(ws_tasks, 400.0);
        let effects = click(&mut ws_model, 260.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            ws_model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Both windows must be on the same workspace")
        );

        // A stacked partner is rejected until the detach flow exists.
        let mut stacked = vec![
            task(1, "Editor", true),
            task(2, "Stack A", false),
            task(3, "Stack B", false),
        ];
        stacked[1].actions.split = SplitSupport::Stacked;
        stacked[2].actions.split = SplitSupport::Stacked;
        let mut stack_model = model_with(stacked, 400.0);
        let effects = click(&mut stack_model, 200.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            stack_model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Stacked windows cannot be split")
        );
    }

    #[test]
    fn desktop_commands_carry_screen_epoch() {
        let tasks = vec![task(1, "A", true), task(2, "B", false)];
        let mut model = model_with_epoch(tasks.clone(), 400.0, 77);
        let effects = click(&mut model, 260.0, 15.0, Modifiers::none());
        let commands = sent_commands(&effects);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].verb, "focus");
        assert_eq!(commands[0].target, "2");
        assert_eq!(commands[0].epoch, 77);

        let effects = model.mouse_down_aux(260.0, 15.0, MouseButton::Middle);
        assert_eq!(sent_commands(&effects)[0].epoch, 77);

        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let effects = click(&mut model, 260.0, 15.0, shift);
        let commands = sent_commands(&effects);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].verb, "split");
        assert_eq!(commands[0].input, "1");
        assert_eq!(commands[0].epoch, 77);

        // Deferred width cycle carries the epoch too.
        let mut focused = model_with_epoch(tasks.clone(), 400.0, 77);
        let effects = click(&mut focused, 60.0, 15.0, Modifiers::none());
        let (token, _) = effects.schedule_cycle.expect("deferred cycle");
        let (action, _) = focused.fire_cycle(token).expect("cycle action");
        match action {
            Action::Send(command) => {
                assert_eq!(command.verb, "cycle");
                assert_eq!(command.epoch, 77);
            }
            _ => panic!("expected send"),
        }

        // Drag move action carries the epoch.
        let mut drag = model_with_epoch(tasks.clone(), 400.0, 77);
        drag.mouse_down_left(150.0, 15.0, Modifiers::none(), 1);
        drag.mouse_move(390.0, 15.0, false);
        let effects = drag.mouse_up_left(390.0, 15.0, Modifiers::none(), 1, false);
        let commands = sent_commands(&effects);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].verb, "move-after");
        assert_eq!(commands[0].epoch, 77);

        // Workspace item commands are stamped on dispatch path as well.
        let mut state = screen_with_epoch(tasks, 77);
        state.workspace = Some(Item {
            id: "workspace".to_string(),
            text: "1".to_string(),
            left: Action::Send(Command::new(Service::Desktop, "workspace", "2")),
            ..Default::default()
        });
        let mut ws_model = StripModel::new(state, Arc::new(Config::default()));
        ws_model.set_bounds(0.0, 0.0, 400.0, 30.0);
        let layout = ws_model.layout();
        let rect = layout.workspace.expect("workspace rect");
        let effects = ws_model.mouse_down_left(rect.x + rect.w / 2.0, 15.0, Modifiers::none(), 1);
        let commands = sent_commands(&effects);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].epoch, 77);
    }

    #[test]
    fn epoch_change_invalidates_gestures_timers_and_reused_ids() {
        let tasks = vec![
            task(1, "A", true),
            task(2, "B", false),
            task(3, "C", false),
            task(4, "D", false),
        ];
        let config = Arc::new(Config::default());

        // Active drag is dropped even when the reconnected screen reuses the
        // same IDs.
        let mut drag = model_with_epoch(tasks.clone(), 400.0, 1);
        drag.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        drag.mouse_move(150.0, 15.0, false);
        assert!(
            drag.drag
                .as_ref()
                .is_some_and(|d| d.active && d.drop.is_some())
        );
        let sync = drag.sync(screen_with_epoch(tasks.clone(), 2), config.clone());
        assert!(sync.changed);
        assert!(drag.drag.is_none());
        assert!(sent(&drag.mouse_up_left(150.0, 15.0, Modifiers::none(), 1, false)).is_empty());

        // New commands after reconnect carry the new epoch.
        let effects = click(&mut drag, 250.0, 15.0, Modifiers::none());
        let commands = sent_commands(&effects);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].verb, "focus");
        assert_eq!(commands[0].epoch, 2);

        // Deferred cycle timer is cancelled and its stale token becomes inert.
        let mut cycle = model_with_epoch(tasks.clone(), 400.0, 1);
        let effects = click(&mut cycle, 50.0, 15.0, Modifiers::none());
        let (cycle_token, _) = effects.schedule_cycle.expect("cycle scheduled");
        let sync = cycle.sync(screen_with_epoch(tasks.clone(), 2), config.clone());
        assert!(sync.cancel_cycle);
        assert!(cycle.pending_cycle.is_none());
        assert!(cycle.fire_cycle(cycle_token).is_none());

        // External drag-hover timer is cancelled too.
        let mut external = model_with_epoch(tasks.clone(), 400.0, 1);
        let effects = external.mouse_move(150.0, 15.0, true);
        let (external_token, _) = effects.schedule_external.expect("external timer");
        let sync = external.sync(screen_with_epoch(tasks.clone(), 2), config.clone());
        assert!(sync.cancel_external);
        assert!(external.external.is_none());
        assert!(
            external
                .fire_external(external_token, true, Some((150.0, 15.0)))
                .0
                .is_none()
        );

        // Feedback timer/state is cleared.
        let mut feedback = model_with_epoch(tasks.clone(), 400.0, 1);
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let effects = click(&mut feedback, 50.0, 15.0, shift);
        let (feedback_token, _) = effects.schedule_feedback.expect("feedback timer");
        assert!(feedback.feedback.is_some());
        let sync = feedback.sync(screen_with_epoch(tasks.clone(), 2), config.clone());
        assert!(sync.cancel_feedback);
        assert!(feedback.feedback.is_none());
        assert!(!feedback.fire_feedback(feedback_token));

        // Reused focused IDs are treated as a fresh focus for reveal.
        let overflow: Vec<Task> = (1..=8).map(|id| task(id, "W", id == 6)).collect();
        let mut reused = model_with_epoch(overflow.clone(), 300.0, 1);
        assert_eq!(reused.scroll, 300.0);
        reused.scroll_wheel(-300.0);
        assert_eq!(reused.scroll, 0.0);
        let sync = reused.sync(screen_with_epoch(overflow.clone(), 1), config.clone());
        assert!(!sync.changed);
        assert_eq!(reused.scroll, 0.0);
        let sync = reused.sync(screen_with_epoch(overflow, 2), config);
        assert!(sync.changed);
        assert_eq!(reused.scroll, 300.0);
    }

    #[test]
    fn middle_click_closes_and_right_click_opens_window_panel_without_focus() {
        let mut model = model_with(vec![task(1, "A", true), task(2, "B", false)], 400.0);
        let effects = model.mouse_down_aux(260.0, 15.0, MouseButton::Right);
        assert_eq!(panels(&effects), vec!["window-2".to_string()]);
        assert!(sent(&effects).is_empty(), "right click must not move focus");
        assert_eq!(model.menu_original_focus, Some(1));

        let effects = model.mouse_down_aux(260.0, 15.0, MouseButton::Middle);
        assert_sent(&effects, &[(Service::Desktop, "close", "2")]);
    }

    #[test]
    fn drag_preview_zones_and_drop_actions() {
        let tasks = vec![
            task(1, "A", true),
            task(2, "B", false),
            task(3, "C", false),
            task(4, "D", false),
        ];
        // Button 3 occupies x 200..300.
        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        let effects = model.mouse_move(210.0, 15.0, false);
        assert!(effects.notify);
        assert!(model.drag.as_ref().unwrap().active);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::Before
            })
        );
        let effects = model.mouse_up_left(210.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "move-before", "1,3")]);
        assert!(model.drag.is_none());

        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(290.0, 15.0, false);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::After
            })
        );
        let effects = model.mouse_up_left(290.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "move-after", "1,3")]);

        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(250.0, 15.0, false);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::Stack
            })
        );
        let effects = model.mouse_up_left(250.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "stack", "1,3")]);

        // Moving less than the drag threshold is still a click.
        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(150.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(152.0, 15.0, false);
        assert!(!model.drag.as_ref().unwrap().active);
        let effects = model.mouse_up_left(152.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "focus", "2")]);
        assert!(model.pending_cycle.is_none());

        // Dropping on the source produces no move action.
        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(90.0, 15.0, false);
        assert!(model.drag.as_ref().unwrap().active);
        assert!(model.drag.as_ref().unwrap().drop.is_none());
        let effects = model.mouse_up_left(90.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());

        // A drag starting on an unfocused window cancels its click.
        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(150.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(390.0, 15.0, false);
        let effects = model.mouse_up_left(390.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "move-after", "2,4")]);

        // Floating windows stay out of column reordering.
        let mut float_tasks = tasks;
        float_tasks[1].floating = true;
        let mut model = model_with(float_tasks, 400.0);
        model.mouse_down_left(150.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(290.0, 15.0, false);
        assert!(model.drag.as_ref().unwrap().drop.is_none());
        let effects = model.mouse_up_left(290.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());
    }

    #[test]
    fn drag_survives_sync_and_cancels_when_tasks_vanish() {
        let tasks = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        let mut model = model_with(tasks.clone(), 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(210.0, 15.0, false);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::Before
            })
        );

        let mut renamed = tasks.clone();
        renamed[0].title = "Renamed".to_string();
        let sync = model.sync(screen(renamed), Arc::new(Config::default()));
        assert!(!sync.cancel_cycle);
        assert!(model.drag.is_some());
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::Before
            })
        );

        // Destination closes mid-drag: the whole drag is cancelled, so
        // releasing at x=210 must not re-target the shifted B button.
        let mut without_dest = tasks.clone();
        without_dest.retain(|t| t.id != 3);
        let sync = model.sync(screen(without_dest), Arc::new(Config::default()));
        assert!(sync.changed);
        assert!(model.drag.is_none());
        let effects = model.mouse_up_left(210.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());

        // Source closes mid-drag: drag state disappears entirely.
        let mut model = model_with(tasks.clone(), 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(210.0, 15.0, false);
        let mut without_source = tasks;
        without_source.retain(|t| t.id != 1);
        model.sync(screen(without_source), Arc::new(Config::default()));
        assert!(model.drag.is_none());
        let effects = model.mouse_up_left(210.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());
    }

    #[test]
    fn closing_preview_destination_cancels_drag_without_rebinding() {
        // A, B, C at width 300 -> each 100px. Drag A to x=210 over C (Before).
        let tasks = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        let mut model = model_with(tasks, 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(210.0, 15.0, false);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::Before
            })
        );
        // Close C; A and B widen to 150px each, so x=210 would hit B.
        model.sync(
            screen(vec![task(1, "A", true), task(2, "B", false)]),
            Arc::new(Config::default()),
        );
        assert!(
            model.drag.is_none(),
            "preview destination closure cancels drag"
        );
        let effects = model.mouse_up_left(210.0, 15.0, Modifiers::none(), 1, false);
        assert!(
            sent(&effects).is_empty(),
            "must not stack B after destination closes"
        );
    }

    #[test]
    fn cross_workspace_split_requires_support_and_a_drag_cannot_change_layouts_mid_press() {
        let mut a = task(1, "A", true);
        let mut b = task(2, "B", false);
        b.workspace = 2;
        a.actions.split = SplitSupport::AcrossWorkspaces;
        assert!(split_rejection(&b, &a).is_some());
        b.actions.split = SplitSupport::AcrossWorkspaces;
        assert!(split_rejection(&b, &a).is_none());
        a.in_view = Some(true);
        b.in_view = Some(false);
        let mut m = model_with(vec![a.clone(), b.clone()], 400.);
        m.mouse_down_left(60., 15., Modifiers::none(), 1);
        m.drag.as_mut().unwrap().active = true;
        m.sync(screen(vec![b, a]), m.config.clone());
        assert!(m.drag.is_none());
    }

    #[test]
    fn drag_recomputes_preview_after_reorder_sync() {
        let tasks = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        let mut model = model_with(tasks.clone(), 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(210.0, 15.0, false);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::Before
            })
        );
        // Reorder so task 3 now sits first; release at the same x now targets task 2.
        let reordered = vec![task(3, "C", false), task(1, "A", true), task(2, "B", false)];
        model.sync(screen(reordered), Arc::new(Config::default()));
        let effects = model.mouse_up_left(210.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "move-before", "1,2")]);
    }

    #[test]
    fn external_drag_hover_focuses_after_delay() {
        let tasks = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        let mut model = model_with(tasks, 300.0);
        let effects = model.mouse_move(150.0, 15.0, true);
        assert!(effects.notify);
        let (token, delay) = effects
            .schedule_external
            .expect("external hover schedules a timer");
        assert_eq!(delay, Duration::from_millis(500));
        assert_eq!(model.external.as_ref().map(|e| e.task_id), Some(2));

        let (action, notify) = model.fire_external(token, true, Some((150.0, 15.0)));
        assert!(!notify);
        let (action, x) = action.expect("hover focuses target");
        assert_eq!(x, 150.0);
        match action {
            Action::Send(cmd) => {
                assert_eq!(cmd.service, Service::Desktop);
                assert_eq!(cmd.verb, "focus");
                assert_eq!(cmd.target, "2");
            }
            _ => panic!("expected send"),
        }
        assert!(
            model
                .fire_external(token, true, Some((150.0, 15.0)))
                .0
                .is_none()
        );

        // Moving to another button cancels the old timer token.
        let effects = model.mouse_move(250.0, 15.0, true);
        let (new_token, _) = effects.schedule_external.expect("rescheduled");
        assert_ne!(new_token, token);
        assert!(
            model
                .fire_external(token, true, Some((150.0, 15.0)))
                .0
                .is_none()
        );
        assert!(
            model
                .fire_external(new_token, false, Some((250.0, 15.0)))
                .0
                .is_none()
        );
        assert!(model.external.is_none(), "ended drag clears hover");

        // Leaving the strip cancels hover.
        model.mouse_move(150.0, 15.0, true);
        assert!(model.external.is_some());
        let effects = model.cancel_external();
        assert!(effects.cancel_external);
        assert!(model.external.is_none());

        // A drop submit clears hover without arming a click.
        model.mouse_move(150.0, 15.0, true);
        let effects = model.mouse_up_left(150.0, 15.0, Modifiers::none(), 1, true);
        assert!(effects.cancel_external);
        assert!(sent(&effects).is_empty());
    }

    #[test]
    fn external_hover_expiry_rehit_tests_current_pointer_position() {
        let tasks = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        let mut model = model_with(tasks.clone(), 300.0);
        let effects = model.mouse_move(150.0, 15.0, true);
        let (token, _) = effects.schedule_external.expect("external timer");

        // Pointer left the strip into the clock/right modules before expiry:
        // the stale hover target must not be focused.
        let (action, notify) = model.fire_external(token, true, Some((360.0, 15.0)));
        assert!(action.is_none());
        assert!(notify);
        assert!(model.external.is_none());

        // Reorder while the external drag is pending: x=150 now lands on task
        // 3 instead of the originally hovered task 2.
        let mut model = model_with(tasks.clone(), 300.0);
        let effects = model.mouse_move(150.0, 15.0, true);
        let (token, _) = effects.schedule_external.expect("external timer");
        let mut reordered = screen_with_epoch(
            vec![task(1, "A", true), task(3, "C", false), task(2, "B", false)],
            0,
        );
        reordered.epoch = model.screen.epoch;
        model.sync(reordered, Arc::new(Config::default()));
        let (action, notify) = model.fire_external(token, true, Some((150.0, 15.0)));
        assert!(!notify);
        let (action, x) = action.expect("focus current target under pointer");
        assert_eq!(x, 150.0);
        match action {
            Action::Send(command) => {
                assert_eq!(command.service, Service::Desktop);
                assert_eq!(command.verb, "focus");
                assert_eq!(command.target, "3");
            }
            _ => panic!("expected send"),
        }
    }

    #[test]
    fn wheel_down_negative_delta_scrolls_forward_pixels_and_lines() {
        let tasks: Vec<Task> = (1..=8).map(|id| task(id, "Win", id == 1)).collect();
        let mut model = model_with(tasks, 300.0);
        assert_eq!(model.scroll, 0.0);

        // GPUI Linux wheel-down is negative; subtracting it scrolls forward.
        let forward_lines = wheel_scroll_delta(ScrollDelta::Lines(gpui::point(0.0, -1.0)));
        assert_eq!(forward_lines, WHEEL_LINE_PX);
        assert!(model.scroll_wheel(forward_lines).notify);
        assert_eq!(model.scroll, 40.0);

        // Wheel-up is positive and scrolls backward.
        let backward_lines = wheel_scroll_delta(ScrollDelta::Lines(gpui::point(0.0, 1.0)));
        assert_eq!(backward_lines, -WHEEL_LINE_PX);
        model.scroll_wheel(backward_lines);
        assert_eq!(model.scroll, 0.0);

        // Same polarity for pixel deltas.
        let forward_pixels =
            wheel_scroll_delta(ScrollDelta::Pixels(gpui::point(px(0.0), px(-15.0))));
        assert_eq!(forward_pixels, 15.0);
        model.scroll_wheel(forward_pixels);
        assert_eq!(model.scroll, 15.0);

        let backward_pixels =
            wheel_scroll_delta(ScrollDelta::Pixels(gpui::point(px(0.0), px(5.0))));
        assert_eq!(backward_pixels, -5.0);
        model.scroll_wheel(backward_pixels);
        assert_eq!(model.scroll, 10.0);
    }

    #[test]
    fn scroll_control_clicks_scroll_pages() {
        let tasks: Vec<Task> = (1..=8).map(|id| task(id, "Win", id == 1)).collect();
        let mut model = model_with(tasks, 300.0);
        let effects = click(&mut model, 10.0, 15.0, Modifiers::none());
        assert!(sent(&effects).is_empty());
        assert_eq!(model.scroll, 0.0);

        click(&mut model, 290.0, 15.0, Modifiers::none());
        assert_eq!(model.scroll, 260.0);
        click(&mut model, 290.0, 15.0, Modifiers::none());
        assert_eq!(model.scroll, 380.0);
        click(&mut model, 10.0, 15.0, Modifiers::none());
        assert_eq!(model.scroll, 120.0);
    }

    #[test]
    fn workspace_control_renders_layout_and_dispatches_item_actions() {
        let mut model = model_with(vec![task(1, "A", true), task(2, "B", false)], 400.0);
        let workspace = Item {
            id: "workspace".to_string(),
            text: "2".to_string(),
            left: Action::Panel("ws-left".to_string()),
            right: Action::Panel("ws-right".to_string()),
            middle: Action::Panel("ws-middle".to_string()),
            ..Default::default()
        };
        let mut state = screen(vec![task(1, "A", true), task(2, "B", false)]);
        state.workspace = Some(workspace);
        model.sync(state, Arc::new(Config::default()));
        let layout = model.layout();
        let ws = layout.workspace.expect("workspace slot");
        assert!(ws.w >= 28.0);
        assert!((ws.x + ws.w - 400.0).abs() < EPS);
        assert!((layout.viewport.w - (400.0 - ws.w)).abs() < EPS);
        assert_eq!(
            layout.buttons.iter().map(|b| b.width).collect::<Vec<_>>(),
            vec![(400.0 - ws.w) / 2.0, (400.0 - ws.w) / 2.0]
        );
        let center_y = 15.0;
        let ws_x = ws.x + ws.w / 2.0;
        assert_eq!(model.hit_at(ws_x, center_y), Some(Hit::Workspace));
        let effects = model.mouse_down_left(ws_x, center_y, Modifiers::none(), 1);
        assert_eq!(panels(&effects), vec!["ws-left".to_string()]);
        let effects = model.mouse_down_aux(ws_x, center_y, MouseButton::Right);
        assert_eq!(panels(&effects), vec!["ws-right".to_string()]);
        let effects = model.mouse_down_aux(ws_x, center_y, MouseButton::Middle);
        assert_eq!(panels(&effects), vec!["ws-middle".to_string()]);
        // Task buttons still lay out in the remaining area.
        match model.hit_at(40.0, center_y) {
            Some(Hit::Task { id, .. }) => assert_eq!(id, 1),
            other => panic!("unexpected hit: {other:?}"),
        }
    }

    #[test]
    fn resize_reclamps_scroll_and_restores_equal_widths() {
        let tasks: Vec<Task> = (1..=8).map(|id| task(id, "Win", id == 1)).collect();
        let mut model = model_with(tasks, 300.0);
        model.scroll_wheel(200.0);
        assert_eq!(model.scroll, 200.0);

        model.set_bounds(0.0, 0.0, 1200.0, 30.0);
        let layout = model.layout();
        assert!(!layout.overflow);
        assert_eq!(model.scroll, 0.0);
        assert!(layout.buttons.iter().all(|b| (b.width - 150.0).abs() < EPS));

        model.set_bounds(0.0, 0.0, 300.0, 30.0);
        let layout = model.layout();
        assert!(layout.overflow);
        assert_eq!(model.scroll, 0.0);
        assert_eq!(layout.viewport.w, 260.0);
    }

    #[test]
    fn config_height_update_changes_layout() {
        let mut model = model_with(vec![task(1, "A", true)], 400.0);
        let mut config = Config::default();
        config.bar.height = 44;
        model.sync(screen(vec![task(1, "A", true)]), Arc::new(config));
        assert_eq!(model.layout().height, 44.0);
    }

    #[test]
    fn bounds_origin_is_subtracted_for_hit_testing() {
        let mut model = StripModel::new(
            screen(vec![task(1, "A", false), task(2, "B", true)]),
            Arc::new(Config::default()),
        );
        model.set_bounds(50.0, 5.0, 400.0, 30.0);
        // Button 1 starts at window x=50; the strip-local x is 0..200.
        let effects = click(&mut model, 60.0, 20.0, Modifiers::none());
        assert_sent(&effects, &[(Service::Desktop, "focus", "1")]);
    }

    fn glyph_model(tasks: Vec<Task>, width: f32, min_button_width: u32) -> StripModel {
        let mut config = Config::default();
        config.bar.button_min_width = min_button_width;
        let mut model = StripModel::new(screen(tasks), Arc::new(config));
        model.set_bounds(0.0, 0.0, width, 30.0);
        model
    }

    #[test]
    fn split_glyph_region_geometry_and_visibility_rules() {
        assert_eq!(
            SPLIT_GLYPH_TOOLTIP,
            "Click to split right · Right-click to split below"
        );
        let tasks = vec![task(1, "Editor", true), task(2, "Browser", false)];
        let layout = compute_layout(400.0, 30.0, &tasks, None, 80.0, 0.0);
        assert!(split_glyph_rect(&layout, &tasks, &layout.buttons[0]).is_none());
        let glyph = split_glyph_rect(&layout, &tasks, &layout.buttons[1]).expect("glyph");
        // Button 2 spans x 200..400, so the far-right 24px region is 376..400.
        assert_eq!(
            glyph,
            Rect {
                x: 376.0,
                y: 0.0,
                w: 24.0,
                h: 30.0
            }
        );
        assert!(glyph.contains(388.0, 15.0));
        assert!(!glyph.contains(375.0, 15.0));

        // Tiny targets do not receive a glyph (threshold is 48 logical px).
        let tiny = compute_layout(94.0, 30.0, &tasks, None, 47.0, 0.0);
        assert!(
            tiny.buttons
                .iter()
                .all(|b| b.width < SPLIT_GLYPH_MIN_BUTTON_WIDTH)
        );
        assert!(split_glyph_rect(&tiny, &tasks, &tiny.buttons[1]).is_none());
        let threshold = compute_layout(96.0, 30.0, &tasks, None, 48.0, 0.0);
        assert_eq!(threshold.buttons[1].width, 48.0);
        assert!(split_glyph_rect(&threshold, &tasks, &threshold.buttons[1]).is_some());

        // No focused tiled window, floating targets/focus, and no focus at all
        // suppress the glyph.
        let unfocused = vec![task(1, "A", false), task(2, "B", false)];
        let layout = compute_layout(400.0, 30.0, &unfocused, None, 80.0, 0.0);
        assert!(split_glyph_rect(&layout, &unfocused, &layout.buttons[0]).is_none());

        let mut floating_target = vec![task(1, "Editor", true), task(2, "Browser", false)];
        floating_target[1].floating = true;
        let layout = compute_layout(400.0, 30.0, &floating_target, None, 80.0, 0.0);
        assert!(split_glyph_rect(&layout, &floating_target, &layout.buttons[1]).is_none());

        let mut floating_focus = vec![task(1, "Editor", true), task(2, "Browser", false)];
        floating_focus[0].floating = true;
        let layout = compute_layout(400.0, 30.0, &floating_focus, None, 80.0, 0.0);
        assert!(split_glyph_rect(&layout, &floating_focus, &layout.buttons[1]).is_none());

        // Overflow clipping keeps the glyph inside the visible button slice.
        let many: Vec<Task> = (1..=8).map(|id| task(id, "Win", id == 1)).collect();
        let layout = compute_layout(300.0, 30.0, &many, None, 80.0, 0.0);
        let glyph = split_glyph_rect(&layout, &many, &layout.buttons[1]).expect("visible glyph");
        let visible = layout.buttons[1].visible_rect(&layout);
        assert!(glyph.x >= visible.x && glyph.x + glyph.w <= visible.x + visible.w);
    }

    #[test]
    fn right_click_on_glyph_splits_below_only_on_matching_release() {
        let mut model = model_with(vec![task(1, "A", true), task(2, "B", false)], 400.0);
        model.screen.epoch = 7;
        click(&mut model, 40.0, 15.0, Modifiers::none());
        let press = |m: &mut StripModel| m.mouse_down_aux(388.0, 15.0, MouseButton::Right);
        let down = press(&mut model);
        assert!(down.actions.is_empty() && down.cancel_cycle);
        let up = model.mouse_up_right(388.0, 15.0);
        assert_sent(&up, &[(Service::Desktop, "split-below", "2")]);
        let cmd = &sent_commands(&up)[0];
        assert_eq!(cmd.input, "1");
        assert_eq!(cmd.epoch, 7);
        press(&mut model);
        assert!(model.mouse_up_right(270.0, 15.0).actions.is_empty());
        press(&mut model);
        let mut screen = model.screen.clone();
        screen.focus_revision += 1;
        model.sync(screen, model.config.clone());
        assert!(model.mouse_up_right(388.0, 15.0).actions.is_empty());
        press(&mut model);
        let mut screen = model.screen.clone();
        screen.epoch += 1;
        model.sync(screen, model.config.clone());
        assert!(model.mouse_up_right(388.0, 15.0).actions.is_empty());
        model.screen.tasks[1].actions.split = SplitSupport::Stacked;
        press(&mut model);
        assert!(model.mouse_up_right(388.0, 15.0).actions.is_empty());
        assert_eq!(
            model.feedback.as_ref().unwrap().text,
            "Stacked windows cannot be split"
        );
        let menu = model.mouse_down_aux(270.0, 15.0, MouseButton::Right);
        assert!(matches!(menu.actions.as_slice(), [(Action::Panel(key), _)] if key == "window-2"));
        assert!(model.mouse_up_right(388.0, 15.0).actions.is_empty());
    }

    #[test]
    fn glyph_click_splits_with_validation_and_requires_matching_down_up() {
        let tasks = vec![task(1, "Editor", true), task(2, "Browser", false)];
        let mut model = model_with(tasks.clone(), 400.0);

        // Hovering the unfocused tiled button records hover for painting.
        let move_effects = model.mouse_move(388.0, 15.0, false);
        assert!(move_effects.notify);
        assert_eq!(model.hovered_task, Some(2));

        // Clicking the far-right 24px region (376..400) dispatches split only.
        let effects = click(&mut model, 388.0, 15.0, Modifiers::none());
        assert_sent(&effects, &[(Service::Desktop, "split-right", "2")]);
        assert!(model.feedback.is_none());

        // Shift anywhere on the button keeps the original screen pairing.
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        for (down, up) in [(shift, Modifiers::none()), (Modifiers::none(), shift)] {
            model.mouse_down_left(388.0, 15.0, down, 1);
            let effects = model.mouse_up_left(388.0, 15.0, up, 1, false);
            assert_sent(&effects, &[(Service::Desktop, "split", "2")]);
        }

        // The rest of the button still performs a plain focus click.
        let effects = click(&mut model, 250.0, 15.0, Modifiers::none());
        assert_sent(&effects, &[(Service::Desktop, "focus", "2")]);

        // Mismatched down/up regions cancel instead of splitting or focusing.
        let mut mismatch1 = model_with(tasks.clone(), 400.0);
        mismatch1.mouse_down_left(388.0, 15.0, Modifiers::none(), 1);
        let effects = mismatch1.mouse_up_left(250.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());
        assert!(mismatch1.feedback.is_none());

        let mut mismatch2 = model_with(tasks.clone(), 400.0);
        mismatch2.mouse_down_left(250.0, 15.0, Modifiers::none(), 1);
        let effects = mismatch2.mouse_up_left(388.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());

        // Reused split validation rejects with the same explanations and no
        // command when the glyph region is clicked on an invalid pair.
        let mut ws_tasks = tasks.clone();
        ws_tasks[1].workspace = 2;
        let mut ws = model_with(ws_tasks, 400.0);
        let effects = click(&mut ws, 388.0, 15.0, Modifiers::none());
        assert!(sent(&effects).is_empty());
        assert_eq!(
            ws.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Both windows must be on the same workspace")
        );

        let mut stack_tasks = vec![
            task(1, "Editor", true),
            task(2, "Stack A", false),
            task(3, "Stack B", false),
        ];
        stack_tasks[1].actions.split = SplitSupport::Stacked;
        stack_tasks[2].actions.split = SplitSupport::Stacked;
        let mut stack = model_with(stack_tasks, 600.0);
        // Button 2 spans 200..400; glyph region is 376..400.
        let effects = click(&mut stack, 388.0, 15.0, Modifiers::none());
        assert!(sent(&effects).is_empty());
        assert_eq!(
            stack.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Stacked windows cannot be split")
        );

        // Tiny targets have no glyph region, so the far-right click falls back
        // to a normal focus click.
        let mut tiny = glyph_model(tasks, 94.0, 47);
        let effects = click(&mut tiny, 90.0, 15.0, Modifiers::none());
        assert_sent(&effects, &[(Service::Desktop, "focus", "2")]);
    }

    #[test]
    fn drag_starting_on_split_glyph_preserves_drag() {
        let tasks = vec![task(1, "Editor", true), task(2, "Browser", false)];
        let mut model = model_with(tasks, 400.0);
        model.mouse_move(388.0, 15.0, false);
        assert_eq!(model.hovered_task, Some(2));

        // Down on the glyph region of unfocused task 2, then drag toward the
        // right edge of focused task 1 (x 150 -> After).
        model.mouse_down_left(388.0, 15.0, Modifiers::none(), 1);
        assert!(model.drag.as_ref().is_some_and(|drag| drag.glyph_down));
        let effects = model.mouse_move(150.0, 15.0, false);
        assert!(effects.notify);
        assert!(model.drag.as_ref().is_some_and(|drag| drag.active));
        assert_eq!(
            model.drag.as_ref().and_then(|drag| drag.drop),
            Some(DropTarget {
                dest_id: 1,
                zone: DropZone::After
            })
        );
        let effects = model.mouse_up_left(150.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "move-after", "2,1")]);
        assert!(model.feedback.is_none());
    }

    #[test]
    fn hover_clears_on_leave_and_sync_removal() {
        let tasks = vec![task(1, "Editor", true), task(2, "Browser", false)];
        let mut model = model_with(tasks, 400.0);
        model.mouse_move(388.0, 15.0, false);
        assert_eq!(model.hovered_task, Some(2));
        let effects = model.cancel_external();
        assert!(effects.notify);
        assert_eq!(model.hovered_task, None);

        model.mouse_move(388.0, 15.0, false);
        assert_eq!(model.hovered_task, Some(2));
        let sync = model.sync(
            screen(vec![task(1, "Editor", true)]),
            Arc::new(Config::default()),
        );
        assert!(sync.changed);
        assert_eq!(model.hovered_task, None);
    }

    #[test]
    fn default_no_optional_actions_keep_focus_close_menu_and_external_focus() {
        let tasks = vec![plain_task(1, "A", true), plain_task(2, "B", false)];

        // Ordinary click focuses an unfocused task; clicking the focused task
        // neither cycles nor schedules a deferred cycle.
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 250.0, 15.0, Modifiers::none());
        assert_sent(&effects, &[(Service::Desktop, "focus", "2")]);
        assert!(effects.schedule_cycle.is_none());

        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 50.0, 15.0, Modifiers::none());
        assert!(sent(&effects).is_empty());
        assert!(effects.schedule_cycle.is_none());
        assert!(model.pending_cycle.is_none());

        // Double click never maximizes; an unfocused target still gets the
        // ordinary focus click, and a focused target dispatches nothing.
        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(250.0, 15.0, Modifiers::none(), 2);
        let effects = model.mouse_up_left(250.0, 15.0, Modifiers::none(), 2, false);
        assert_sent(&effects, &[(Service::Desktop, "focus", "2")]);

        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 2);
        let effects = model.mouse_up_left(50.0, 15.0, Modifiers::none(), 2, false);
        assert!(sent(&effects).is_empty());
        assert!(effects.schedule_cycle.is_none());

        // Shift+click never sends a split command and explains the rejection.
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 250.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Splitting is not supported")
        );

        // No glyph is offered; the far-right region is an ordinary focus click
        // and right-click there opens the common window menu.
        let layout = compute_layout(400.0, 30.0, &tasks, None, 80.0, 0.0);
        assert!(split_glyph_rect(&layout, &tasks, &layout.buttons[1]).is_none());
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 388.0, 15.0, Modifiers::none());
        assert_sent(&effects, &[(Service::Desktop, "focus", "2")]);
        let effects = model.mouse_down_aux(388.0, 15.0, MouseButton::Right);
        assert_eq!(panels(&effects), vec!["window-2".to_string()]);

        // Close, window menu and external-drag focus remain common.
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = model.mouse_down_aux(250.0, 15.0, MouseButton::Middle);
        assert_sent(&effects, &[(Service::Desktop, "close", "2")]);
        let effects = model.mouse_move(250.0, 15.0, true);
        let (token, _) = effects.schedule_external.expect("external focus timer");
        let (action, _) = model.fire_external(token, true, Some((250.0, 15.0)));
        match action {
            Some((Action::Send(cmd), _)) => {
                assert_eq!(cmd.service, Service::Desktop);
                assert_eq!(cmd.verb, "focus");
                assert_eq!(cmd.target, "2");
            }
            _ => panic!("external hover should focus"),
        }

        // Dragging offers no preview and dispatches no reorder or stack.
        let mut model = model_with(tasks, 400.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(390.0, 15.0, false);
        assert!(model.drag.as_ref().is_some_and(|drag| drag.active));
        assert!(model.drag.as_ref().unwrap().drop.is_none());
        let effects = model.mouse_up_left(390.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());
    }

    #[test]
    fn split_capabilities_gate_glyph_and_both_participants() {
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };

        // Target Unsupported: no glyph and no split command even though the
        // focused window supports splitting.
        let mut tasks = vec![task(1, "Focused", true), task(2, "Target", false)];
        tasks[1].actions.split = SplitSupport::Unsupported;
        let layout = compute_layout(400.0, 30.0, &tasks, None, 80.0, 0.0);
        assert!(split_glyph_rect(&layout, &tasks, &layout.buttons[1]).is_none());
        let mut model = model_with(tasks, 400.0);
        let effects = click(&mut model, 260.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Splitting is not supported")
        );

        // Source Unsupported: an Available target still gets no glyph and no
        // split command.
        let mut tasks = vec![task(1, "Focused", true), task(2, "Target", false)];
        tasks[0].actions.split = SplitSupport::Unsupported;
        let layout = compute_layout(400.0, 30.0, &tasks, None, 80.0, 0.0);
        assert!(split_glyph_rect(&layout, &tasks, &layout.buttons[1]).is_none());
        let mut model = model_with(tasks, 400.0);
        let effects = click(&mut model, 260.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Splitting is not supported")
        );

        // Stacked on either side keeps the glyph so the user gets the existing
        // explanation, even when the stacked sibling is hidden.
        for stacked_index in [0usize, 1usize] {
            let mut tasks = vec![task(1, "Focused", true), task(2, "Target", false)];
            tasks[stacked_index].actions.split = SplitSupport::Stacked;
            let layout = compute_layout(400.0, 30.0, &tasks, None, 80.0, 0.0);
            assert!(split_glyph_rect(&layout, &tasks, &layout.buttons[1]).is_some());
            let mut model = model_with(tasks, 400.0);
            let effects = click(&mut model, 260.0, 15.0, shift);
            assert!(sent(&effects).is_empty());
            assert_eq!(
                model.feedback.as_ref().map(|f| f.text.as_str()),
                Some("Stacked windows cannot be split")
            );
        }

        // Unknown on either side rejects safely without dispatching a command.
        for unknown_index in [0usize, 1usize] {
            let mut tasks = vec![task(1, "Focused", true), task(2, "Target", false)];
            tasks[unknown_index].actions.split = SplitSupport::Unknown;
            let layout = compute_layout(400.0, 30.0, &tasks, None, 80.0, 0.0);
            assert!(split_glyph_rect(&layout, &tasks, &layout.buttons[1]).is_some());
            let mut model = model_with(tasks, 400.0);
            let effects = click(&mut model, 260.0, 15.0, shift);
            assert!(sent(&effects).is_empty());
            assert_eq!(
                model.feedback.as_ref().map(|f| f.text.as_str()),
                Some("Cannot split windows with unknown layout")
            );
        }

        // Both Available splits normally.
        let mut model = model_with(
            vec![task(1, "Focused", true), task(2, "Target", false)],
            400.0,
        );
        let effects = click(&mut model, 260.0, 15.0, shift);
        assert_sent(&effects, &[(Service::Desktop, "split", "2")]);
    }

    #[test]
    fn maximize_only_task_recognizes_two_single_clicks_without_cycling() {
        let mut floating = plain_task(1, "A", true);
        floating.floating = true;
        floating.actions.maximize = true;
        let mut model = model_with(vec![floating.clone()], 400.0);
        let first = click(&mut model, 40.0, 15.0, Modifiers::none());
        let (token, _) = first.schedule_cycle.unwrap();
        model.sync(screen(vec![floating.clone()]), Arc::new(Config::default()));
        let second = click(&mut model, 40.0, 15.0, Modifiers::none());
        assert_sent(&second, &[(Service::Desktop, "maximize", "1")]);
        assert!(model.fire_cycle(token).is_none());

        let single = click(&mut model, 40.0, 15.0, Modifiers::none());
        assert!(model.fire_cycle(single.schedule_cycle.unwrap().0).is_none());

        // Newly available actions must not retroactively change a click.
        let single = click(&mut model, 40.0, 15.0, Modifiers::none());
        let (token, _) = single.schedule_cycle.unwrap();
        floating.actions.cycle = true;
        model.sync(screen(vec![floating]), Arc::new(Config::default()));
        assert!(model.fire_cycle(token).is_none());
    }

    #[test]
    fn maximize_flag_blocks_only_maximize_and_keeps_focus_and_cycle() {
        let mut tasks = vec![task(1, "A", true), task(2, "B", false)];
        tasks[0].actions.maximize = false;
        tasks[1].actions.maximize = false;

        // Platform double click on the focused window does not maximize; with
        // cycle still available it behaves like an ordinary focused click.
        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 2);
        let effects = model.mouse_up_left(50.0, 15.0, Modifiers::none(), 2, false);
        assert!(sent(&effects).is_empty());
        let (token, _) = effects.schedule_cycle.expect("cycle still deferred");
        let (action, _) = model.fire_cycle(token).expect("cycle fires");
        match action {
            Action::Send(cmd) => assert_eq!(cmd.verb, "cycle"),
            _ => panic!("expected cycle send"),
        }

        // Two separate clicks on the focused window do not maximize either;
        // the second press cancels the first timer and defers a fresh cycle.
        let mut model = model_with(tasks.clone(), 400.0);
        let first = click(&mut model, 50.0, 15.0, Modifiers::none());
        let (first_token, _) = first.schedule_cycle.expect("first deferred cycle");
        let down = model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        assert!(down.cancel_cycle);
        let up = model.mouse_up_left(50.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&up).is_empty());
        assert!(model.fire_cycle(first_token).is_none());
        let (second_token, _) = up.schedule_cycle.expect("second deferred cycle");
        assert!(model.fire_cycle(second_token).is_some());

        // Double click on an unfocused window still focuses it.
        let mut model = model_with(tasks, 400.0);
        model.mouse_down_left(250.0, 15.0, Modifiers::none(), 2);
        let effects = model.mouse_up_left(250.0, 15.0, Modifiers::none(), 2, false);
        assert_sent(&effects, &[(Service::Desktop, "focus", "2")]);
    }

    #[test]
    fn drag_capabilities_honor_both_source_and_target() {
        let base = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];

        // Source lacks reorder: edge drops produce no preview or command, but
        // the shared stack capability still allows a stack drop.
        let mut tasks = base.clone();
        tasks[0].actions.reorder = false;
        let mut model = model_with(tasks.clone(), 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(210.0, 15.0, false);
        assert!(model.drag.as_ref().unwrap().drop.is_none());
        let effects = model.mouse_up_left(210.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());

        let mut model = model_with(tasks, 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(250.0, 15.0, false);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::Stack
            })
        );
        let effects = model.mouse_up_left(250.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "stack", "1,3")]);

        // Target lacks reorder: edge drops are rejected even though the source
        // supports reordering.
        let mut tasks = base.clone();
        tasks[2].actions.reorder = false;
        let mut model = model_with(tasks, 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(290.0, 15.0, false);
        assert!(model.drag.as_ref().unwrap().drop.is_none());
        let effects = model.mouse_up_left(290.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());

        // Target lacks stack: middle drops are rejected; edges still reorder.
        let mut tasks = base.clone();
        tasks[2].actions.stack = false;
        let mut model = model_with(tasks, 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(250.0, 15.0, false);
        assert!(model.drag.as_ref().unwrap().drop.is_none());
        model.mouse_move(290.0, 15.0, false);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::After
            })
        );
        let effects = model.mouse_up_left(290.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&effects, &[(Service::Desktop, "move-after", "1,3")]);

        // Source lacks stack: middle drops are rejected even with reorder.
        let mut tasks = base;
        tasks[0].actions.stack = false;
        let mut model = model_with(tasks, 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(250.0, 15.0, false);
        assert!(model.drag.as_ref().unwrap().drop.is_none());
        let effects = model.mouse_up_left(250.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&effects).is_empty());
    }

    #[test]
    fn capability_withdrawal_and_stale_timers_do_not_dispatch() {
        let config = Arc::new(Config::default());
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let tasks = vec![task(1, "A", true), task(2, "B", false)];

        // Deferred cycle: withdrawing cycle support cancels the timer and the
        // stale token cannot dispatch.
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 50.0, 15.0, Modifiers::none());
        let (token, _) = effects.schedule_cycle.expect("deferred cycle");
        let mut withdrawn = tasks.clone();
        withdrawn[0].actions.cycle = false;
        let sync = model.sync(screen(withdrawn), config.clone());
        assert!(sync.cancel_cycle);
        assert!(model.pending_cycle.is_none());
        assert!(model.fire_cycle(token).is_none());

        // A vanished pending task cancels its timer as well.
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 50.0, 15.0, Modifiers::none());
        let (token, _) = effects.schedule_cycle.expect("deferred cycle");
        let sync = model.sync(screen(vec![task(2, "B", false)]), config.clone());
        assert!(sync.cancel_cycle);
        assert!(model.fire_cycle(token).is_none());

        // Double-click press captured while maximize was available: if
        // maximize is withdrawn before release, no maximize is sent.
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 50.0, 15.0, Modifiers::none());
        let (token, _) = effects.schedule_cycle.expect("deferred cycle");
        let down = model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        assert!(down.cancel_cycle);
        let mut withdrawn = tasks.clone();
        withdrawn[0].actions.maximize = false;
        withdrawn[0].actions.cycle = false;
        model.sync(screen(withdrawn), config.clone());
        let up = model.mouse_up_left(50.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&up).is_empty());
        assert!(model.fire_cycle(token).is_none());

        // Pending cycle followed by a click on another window: if the old
        // task lost cycle support, no cycle is dispatched for it.
        let mut model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut model, 50.0, 15.0, Modifiers::none());
        let (token, _) = effects.schedule_cycle.expect("deferred cycle");
        let mut withdrawn = tasks.clone();
        withdrawn[0].actions.cycle = false;
        model.screen = screen(withdrawn);
        let effects = click(&mut model, 250.0, 15.0, Modifiers::none());
        assert_sent(&effects, &[(Service::Desktop, "focus", "2")]);
        assert!(effects.cancel_cycle);
        assert!(model.fire_cycle(token).is_none());

        // Split gesture pressed while Available, withdrawn before release:
        // no split command.
        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(260.0, 15.0, shift, 1);
        let mut withdrawn = tasks.clone();
        withdrawn[1].actions.split = SplitSupport::Unsupported;
        model.sync(screen(withdrawn), config.clone());
        let up = model.mouse_up_left(260.0, 15.0, shift, 1, false);
        assert!(sent(&up).is_empty());
        assert_eq!(
            model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Splitting is not supported")
        );

        // Downgrading to Stacked before release gives the stacked explanation.
        let mut model = model_with(tasks.clone(), 400.0);
        model.mouse_down_left(260.0, 15.0, shift, 1);
        let mut withdrawn = tasks.clone();
        withdrawn[1].actions.split = SplitSupport::Stacked;
        model.sync(screen(withdrawn), config.clone());
        let up = model.mouse_up_left(260.0, 15.0, shift, 1, false);
        assert!(sent(&up).is_empty());
        assert_eq!(
            model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Stacked windows cannot be split")
        );

        // Right press on the glyph while Available, withdrawn before release:
        // neither split-below nor the regular window menu is dispatched.
        let mut model = model_with(tasks.clone(), 400.0);
        let down = model.mouse_down_aux(388.0, 15.0, MouseButton::Right);
        assert!(down.actions.is_empty());
        let mut withdrawn = tasks.clone();
        withdrawn[1].actions.split = SplitSupport::Unsupported;
        model.sync(screen(withdrawn), config.clone());
        let up = model.mouse_up_right(388.0, 15.0);
        assert!(up.actions.is_empty());
        assert!(model.feedback.is_none());

        // Drag preview is cancelled when the drop capability is withdrawn, and
        // release does not dispatch the withdrawn action.
        let drag_tasks = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        let mut model = model_with(drag_tasks.clone(), 300.0);
        model.mouse_down_left(50.0, 15.0, Modifiers::none(), 1);
        model.mouse_move(250.0, 15.0, false);
        assert_eq!(
            model.drag.as_ref().unwrap().drop,
            Some(DropTarget {
                dest_id: 3,
                zone: DropZone::Stack
            })
        );
        let mut withdrawn = drag_tasks;
        withdrawn[2].actions.stack = false;
        let sync = model.sync(screen(withdrawn), config.clone());
        assert!(sync.changed);
        assert!(model.drag.is_none());
        let up = model.mouse_up_left(250.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&up).is_empty());
    }

    #[test]
    fn split_gestures_cancel_if_focus_changes_between_press_and_release() {
        let tasks = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        let config = Arc::new(Config::default());

        // Glyph gesture: press on B while A is focused, switch focus to C,
        // then release on B's glyph -> must not split B with C.
        let mut glyph_model = model_with(tasks.clone(), 600.0);
        glyph_model.mouse_move(388.0, 15.0, false);
        let down = glyph_model.mouse_down_left(388.0, 15.0, Modifiers::none(), 1);
        assert!(!down.cancel_cycle);
        assert!(glyph_model.drag.as_ref().is_some_and(|d| d.glyph_down));
        let mut focus_c = screen_with_epoch(tasks.clone(), 0);
        focus_c.global_focus = Some(3);
        focus_c.tasks[0].focused = false;
        focus_c.tasks[2].focused = true;
        glyph_model.sync(focus_c, config.clone());
        let up = glyph_model.mouse_up_left(388.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&up).is_empty());
        assert_eq!(
            glyph_model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Focus changed before split")
        );

        // Shift gesture: press Shift on B while A is focused, switch focus to
        // C (even via Screen.global_focus alone), release -> cancelled.
        let mut shift_model = model_with(tasks.clone(), 600.0);
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        shift_model.mouse_down_left(300.0, 15.0, shift, 1);
        let mut focus_c = screen_with_epoch(tasks.clone(), 0);
        focus_c.global_focus = Some(3);
        shift_model.sync(focus_c, config.clone());
        let up = shift_model.mouse_up_left(300.0, 15.0, shift, 1, false);
        assert!(sent(&up).is_empty());
        assert_eq!(
            shift_model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Focus changed before split")
        );

        // Focus that changes away and back during the press still cancels.
        let mut round_trip = model_with(tasks.clone(), 600.0);
        round_trip.mouse_move(388.0, 15.0, false);
        round_trip.mouse_down_left(388.0, 15.0, Modifiers::none(), 1);
        let mut focus_c = screen_with_epoch(tasks.clone(), 0);
        focus_c.global_focus = Some(3);
        focus_c.tasks[0].focused = false;
        focus_c.tasks[2].focused = true;
        round_trip.sync(focus_c, config.clone());
        round_trip.sync(screen(tasks), config);
        let up = round_trip.mouse_up_left(388.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&up).is_empty());
        assert_eq!(
            round_trip.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Focus changed before split")
        );
    }

    #[test]
    fn stacked_capability_refuses_splits_for_either_participant() {
        // Stacked encodes a column with hidden siblings; no sibling task is
        // required for the rejection.
        let mut stacked_target = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        stacked_target[1].actions.split = SplitSupport::Stacked;
        let tasks = stacked_target;

        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        // Shift+click on the visible first tile with a hidden stacked sibling.
        let mut model = model_with(tasks.clone(), 600.0);
        let effects = click(&mut model, 300.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Stacked windows cannot be split")
        );

        // Glyph click uses the same stacked validation and never falls back to
        // plain focus.
        let mut glyph = model_with(tasks.clone(), 600.0);
        glyph.mouse_move(388.0, 15.0, false);
        let effects = click(&mut glyph, 388.0, 15.0, Modifiers::none());
        assert!(sent(&effects).is_empty());
        assert_eq!(
            glyph.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Stacked windows cannot be split")
        );

        // A stacked focused participant also refuses splitting with a normal
        // unfocused tile.
        let mut stacked_focus = tasks;
        stacked_focus[1].actions.split = SplitSupport::Available;
        stacked_focus[0].actions.split = SplitSupport::Stacked;
        let mut focus_model = model_with(stacked_focus.clone(), 600.0);
        let effects = click(&mut focus_model, 300.0, 15.0, shift);
        assert!(sent(&effects).is_empty());
        assert_eq!(
            focus_model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Stacked windows cannot be split")
        );

        let mut focus_glyph = model_with(stacked_focus, 600.0);
        focus_glyph.mouse_move(388.0, 15.0, false);
        let effects = click(&mut focus_glyph, 388.0, 15.0, Modifiers::none());
        assert!(sent(&effects).is_empty());
        assert_eq!(
            focus_glyph.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Stacked windows cannot be split")
        );
    }

    #[test]
    fn split_cancels_deferred_cycle_both_gestures() {
        let tasks = vec![task(1, "A", true), task(2, "B", false)];
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };

        // Shift+click split after clicking focused A.
        let mut shift_model = model_with(tasks.clone(), 400.0);
        let effects = click(&mut shift_model, 40.0, 15.0, Modifiers::none());
        let (token, _) = effects.schedule_cycle.expect("deferred cycle");
        let down = shift_model.mouse_down_left(260.0, 15.0, shift, 1);
        assert!(down.cancel_cycle);
        assert!(shift_model.pending_cycle.is_none());
        let up = shift_model.mouse_up_left(260.0, 15.0, shift, 1, false);
        let commands = sent_commands(&up);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].verb, "split");
        assert_eq!(commands[0].target, "2");
        assert_eq!(commands[0].input, "1");
        assert!(shift_model.fire_cycle(token).is_none());
        assert!(shift_model.pending_cycle.is_none());

        // Hover glyph split after clicking focused A.
        let mut glyph_model = model_with(tasks, 400.0);
        let effects = click(&mut glyph_model, 40.0, 15.0, Modifiers::none());
        let (token, _) = effects.schedule_cycle.expect("deferred cycle");
        glyph_model.mouse_move(388.0, 15.0, false);
        let down = glyph_model.mouse_down_left(388.0, 15.0, Modifiers::none(), 1);
        assert!(down.cancel_cycle);
        assert!(glyph_model.pending_cycle.is_none());
        let up = glyph_model.mouse_up_left(388.0, 15.0, Modifiers::none(), 1, false);
        let commands = sent_commands(&up);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].verb, "split-right");
        assert_eq!(commands[0].target, "2");
        assert_eq!(commands[0].input, "1");
        assert!(glyph_model.fire_cycle(token).is_none());
        assert!(glyph_model.pending_cycle.is_none());
    }

    #[test]
    fn coalesced_focus_revision_change_invalidates_split_and_keeps_scroll() {
        let tasks = vec![task(1, "A", true), task(2, "B", false), task(3, "C", false)];
        let config = Arc::new(Config::default());
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };

        // Glyph press while A focused, coalesced A->C->A publish (same final
        // focused ID A, bumped focus_revision) -> release must not split.
        let mut glyph = model_with(tasks.clone(), 600.0);
        glyph.mouse_move(388.0, 15.0, false);
        glyph.mouse_down_left(388.0, 15.0, Modifiers::none(), 1);
        let mut coalesced = screen(tasks.clone());
        coalesced.focus_revision = 1;
        let sync = glyph.sync(coalesced, config.clone());
        assert!(sync.changed);
        let up = glyph.mouse_up_left(388.0, 15.0, Modifiers::none(), 1, false);
        assert!(sent(&up).is_empty());
        assert_eq!(
            glyph.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Focus changed before split")
        );

        // A fresh press after the revision change can split normally.
        glyph.mouse_down_left(388.0, 15.0, Modifiers::none(), 1);
        let up = glyph.mouse_up_left(388.0, 15.0, Modifiers::none(), 1, false);
        assert_sent(&up, &[(Service::Desktop, "split-right", "2")]);

        // Shift gesture is invalidated by the same coalesced revision bump.
        let mut shift_model = model_with(tasks, 600.0);
        shift_model.mouse_down_left(300.0, 15.0, shift, 1);
        let mut coalesced = screen(vec![
            task(1, "A", true),
            task(2, "B", false),
            task(3, "C", false),
        ]);
        coalesced.focus_revision = 9;
        shift_model.sync(coalesced, config.clone());
        let up = shift_model.mouse_up_left(300.0, 15.0, shift, 1, false);
        assert!(sent(&up).is_empty());
        assert_eq!(
            shift_model.feedback.as_ref().map(|f| f.text.as_str()),
            Some("Focus changed before split")
        );

        // Focus revision change without an ID change must not pull a manually
        // scrolled overflowing strip back to the focused button.
        let overflow: Vec<Task> = (1..=8).map(|id| task(id, "W", id == 1)).collect();
        let mut scrolled = model_with_epoch(overflow.clone(), 300.0, 0);
        scrolled.scroll_wheel(200.0);
        assert_eq!(scrolled.scroll, 200.0);
        let mut revised = screen_with_epoch(overflow, 0);
        revised.focus_revision = 3;
        let sync = scrolled.sync(revised, config);
        assert!(sync.changed);
        assert_eq!(scrolled.scroll, 200.0);
        assert!(!scrolled.reveal_pending);
    }
}
