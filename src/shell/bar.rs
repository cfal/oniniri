//! Bar surface view: composes Strip with the right-hand modules, errors and
//! per-surface Wayland idle inhibitor.

use crate::model::{Action, Config, Dispatch, Icon, IconView, Item, Screen, Snapshot};
use crate::shell::content::{self, collect_errors, visible_modules};
use crate::shell::layout::{
    BAR_FONT_PX, INDICATOR_DOT_PX, INDICATOR_GAP_PX, MODULE_PADDING_X, OVERFLOW_KEY, SPEED_FONT_PX,
    SPEED_LINE_HEIGHT_PX, SPEED_MODULE_WIDTH, SPEED_TEXT_WIDTH_PX, module_icon_width,
};
use crate::shell::overflow::{
    OVERFLOW_BUTTON_TEXT, OverflowPlan, bar_item_shows_text, inline_icon_gap, shows_on_indicator,
};
use crate::shell::theme::{
    INDICATOR_ON_GREEN, bar_background, default_text, error_colors, item_background,
    item_foreground,
};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Div, Font, FontFallbacks, FontFeatures, MouseButton, MouseDownEvent,
    MouseExitEvent, MouseMoveEvent, Render, ScrollDelta, ScrollEvent, Stateful, TextSystem, Window,
    div, font, px, rgb,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;

pub type ModuleCenters = Rc<RefCell<HashMap<u64, HashMap<String, f32>>>>;
pub type IdleStatuses = Rc<RefCell<HashMap<u64, content::IdleStatus>>>;

pub fn ui_font() -> Font {
    let mut font = font("Noto Sans");
    font.fallbacks = Some(FontFallbacks::from_fonts(vec![
        "Font Awesome 7 Free".to_string(),
        "Font Awesome 7 Brands".to_string(),
    ]));
    font
}

pub(super) fn measure_text(system: &TextSystem, text: &str, font_size: f32) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let font = ui_font();
    let font_id = system.resolve_font(&font);
    let mut width = 0.0;
    for ch in text.chars() {
        if ch.is_whitespace() {
            width += font_size * 0.3;
            continue;
        }
        let measured = system.layout_width(font_id, px(font_size), ch).as_f32();
        width += if measured > 0.0 {
            measured
        } else {
            font_size * 0.6
        };
    }
    width
}

pub(super) struct BarSurface {
    strip: gpui::Entity<crate::strip::Strip>,
    config: Arc<Config>,
    screen: Screen,
    modules: BTreeMap<String, Vec<Item>>,
    errors: Vec<String>,
    idle_enabled: bool,
    // Field order matters: the inhibitor drops before the display-bound cache.
    inhibitor: Option<crate::idle::Inhibitor>,
    idle_cache: Option<crate::idle::IdleCache>,
    idle_attempted: bool,
    idle_retry_seen: u64,
    idle_error: Option<String>,
    dispatch: Dispatch,
    icons: IconView,
    module_centers: ModuleCenters,
    idle_statuses: IdleStatuses,
    output_key: u64,
    bar_height: u32,
    command_error: Option<String>,
    plan: OverflowPlan,
}

impl BarSurface {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        screen: Screen,
        config: Arc<Config>,
        dispatch: Dispatch,
        icons: IconView,
        snapshot: &Snapshot,
        idle_enabled: bool,
        idle_retry: u64,
        output_key: u64,
        module_centers: ModuleCenters,
        idle_statuses: IdleStatuses,
        plan: OverflowPlan,
        cx: &mut Context<Self>,
    ) -> Self {
        let modules = visible_modules(snapshot, &config);
        let errors = collect_errors(snapshot);
        let strip = cx.new(|cx| {
            crate::strip::Strip::new(
                screen.clone(),
                config.clone(),
                dispatch.clone(),
                icons.clone(),
                cx,
            )
        });
        let bar_height = config.bar.height;
        Self {
            strip,
            config,
            screen,
            modules,
            errors,
            idle_enabled,
            inhibitor: None,
            idle_cache: None,
            idle_attempted: false,
            idle_retry_seen: idle_retry,
            idle_error: None,
            dispatch,
            icons,
            module_centers,
            idle_statuses,
            output_key,
            bar_height,
            command_error: None,
            plan,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync(
        &mut self,
        screen: Screen,
        config: Arc<Config>,
        snapshot: &Snapshot,
        idle_enabled: bool,
        idle_retry: u64,
        command_error: Option<&str>,
        plan: OverflowPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_modules = visible_modules(snapshot, &config);
        let new_errors = collect_errors(snapshot);
        let new_command_error = command_error.map(str::to_string);
        let config_changed = self.config != config;
        let screen_changed = self.screen != screen;
        let modules_changed = self.modules != new_modules;
        let errors_changed = self.errors != new_errors;
        let idle_state_changed = self.idle_enabled != idle_enabled;
        let command_error_changed = self.command_error != new_command_error;
        let plan_changed = self.plan != plan;
        let old_idle_error = self.idle_error.clone();

        self.modules = new_modules;
        self.errors = new_errors;
        self.command_error = new_command_error;
        self.idle_enabled = idle_enabled;
        self.plan = plan;

        if config_changed {
            let new_height = config.bar.height;
            if new_height != self.bar_height {
                self.bar_height = new_height;
                let height = new_height.max(1) as f32;
                window.set_exclusive_zone(px(height));
                let width = f32::from(window.viewport_size().width).max(1.0);
                window.resize(gpui::size(px(width), px(height)));
            }
        }

        let strip_screen = screen.clone();
        let strip_config = config.clone();
        self.screen = screen;
        self.config = config;

        self.apply_idle(idle_enabled, idle_retry, window);
        self.publish_idle_status();
        let idle_error_changed = self.idle_error != old_idle_error;

        if screen_changed || config_changed {
            self.strip.update(cx, |strip, cx| {
                strip.sync(strip_screen, strip_config, cx);
            });
        }

        if screen_changed
            || config_changed
            || modules_changed
            || errors_changed
            || idle_state_changed
            || idle_error_changed
            || command_error_changed
            || plan_changed
        {
            cx.notify();
        }
    }

    fn publish_idle_status(&self) {
        self.idle_statuses.borrow_mut().insert(
            self.output_key,
            content::IdleStatus {
                active: self.inhibitor.is_some(),
                error: self.idle_error.clone(),
            },
        );
    }

    fn apply_idle(&mut self, enabled: bool, idle_retry: u64, window: &mut Window) {
        if idle_retry != self.idle_retry_seen {
            self.idle_retry_seen = idle_retry;
            // An explicit retry after a failed creation must be able to attempt
            // again instead of becoming a dead click.
            self.idle_attempted = false;
        }
        // The Power panel toggle is usable via ctl/Quick Settings even when
        // Power is omitted from the bar configuration.
        let should_inhibit = enabled;
        if !should_inhibit {
            // Dropping the inhibitor releases it; keep the cache across toggles
            // and module removal for the lifetime of this surface.
            self.inhibitor = None;
            self.idle_error = None;
            self.idle_attempted = false;
            return;
        }
        if self.idle_attempted {
            return;
        }
        self.idle_attempted = true;
        if self.idle_cache.is_none() {
            match crate::idle::IdleCache::new(window) {
                Ok(cache) => self.idle_cache = Some(cache),
                Err(error) => {
                    self.inhibitor = None;
                    self.idle_error = Some(format!("Idle inhibitor unavailable: {error}"));
                    return;
                }
            }
        }
        let result = self.idle_cache.as_ref().map(|cache| cache.inhibit(window));
        match result {
            Some(Ok(inhibitor)) => {
                self.inhibitor = Some(inhibitor);
                self.idle_error = None;
            }
            Some(Err(error)) => {
                self.inhibitor = None;
                self.idle_error = Some(format!("Idle inhibitor unavailable: {error}"));
            }
            None => {
                self.inhibitor = None;
                self.idle_error = Some("Idle inhibitor unavailable".to_string());
            }
        }
    }

    fn render_item(
        &self,
        module: &str,
        item: &Item,
        index: usize,
        font_size: f32,
        cx: &mut App,
    ) -> AnyElement {
        render_bar_item(
            &self.config,
            &self.dispatch,
            &self.icons,
            &self.module_centers,
            self.output_key,
            module,
            item,
            index,
            font_size,
            cx,
        )
    }
}

impl Render for BarSurface {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut children: Vec<AnyElement> = Vec::new();

        let mut errors = self.errors.clone();
        if let Some(command_error) = &self.command_error
            && !errors.iter().any(|error| error == command_error)
        {
            errors.push(command_error.clone());
        }
        if let Some(idle_error) = &self.idle_error
            && !errors.iter().any(|error| error == idle_error)
        {
            errors.push(idle_error.clone());
        }
        if !errors.is_empty() {
            let (bg, fg) = error_colors(&self.config);
            let error_item = Item {
                id: "error".to_string(),
                text: "ERROR".to_string(),
                tooltip: errors.join("\n"),
                background: Some(bg),
                foreground: Some(fg),
                left: Action::Panel("main".to_string()),
                ..Default::default()
            };
            children.push(self.render_item("error", &error_item, 0, 12.0, cx));
        }

        let visible = self.plan.visible.clone();
        for name in &visible {
            if let Some(items) = self.modules.get(name) {
                for (index, item) in items.iter().enumerate() {
                    if item_is_empty(item) {
                        continue;
                    }
                    let font_size = if name == "speed" {
                        SPEED_FONT_PX
                    } else {
                        BAR_FONT_PX
                    };
                    children.push(self.render_item(name, item, index, font_size, cx));
                }
            }
        }
        if self.plan.overflow {
            let overflow_item = Item {
                id: "overflow".to_string(),
                text: OVERFLOW_BUTTON_TEXT.to_string(),
                tooltip: "More modules".to_string(),
                left: Action::Panel(OVERFLOW_KEY.to_string()),
                ..Default::default()
            };
            children.push(self.render_item("overflow", &overflow_item, 0, BAR_FONT_PX, cx));
        }

        let bg = bar_background(&self.config);
        let fg = default_text(&self.config);
        div()
            .id("bar-root")
            .size_full()
            .flex()
            .flex_row()
            .items_center()
            .overflow_hidden()
            .bg(rgb(bg))
            .text_color(rgb(fg))
            .font(ui_font())
            .text_size(px(BAR_FONT_PX))
            .on_mouse_exit(cx.listener(|_this, _event: &MouseExitEvent, window, cx| {
                crate::shell::tooltip_pointer_leave(window, cx);
            }))
            .child(self.strip.clone())
            .child(
                div()
                    .id("right-modules")
                    .flex()
                    .flex_row()
                    .items_center()
                    .h_full()
                    .flex_shrink_0()
                    .children(children),
            )
    }
}

fn item_is_empty(item: &Item) -> bool {
    item.text.is_empty() && item.icon.is_none()
}

/// GPUI/Wayland reports positive wheel deltas for scrolling up.
fn scroll_direction(delta: &ScrollDelta) -> Option<bool> {
    let y = match delta {
        ScrollDelta::Pixels(point) => f32::from(point.y),
        ScrollDelta::Lines(point) => point.y,
    };
    if y > 0.0 {
        Some(true)
    } else if y < 0.0 {
        Some(false)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn render_bar_item(
    config: &Config,
    dispatch: &Dispatch,
    icons: &IconView,
    module_centers: &ModuleCenters,
    output_key: u64,
    module: &str,
    item: &Item,
    index: usize,
    font_size: f32,
    cx: &mut App,
) -> AnyElement {
    let bg = item_background(config, module, item);
    let fg = item_foreground(config, module, item);
    let actionable = [&item.left, &item.right, &item.middle, &item.up, &item.down]
        .iter()
        .any(|action| !matches!(action, Action::None));

    let icon_element = item
        .icon
        .as_ref()
        .map(|icon: &Icon| (icons)(icon, module_icon_width(module), cx));

    let mut button: Stateful<Div> = div()
        .id(gpui::ElementId::Name(
            format!("bar-{module}-{}-{index}", item.id).into(),
        ))
        .h_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .px(px(MODULE_PADDING_X))
        .flex_shrink_0()
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .font(ui_font())
        .text_size(px(font_size))
        .opacity(if actionable { 1.0 } else { 0.6 });

    if module == "speed" {
        // Constant outer width for both lines, matching SPEED_MODULE_WIDTH in
        // the overflow plan. Tabular digits keep the fixed right edge steady;
        // explicit nowrap prevents the two values from wrapping or clipping.
        button = button
            .w(px(SPEED_MODULE_WIDTH))
            .justify_end()
            .line_height(px(SPEED_LINE_HEIGHT_PX))
            .font_features(FontFeatures(Arc::new(vec![("tnum".to_string(), 1)])))
            .whitespace_nowrap();
    } else {
        button = button.whitespace_nowrap();
    }

    if actionable {
        button = button.cursor_pointer();
    }

    if bar_item_shows_text(module, item) {
        if module == "speed" {
            button = button.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .w(px(SPEED_TEXT_WIDTH_PX))
                    .text_right()
                    .whitespace_nowrap()
                    .child(item.text.clone()),
            );
        } else {
            button = button.child(item.text.clone());
        }
    }
    if let Some(icon_element) = icon_element {
        let gap = inline_icon_gap(module, item);
        if gap > 0.0 {
            button = button.child(
                div()
                    .ml(px(gap))
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .child(icon_element),
            );
        } else {
            button = button.child(icon_element);
        }
    }
    if shows_on_indicator(item) {
        button = button.child(
            div()
                .ml(px(INDICATOR_GAP_PX))
                .size(px(INDICATOR_DOT_PX))
                .rounded_full()
                .bg(rgb(INDICATOR_ON_GREEN))
                .flex_shrink_0(),
        );
    }

    if !item.tooltip.is_empty() {
        let tooltip = item.tooltip.clone();
        let move_tooltip = item.tooltip.clone();
        // Actual motion drives show requests too: after a window leave GPUI's
        // deferred hover listener can restore its cached hovered=true state on
        // a redraw while the pointer is outside, so re-entering the same item
        // may not emit another on_hover(true). on_mouse_move always runs for
        // real pointer input and keeps right-hand tooltips working.
        button = button
            .on_mouse_move(move |event: &MouseMoveEvent, window, cx| {
                let x = f32::from(event.position.x);
                crate::shell::tooltip(window, cx, Some(move_tooltip.clone()), x);
            })
            .on_hover(move |hovered: &bool, window, cx| {
                let x = f32::from(window.mouse_position().x);
                if *hovered {
                    crate::shell::tooltip(window, cx, Some(tooltip.clone()), x);
                } else {
                    crate::shell::tooltip(window, cx, None, x);
                }
            });
    }

    if !matches!(item.left, Action::None) {
        let dispatch = dispatch.clone();
        let action = item.left.clone();
        button = button.on_mouse_down(
            MouseButton::Left,
            move |event: &MouseDownEvent, window, cx| {
                dispatch(action.clone(), f32::from(event.position.x), window, cx);
            },
        );
    }

    if !matches!(item.right, Action::None) {
        let dispatch = dispatch.clone();
        let action = item.right.clone();
        button = button.on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                dispatch(action.clone(), f32::from(event.position.x), window, cx);
            },
        );
    }

    if !matches!(item.middle, Action::None) {
        let dispatch = dispatch.clone();
        let action = item.middle.clone();
        button = button.on_mouse_down(
            MouseButton::Middle,
            move |event: &MouseDownEvent, window, cx| {
                dispatch(action.clone(), f32::from(event.position.x), window, cx);
            },
        );
    }

    if !matches!(item.up, Action::None) || !matches!(item.down, Action::None) {
        let dispatch = dispatch.clone();
        let up = item.up.clone();
        let down = item.down.clone();
        button = button.on_scroll(move |event: &ScrollEvent, window, cx| {
            let x = f32::from(event.position.x);
            match scroll_direction(&event.delta) {
                Some(true) if !matches!(up, Action::None) => {
                    dispatch(up.clone(), x, window, cx);
                }
                Some(false) if !matches!(down, Action::None) => {
                    dispatch(down.clone(), x, window, cx);
                }
                _ => {}
            }
        });
    }

    let module_key = module.to_string();
    let item_id = item.id.clone();
    let centers = module_centers.clone();
    div()
        .flex()
        .flex_row()
        .items_center()
        .h_full()
        .flex_shrink_0()
        .on_children_prepainted(move |bounds, _, _| {
            if let Some(bounds) = bounds.first() {
                let center = f32::from(bounds.origin.x) + f32::from(bounds.size.width) / 2.0;
                let mut centers = centers.borrow_mut();
                let output = centers.entry(output_key).or_default();
                output.insert(module_key.clone(), center);
                output.insert(item_id.clone(), center);
            }
        })
        .child(button)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::point;

    #[test]
    fn scroll_direction_maps_positive_y_to_up_for_lines_and_pixels() {
        assert_eq!(
            scroll_direction(&ScrollDelta::Lines(point(0.0, 1.0))),
            Some(true)
        );
        assert_eq!(
            scroll_direction(&ScrollDelta::Lines(point(0.0, -1.5))),
            Some(false)
        );
        assert_eq!(
            scroll_direction(&ScrollDelta::Pixels(point(px(0.0), px(12.0)))),
            Some(true)
        );
        assert_eq!(
            scroll_direction(&ScrollDelta::Pixels(point(px(0.0), px(-12.0)))),
            Some(false)
        );
        assert_eq!(
            scroll_direction(&ScrollDelta::Pixels(point(px(0.0), px(0.0)))),
            None
        );
    }

    #[test]
    fn empty_items_are_skipped() {
        let empty = Item::default();
        assert!(item_is_empty(&empty));
        let with_text = Item {
            text: "x".into(),
            ..Default::default()
        };
        assert!(!item_is_empty(&with_text));
    }
}
