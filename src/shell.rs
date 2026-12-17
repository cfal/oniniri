//! GPUI shell: owns the application lifecycle, bar surfaces, right-hand
//! modules, popup controller, idle inhibitor and frontend event handling.

mod bar;
mod content;
mod controller;
mod layout;
mod monitor;
mod overflow;
mod popup_view;
mod route;
mod switcher;
mod theme;
mod tooltip_state;
mod tooltip_view;

use crate::model::*;
use crate::shell::bar::{BarSurface, IdleStatuses, ModuleCenters};
use crate::shell::content::WindowMenuGuard;
use crate::shell::controller::{
    ContentState, PopupController, PopupSession, SyncOutcome, TriggerOutcome,
};
use crate::shell::layout::{PopupRect, TooltipRect};
use crate::shell::monitor::DisplayInfo;
use crate::shell::overflow::OverflowPlan;
use crate::shell::popup_view::PopupSurface;
use crate::shell::route::{
    Route, closes_tray_menu_after_queue, command_error_message, route_action,
};
use crate::shell::tooltip_state::{
    TooltipBatch, TooltipRequest, TooltipResolution, hide_is_stale, pending_show_allowed,
    show_request_allowed,
};
use crate::shell::tooltip_view::TooltipSurface;
use gpui::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, DisplayId, Global, PlatformDisplay, QuitMode, Render, Size, Subscription,
    Task, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowId, WindowKind,
    WindowOptions, point, px, size,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct ShellHandle(#[allow(dead_code)] gpui::Entity<Shell>);

impl Global for ShellHandle {}

/// Run the Oniniri GPUI foreground on the current (main) thread.
pub fn run(frontend: Frontend) -> anyhow::Result<()> {
    let startup_error: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let error_slot = startup_error.clone();
    let app = gpui_platform::application().with_quit_mode(QuitMode::Explicit);
    app.run(move |cx: &mut App| {
        let snapshot = frontend.state.borrow().clone();
        crate::icons::configure(&snapshot.config, cx);
        let icons = crate::icons::renderer(cx);
        let shell =
            cx.new(|cx| Shell::new(frontend.clone(), icons, snapshot, startup_error.clone(), cx));
        cx.set_global(ShellHandle(shell.clone()));
        shell.update(cx, |shell, cx| shell.start(cx));
    });
    if let Some(error) = error_slot.borrow_mut().take() {
        anyhow::bail!(error);
    }
    Ok(())
}

/// Show or dismiss the shell-owned noninteractive tooltip layer.
///
/// `x` is the anchor in the window's local logical pixels. Passing `None`
/// dismisses immediately; `Some(text)` shows after the hover delay.
pub fn tooltip(window: &gpui::Window, cx: &mut gpui::App, text: Option<String>, x: f32) {
    let window_id = window.window_handle().window_id();
    let pointer_x = f32::from(window.mouse_position().x);
    let text = text.filter(|text| !text.is_empty());
    let Some(entity) = cx
        .try_global::<ShellHandle>()
        .map(|handle| handle.0.clone())
    else {
        return;
    };
    if text.is_some() && !show_request_allowed(window.is_window_hovered()) {
        // A redraw after wl_pointer.leave can replay a deferred hover=true with
        // stale hit-test coordinates. Drop this stale show; the explicit
        // top-level MouseExitEvent handler already dismissed this output's
        // tooltip, and an unrelated non-hovered output must not hide another
        // display's valid tooltip.
        return;
    }
    entity.update(cx, |shell, cx| {
        shell.tooltip_request(window_id, text, x, pointer_x, cx);
    });
}

/// Dismiss tooltips synchronously on a top-level MouseExitEvent. GPUI
/// dispatches MouseExited before clearing Window::is_window_hovered() and with
/// the previous inside coordinates, so a delayed flush cannot be relied on.
pub(crate) fn tooltip_pointer_leave(window: &gpui::Window, cx: &mut gpui::App) {
    let window_id = window.window_handle().window_id();
    let Some(entity) = cx
        .try_global::<ShellHandle>()
        .map(|handle| handle.0.clone())
    else {
        return;
    };
    entity.update(cx, |shell, cx| {
        shell.on_bar_pointer_leave(window_id, cx);
    });
}

// Defer until the clicked control has toggled or replaced the old popup.
fn bar_pointer_down(cx: &mut App) {
    let Some(handle) = cx.try_global::<ShellHandle>() else {
        return;
    };
    let shell = handle.0.read(cx);
    let Some(current) = shell.popup.current() else {
        return;
    };
    let generation = current.generation;
    let weak = handle.0.downgrade();
    cx.defer(move |cx| {
        let _ = weak.update(cx, |shell, cx| {
            if shell
                .popup
                .current()
                .is_some_and(|session| session.generation == generation)
            {
                let _ = shell.popup.dismiss();
                shell.close_popup_window(cx);
            }
        });
    });
}

struct BarSlot {
    display: DisplayInfo,
    display_id: DisplayId,
    matched_screen: Option<Screen>,
    window: Option<WindowHandle<BarSurface>>,
    generation: u64,
    failed: bool,
    plan: OverflowPlan,
}

#[derive(Clone, Debug)]
struct WindowMenuContext {
    output: u64,
    guard: WindowMenuGuard,
}

const TOOLTIP_SHOW_DELAY: Duration = Duration::from_millis(300);

struct PendingTooltip {
    output: u64,
    x: f32,
    text: String,
    generation: u64,
}

struct TooltipWindow {
    window: Option<WindowHandle<TooltipSurface>>,
    output: u64,
    text: String,
    generation: u64,
}

#[derive(Default)]
struct TooltipState {
    generation: u64,
    pending: Option<PendingTooltip>,
    task: Option<Task<()>>,
    window: Option<TooltipWindow>,
    batch: TooltipBatch,
}

struct PopupWindow {
    window: Option<WindowHandle<PopupSurface>>,
    output: u64,
    #[allow(dead_code)]
    display_id: DisplayId,
    #[allow(dead_code)]
    key: String,
    anchor_x: f32,
    generation: u64,
    rect: PopupRect,
}

struct Shell {
    frontend: Frontend,
    icons: IconView,
    dispatch: Dispatch,
    snapshot: Arc<Snapshot>,
    bars: HashMap<u64, BarSlot>,
    next_bar_generation: u64,
    popup: PopupController,
    popup_window: Option<PopupWindow>,
    window_menu: Option<WindowMenuContext>,
    tooltip: TooltipState,
    switcher: Option<switcher::Picker>,
    idle_enabled: bool,
    command_error: Option<String>,
    module_centers: ModuleCenters,
    idle_statuses: IdleStatuses,
    subscriptions: Vec<Subscription>,
    state_task: Option<Task<()>>,
    event_task: Option<Task<()>>,
    startup_error: Rc<RefCell<Option<String>>>,
}

impl Shell {
    fn new(
        frontend: Frontend,
        icons: IconView,
        snapshot: Arc<Snapshot>,
        startup_error: Rc<RefCell<Option<String>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak = cx.weak_entity();
        let dispatch: Dispatch = Rc::new(move |action, pointer_x, window, cx| {
            let window_id = window.window_handle().window_id();
            let _ = weak.update(cx, |shell, cx| {
                shell.dispatch_action(action, pointer_x, window_id, cx);
            });
        });
        Self {
            frontend,
            icons,
            dispatch,
            snapshot,
            bars: HashMap::new(),
            next_bar_generation: 0,
            popup: PopupController::new(),
            popup_window: None,
            window_menu: None,
            tooltip: TooltipState::default(),
            switcher: None,
            idle_enabled: false,
            command_error: None,
            module_centers: Rc::new(RefCell::new(HashMap::new())),
            idle_statuses: Rc::new(RefCell::new(HashMap::new())),
            subscriptions: Vec::new(),
            state_task: None,
            event_task: None,
            startup_error,
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.set_visible(None);

        let weak = cx.weak_entity();
        let display_sub = cx.observe_displays(move |_event, cx| {
            let _ = weak.update(cx, |shell, cx| shell.on_displays_changed(cx));
        });
        let weak = cx.weak_entity();
        let wake_sub = cx.on_system_wake(move |cx| {
            let _ = weak.update(cx, |shell, cx| shell.on_system_wake(cx));
        });
        let weak = cx.weak_entity();
        let closed_sub = cx.on_window_closed(move |cx, window_id| {
            let _ = weak.update(cx, |shell, cx| shell.on_window_closed(window_id, cx));
        });
        self.subscriptions = vec![display_sub, wake_sub, closed_sub];

        let mut state_rx = self.frontend.state.clone();
        let state_task = cx.spawn(async move |this, cx| {
            while state_rx.changed().await.is_ok() {
                let snapshot = state_rx.borrow().clone();
                if this
                    .update(cx, |shell, cx| shell.apply_snapshot(snapshot, cx))
                    .is_err()
                {
                    break;
                }
            }
            let _ = this.update(cx, |shell, _| shell.set_visible(None));
            cx.update(|cx| cx.quit());
        });
        self.state_task = Some(state_task);

        let events_rx = self.frontend.events.clone();
        let event_task = cx.spawn(async move |this, cx| {
            while let Ok(event) = events_rx.recv().await {
                let quit = this
                    .update(cx, |shell, cx| shell.handle_event(event, cx))
                    .unwrap_or(true);
                if quit {
                    break;
                }
            }
            let _ = this.update(cx, |shell, _| shell.set_visible(None));
            cx.update(|cx| cx.quit());
        });
        self.event_task = Some(event_task);

        self.on_displays_changed(cx);
    }

    fn handle_event(&mut self, event: UiEvent, cx: &mut Context<Self>) -> bool {
        match event {
            UiEvent::Changed => {
                let snapshot = self.frontend.state.borrow().clone();
                if !Arc::ptr_eq(&self.snapshot, &snapshot) {
                    self.apply_snapshot(snapshot, cx);
                }
                false
            }
            UiEvent::Panel(name) => {
                self.ctl_panel(&name, cx);
                false
            }
            UiEvent::Quit => {
                self.set_visible(None);
                true
            }
        }
    }

    fn send_outputs(&self) {
        let _ = self
            .frontend
            .send(Command::new(Service::Desktop, "outputs", ""));
    }

    fn on_displays_changed(&mut self, cx: &mut Context<Self>) {
        self.send_outputs();
        self.reconcile_displays(cx);
    }

    fn on_system_wake(&mut self, cx: &mut Context<Self>) {
        self.send_outputs();
        self.reconcile_displays(cx);
        self.update_screen_matches();
        self.sync_bars(cx);
        cx.refresh_windows();
    }

    fn apply_snapshot(&mut self, snapshot: Arc<Snapshot>, cx: &mut Context<Self>) {
        if Arc::ptr_eq(&self.snapshot, &snapshot) {
            return;
        }
        let old_config = self.snapshot.config.clone();
        let config_changed = old_config != snapshot.config;
        let height_changed =
            config_changed && content::bar_height_changed(&old_config, &snapshot.config);
        if config_changed {
            crate::icons::configure(&snapshot.config, cx);
            if content::power_removed(&old_config, &snapshot.config) {
                self.idle_enabled = false;
            }
        }
        if height_changed {
            // Any open or pending popup has stale vertical geometry; dismiss it
            // rather than clipping or double-offsetting it after the bar resize.
            let _ = self.popup.dismiss();
            self.close_popup_window(cx);
        }
        self.snapshot = snapshot;
        self.update_screen_matches();
        self.sync_switcher(cx);
        self.validate_window_menu(cx);
        self.sync_bars(cx);
        self.sync_popup_snapshot(cx);
    }

    /// Refresh-rate rows are attached only from the screen matched to this
    /// output. Unmatched placeholder bars never borrow another output's rates.
    fn matched_power_rates(&self, output: u64) -> Option<Vec<Item>> {
        self.bars
            .get(&output)
            .and_then(|slot| slot.matched_screen.as_ref())
            .map(|screen| screen.rates.clone())
            .filter(|rates| !rates.is_empty())
    }

    fn sync_popup_snapshot(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.snapshot.clone();
        let command_error = self.command_error.clone();
        let output = self.popup.current().map(|session| session.output);
        let power_rates = output.and_then(|output| self.matched_power_rates(output));
        let popup_idle_status = output
            .and_then(|output| self.idle_statuses.borrow().get(&output).cloned())
            .unwrap_or_default();
        let overflow_panel = output.and_then(|output| {
            self.bars.get(&output).map(|slot| {
                let screen = Self::effective_screen(slot);
                overflow::overflow_panel(&slot.plan.collapsed, &snapshot, &screen)
            })
        });
        let outcome = self.popup.sync_snapshot(move |key| {
            if overflow::is_overflow_key(key) {
                overflow_panel.clone()
            } else if key == "power" {
                content::panel_for_key_with_error_and_rates(
                    &snapshot,
                    key,
                    command_error.as_deref(),
                    power_rates.as_deref(),
                    Some(&popup_idle_status),
                )
            } else {
                content::panel_for_key_with_error(&snapshot, key, command_error.as_deref())
            }
        });
        match outcome {
            SyncOutcome::Unchanged => {}
            SyncOutcome::Updated { session } => self.apply_popup_content(session, cx),
            SyncOutcome::Closed { .. } => self.close_popup_window(cx),
        }
    }

    fn resolve_panel_for_output(&self, key: &str, output: u64) -> Option<Panel> {
        if overflow::is_overflow_key(key) {
            let slot = self.bars.get(&output)?;
            let screen = Self::effective_screen(slot);
            return Some(overflow::overflow_panel(
                &slot.plan.collapsed,
                &self.snapshot,
                &screen,
            ));
        }
        if key == "power" {
            let power_rates = self.matched_power_rates(output);
            let idle_status = self
                .idle_statuses
                .borrow()
                .get(&output)
                .cloned()
                .unwrap_or_default();
            content::panel_for_key_with_error_and_rates(
                &self.snapshot,
                key,
                self.command_error.as_deref(),
                power_rates.as_deref(),
                Some(&idle_status),
            )
        } else {
            content::panel_for_key_with_error(&self.snapshot, key, self.command_error.as_deref())
        }
    }

    fn capture_window_menu_context(&mut self, session: &PopupSession) {
        if layout::is_window_menu(&session.key) {
            self.window_menu = self.bars.get(&session.output).map(|slot| {
                let screen = Self::effective_screen(slot);
                WindowMenuContext {
                    output: session.output,
                    guard: WindowMenuGuard::capture(&session.key, &screen),
                }
            });
        } else {
            self.window_menu = None;
        }
    }

    fn validate_window_menu(&mut self, cx: &mut Context<Self>) {
        let Some(context) = self.window_menu.clone() else {
            return;
        };
        let current_matches = self.popup.current().is_some_and(|session| {
            session.output == context.output && session.key == context.guard.key
        });
        if !current_matches {
            self.window_menu = None;
            return;
        }
        let valid = self
            .bars
            .get(&context.output)
            .is_some_and(|slot| context.guard.still_valid(&Self::effective_screen(slot)));
        if !valid {
            let _ = self.popup.dismiss();
            self.close_popup_window(cx);
            self.window_menu = None;
        }
    }

    fn update_screen_matches(&mut self) {
        let displays: Vec<DisplayInfo> = self
            .bars
            .values()
            .map(|slot| slot.display.clone())
            .collect();
        let matched = monitor::match_screens(&displays, self.snapshot.screens());
        for (key, slot) in self.bars.iter_mut() {
            slot.matched_screen = matched.get(key).cloned().flatten();
        }
    }

    fn reconcile_displays(&mut self, cx: &mut Context<Self>) {
        let platform_displays = cx.displays();
        let displays: Vec<DisplayInfo> = platform_displays
            .iter()
            .map(|display| display_info(display.as_ref()))
            .collect();
        let current_ids: HashSet<u64> = displays.iter().map(|display| display.id).collect();

        let removed: Vec<u64> = self
            .bars
            .keys()
            .copied()
            .filter(|key| !current_ids.contains(key))
            .collect();
        for key in removed {
            if let Some(slot) = self.bars.remove(&key)
                && let Some(handle) = slot.window
            {
                close_window_deferred(handle, cx);
            }
            self.module_centers.borrow_mut().remove(&key);
            self.idle_statuses.borrow_mut().remove(&key);
            if self
                .tooltip
                .window
                .as_ref()
                .is_some_and(|window| window.output == key)
                || self
                    .tooltip
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.output == key)
            {
                self.hide_tooltip(cx);
            }
            if self.popup.dismiss_output(key).is_some() {
                self.close_popup_window(cx);
            }
        }

        let matched = monitor::match_screens(&displays, self.snapshot.screens());
        let mut to_open = Vec::new();
        let mut geometry_changed = Vec::new();
        for display in displays {
            if let Some(slot) = self.bars.get_mut(&display.id) {
                let changed = slot.display.name != display.name
                    || slot.display.x != display.x
                    || slot.display.y != display.y
                    || slot.display.width != display.width
                    || slot.display.height != display.height;
                if changed {
                    geometry_changed.push(display.id);
                }
                slot.display_id = DisplayId::new(display.id);
                slot.display = display.clone();
                slot.matched_screen = matched.get(&display.id).cloned().flatten();
            } else {
                self.next_bar_generation = self.next_bar_generation.wrapping_add(1);
                let generation = self.next_bar_generation;
                let display_id = DisplayId::new(display.id);
                let key = display.id;
                self.bars.insert(
                    key,
                    BarSlot {
                        display,
                        display_id,
                        matched_screen: matched.get(&key).cloned().flatten(),
                        window: None,
                        generation,
                        failed: false,
                        plan: OverflowPlan::default(),
                    },
                );
                to_open.push(key);
            }
        }

        for key in geometry_changed {
            if self.popup.dismiss_output(key).is_some() {
                self.close_popup_window(cx);
            }
        }
        for key in to_open {
            self.open_bar_window(key, cx);
        }
        self.sync_bars(cx);
    }

    fn effective_screen(slot: &BarSlot) -> Screen {
        slot.matched_screen
            .clone()
            .unwrap_or_else(|| monitor::placeholder_screen(&slot.display))
    }

    fn overflow_plan(&self, screen: &Screen, cx: &App) -> OverflowPlan {
        let config = &self.snapshot.config;
        let text_system = cx.text_system();
        let mut measure =
            |text: &str, font_size: f32| bar::measure_text(text_system, text, font_size);
        let entries = overflow::right_entries(&self.snapshot, config, screen, &mut measure);
        let overflow_width = overflow::overflow_button_width(&mut measure);
        let errors = content::collect_errors(&self.snapshot);
        let extra_right_width = if !errors.is_empty() || self.command_error.is_some() {
            measure("ERROR", 12.0) + layout::MODULE_PADDING_X * 2.0
        } else {
            0.0
        };
        let min_strip_width = overflow::minimum_strip_width(screen, config);
        let bar_width = (screen.width as f32).max(1.0);
        overflow::plan_overflow(
            &entries,
            extra_right_width,
            overflow_width,
            bar_width,
            min_strip_width,
        )
    }

    fn sync_bars(&mut self, cx: &mut Context<Self>) {
        let config = self.snapshot.config.clone();
        let snapshot = self.snapshot.clone();
        let idle_enabled = self.idle_enabled;
        let command_error = self.command_error.clone();

        let planned: Vec<(u64, OverflowPlan)> = self
            .bars
            .iter()
            .map(|(key, slot)| {
                let screen = Self::effective_screen(slot);
                let plan = self.overflow_plan(&screen, cx);
                (*key, plan)
            })
            .collect();
        let mut overflow_closed_outputs = Vec::new();
        for (key, plan) in planned {
            if let Some(slot) = self.bars.get_mut(&key)
                && slot.plan != plan
            {
                if slot.plan.overflow && !plan.overflow {
                    overflow_closed_outputs.push(key);
                }
                slot.plan = plan;
            }
        }
        if self.popup.current().is_some_and(|session| {
            overflow::is_overflow_key(&session.key)
                && overflow_closed_outputs.contains(&session.output)
        }) {
            let _ = self.popup.dismiss();
            self.close_popup_window(cx);
        }

        let updates: Vec<(WindowHandle<BarSurface>, Screen, OverflowPlan)> = self
            .bars
            .values()
            .filter_map(|slot| {
                let handle = slot.window?;
                Some((handle, Self::effective_screen(slot), slot.plan.clone()))
            })
            .collect();
        for (handle, screen, plan) in updates {
            let config = config.clone();
            let snapshot = snapshot.clone();
            let command_error = command_error.clone();
            let plan_retry = plan.clone();
            let result = handle.update(cx, |bar, window, cx| {
                bar.sync(
                    screen.clone(),
                    config.clone(),
                    &snapshot,
                    idle_enabled,
                    command_error.as_deref(),
                    plan.clone(),
                    window,
                    cx,
                );
            });
            if result.is_err() {
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |bar, window, cx| {
                        bar.sync(
                            screen,
                            config,
                            &snapshot,
                            idle_enabled,
                            command_error.as_deref(),
                            plan_retry,
                            window,
                            cx,
                        );
                    });
                });
            }
        }
    }

    fn open_bar_window(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(slot) = self.bars.get(&key) else {
            return;
        };
        if slot.failed || slot.window.is_some() {
            return;
        }
        let display = slot.display.clone();
        let screen = Self::effective_screen(slot);
        let generation = slot.generation;
        let plan = self.overflow_plan(&screen, cx);
        if let Some(slot) = self.bars.get_mut(&key) {
            slot.plan = plan.clone();
        }
        let config = self.snapshot.config.clone();
        let snapshot = self.snapshot.clone();
        let idle_enabled = self.idle_enabled;
        let dispatch = self.dispatch.clone();
        let icons = self.icons.clone();
        let centers = self.module_centers.clone();
        let idle_statuses = self.idle_statuses.clone();
        let options = bar_window_options(&display, config.bar.height);
        let task = cx.open_window(options, move |_, cx| {
            let screen = screen.clone();
            let config = config.clone();
            let dispatch = dispatch.clone();
            let icons = icons.clone();
            let snapshot = snapshot.clone();
            let plan = plan.clone();
            cx.new(|cx| {
                BarSurface::new(
                    screen,
                    config,
                    dispatch,
                    icons,
                    &snapshot,
                    idle_enabled,
                    key,
                    centers.clone(),
                    idle_statuses.clone(),
                    plan,
                    cx,
                )
            })
        });
        let join = cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |shell, cx| {
                shell.finish_open_bar(key, generation, result, cx);
            });
        });
        join.detach();
    }

    fn finish_open_bar(
        &mut self,
        key: u64,
        generation: u64,
        result: anyhow::Result<WindowHandle<BarSurface>>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(handle) => {
                let valid = self.bars.get(&key).is_some_and(|slot| {
                    slot.generation == generation && !slot.failed && slot.window.is_none()
                });
                if !valid {
                    close_window_deferred(handle, cx);
                    return;
                }
                if let Some(slot) = self.bars.get_mut(&key) {
                    slot.window = Some(handle);
                }
                self.sync_bars(cx);
            }
            Err(error) => {
                let mut marked_failed = false;
                if let Some(slot) = self.bars.get_mut(&key)
                    && slot.generation == generation
                    && slot.window.is_none()
                    && !slot.failed
                {
                    slot.failed = true;
                    marked_failed = true;
                }
                if marked_failed
                    && !self.bars.is_empty()
                    && self.bars.values().all(|slot| slot.failed)
                {
                    let message = format!("failed to open bar surface: {error}");
                    let mut slot = self.startup_error.borrow_mut();
                    if slot.is_none() {
                        *slot = Some(message);
                    }
                    drop(slot);
                    cx.quit();
                }
            }
        }
    }

    fn screen_dims_for_output(&self, output: u64) -> Option<(f32, f32)> {
        let slot = self.bars.get(&output)?;
        let screen = Self::effective_screen(slot);
        Some((
            (screen.width as f32).max(1.0),
            (screen.height as f32).max(1.0),
        ))
    }

    fn popup_panel_for_session(session: &PopupSession) -> Panel {
        match &session.content {
            ContentState::Loading => content::loading_panel(),
            ContentState::Loaded(panel) => panel.clone(),
        }
    }

    fn current_popup_panel(&self) -> Option<(String, Panel)> {
        let session = self.popup.current()?;
        Some((session.key.clone(), Self::popup_panel_for_session(session)))
    }

    fn resolve_source(&self, window_id: WindowId, pointer_x: f32) -> Option<(u64, f32)> {
        if let Some(pw) = &self.popup_window
            && pw
                .window
                .is_some_and(|handle| handle.window_id() == window_id)
        {
            let anchor_x = self
                .popup
                .current()
                .map(|session| session.anchor_x)
                .unwrap_or(pw.anchor_x);
            return Some((pw.output, anchor_x));
        }
        for (key, slot) in &self.bars {
            if slot
                .window
                .is_some_and(|handle| handle.window_id() == window_id)
            {
                return Some((*key, pointer_x));
            }
        }
        self.fallback_output_key().map(|key| (key, pointer_x))
    }

    fn fallback_output_key(&self) -> Option<u64> {
        let mut keys: Vec<u64> = self.bars.keys().copied().collect();
        keys.sort_unstable();
        keys.into_iter().next()
    }

    fn keyboard_target(&self, key: &str) -> Option<(u64, f32)> {
        let screens: Vec<(u64, Screen)> = self
            .bars
            .iter()
            .filter_map(|(output, slot)| {
                slot.matched_screen.clone().map(|screen| (*output, screen))
            })
            .collect();
        let preferred = content::preferred_output(&screens);
        let chosen = preferred
            .and_then(|output| self.bars.get(&output))
            .or_else(|| {
                let mut keys: Vec<u64> = self.bars.keys().copied().collect();
                keys.sort_unstable();
                keys.into_iter().next().and_then(|key| self.bars.get(&key))
            })?;
        let screen = Self::effective_screen(chosen);
        let fallback_anchor = (screen.width as f32).max(1.0);
        let centers = self.module_centers.borrow();
        let output_centers = centers.get(&chosen.display.id);
        let alias = layout::panel_anchor_module(key);
        let anchor_x = alias
            .and_then(|module| output_centers.and_then(|map| map.get(module).copied()))
            .or_else(|| output_centers.and_then(|map| map.get(key).copied()))
            .unwrap_or(fallback_anchor);
        Some((chosen.display.id, anchor_x))
    }

    fn dispatch_action(
        &mut self,
        action: Action,
        pointer_x: f32,
        window_id: WindowId,
        cx: &mut Context<Self>,
    ) {
        let route = route_action(action, self.popup.is_window_menu_open());
        if !matches!(route, Route::Ignore) {
            self.hide_tooltip(cx);
        }
        match route {
            Route::Ignore => {}
            Route::ClosePopup => {
                if self.popup.dismiss().is_some() {
                    self.close_popup_window(cx);
                } else {
                    self.hide_tooltip(cx);
                    self.set_visible(None);
                }
            }
            Route::ToggleIdle => {
                self.idle_enabled = !self.idle_enabled;
                self.sync_bars(cx);
                let statuses: Vec<content::IdleStatus> =
                    self.idle_statuses.borrow().values().cloned().collect();
                let settled = content::settle_idle_request(self.idle_enabled, &statuses);
                if settled != self.idle_enabled {
                    // All current bars failed: clear the outstanding request so
                    // hotplug cannot inherit it; bars keep their error for display.
                    self.idle_enabled = settled;
                    self.sync_bars(cx);
                }
                self.sync_popup_snapshot(cx);
            }
            Route::Send {
                close_window_menu_first,
                command,
            } => {
                let verb = command.verb.clone();
                let close_tray_menu = self.popup.current().is_some_and(|session| {
                    closes_tray_menu_after_queue(Some(&session.key), &command)
                });
                if close_window_menu_first && self.popup.dismiss().is_some() {
                    self.close_popup_window(cx);
                    // Let the deferred window drop run and the Wayland loop flush
                    // the destroy request before a dependent focus command is
                    // dispatched to the desktop worker.
                    let timer = cx.background_executor().timer(Duration::from_millis(1));
                    let join = cx.spawn(async move |this, cx| {
                        timer.await;
                        let _ = this.update(cx, |shell, cx| {
                            let sent = shell.frontend.send(command);
                            shell.report_command_result(sent, &verb, cx);
                        });
                    });
                    join.detach();
                } else if close_tray_menu {
                    // Queue the leaf action once, then dismiss the menu. Submenu
                    // rows use Action::Open and never take this path.
                    let sent = self.frontend.send(command);
                    if sent && self.popup.dismiss().is_some() {
                        self.close_popup_window(cx);
                    }
                    self.report_command_result(sent, &verb, cx);
                } else {
                    let sent = self.frontend.send(command);
                    self.report_command_result(sent, &verb, cx);
                }
            }
            Route::Trigger { kind, key, command } => {
                let Some((output, anchor_x)) = self.resolve_source(window_id, pointer_x) else {
                    return;
                };
                let resolved = self.resolve_panel_for_output(&key, output);
                if content::missing_window_menu(&key, resolved.as_ref()) {
                    if self
                        .popup
                        .current()
                        .is_some_and(|session| session.output == output && session.key == key)
                        && self.popup.dismiss().is_some()
                    {
                        self.close_popup_window(cx);
                    }
                    return;
                }
                let outcome = self.popup.trigger(
                    kind,
                    output,
                    key.clone(),
                    anchor_x,
                    Instant::now(),
                    resolved,
                );
                let send_command = command.is_some()
                    && matches!(
                        &outcome,
                        TriggerOutcome::Shown {
                            send_command: true,
                            ..
                        }
                    );
                self.apply_trigger_outcome(outcome, cx);
                if let Some(command) = command
                    && send_command
                {
                    let verb = command.verb.clone();
                    let sent = self.frontend.send(command);
                    if !sent {
                        let still_loading = self.popup.current().is_some_and(|session| {
                            session.output == output && session.key == key && session.is_loading()
                        });
                        if still_loading {
                            let _ = self.popup.dismiss();
                            self.close_popup_window(cx);
                        }
                    }
                    self.report_command_result(sent, &verb, cx);
                }
            }
        }
    }

    fn report_command_result(&mut self, sent: bool, verb: &str, cx: &mut Context<Self>) {
        if sent {
            if self.command_error.take().is_some() {
                self.sync_bars(cx);
                self.sync_popup_snapshot(cx);
            }
        } else {
            let message = command_error_message(verb);
            if self.command_error.as_deref() != Some(message.as_str()) {
                self.command_error = Some(message);
                self.sync_bars(cx);
                self.sync_popup_snapshot(cx);
            }
        }
    }

    fn ctl_panel(&mut self, key: &str, cx: &mut Context<Self>) {
        if key == "close" {
            if self.popup.dismiss().is_some() {
                self.close_popup_window(cx);
            } else {
                self.set_visible(None);
            }
            return;
        }
        let Some((output, anchor_x)) = self.keyboard_target(key) else {
            return;
        };
        let resolved = self.resolve_panel_for_output(key, output);
        let outcome = self.popup.trigger_programmatic(
            output,
            key.to_string(),
            anchor_x,
            Instant::now(),
            resolved,
        );
        self.apply_trigger_outcome(outcome, cx);
    }

    fn popup_rect_for_panel(
        &self,
        key: &str,
        panel: &Panel,
        output: u64,
        anchor_x: f32,
    ) -> Option<PopupRect> {
        let (screen_width, screen_height) = self.screen_dims_for_output(output)?;
        let bar_height = self.snapshot.config.bar.height as f32;
        let max_height = layout::popup_max_height(screen_height, bar_height);
        let width = crate::panels::popup_width(key);
        let panel_height =
            crate::panels::popup_height(key, panel, max_height).clamp(1.0, max_height.max(1.0));
        Some(layout::popup_rect_for(
            key,
            screen_width,
            screen_height,
            bar_height,
            anchor_x,
            width,
            panel_height,
        ))
    }

    fn apply_trigger_outcome(&mut self, outcome: TriggerOutcome, cx: &mut Context<Self>) {
        match outcome {
            TriggerOutcome::Suppressed => {}
            TriggerOutcome::Closed { .. } => self.close_popup_window(cx),
            TriggerOutcome::Shown {
                session,
                reuse_window,
                ..
            } => {
                self.hide_tooltip(cx);
                let panel = Self::popup_panel_for_session(&session);
                let Some(rect) = self.popup_rect_for_panel(
                    &session.key,
                    &panel,
                    session.output,
                    session.anchor_x,
                ) else {
                    let _ = self.popup.dismiss();
                    self.close_popup_window(cx);
                    return;
                };

                self.capture_window_menu_context(&session);
                self.set_visible(Some(&session.key));

                let can_reuse = reuse_window
                    && self.popup_window.as_ref().is_some_and(|pw| {
                        pw.window.is_some()
                            && pw.output == session.output
                            && layout::popup_geometry_compatible(pw.rect, rect)
                    });
                if can_reuse {
                    if let Some(pw) = self.popup_window.as_mut() {
                        pw.key = session.key.clone();
                        pw.anchor_x = session.anchor_x;
                        pw.generation = session.generation;
                    }
                    let key = session.key;
                    self.sync_popup_surface_content(key, panel, cx);
                } else {
                    self.remove_popup_window_only(cx);
                    self.open_popup_window(&session, panel, rect, cx);
                }
            }
        }
    }

    fn open_popup_window(
        &mut self,
        session: &PopupSession,
        panel: Panel,
        rect: PopupRect,
        cx: &mut Context<Self>,
    ) {
        let output = session.output;
        let Some(display_id) = self.bars.get(&output).map(|slot| slot.display_id) else {
            return;
        };
        let fixed = self.frontend.fixed_popup_layer;
        let options = popup_window_options(display_id, rect, fixed);
        let dispatch = self.dispatch.clone();
        let icons = self.icons.clone();
        let shell = cx.weak_entity();
        let build_key = session.key.clone();
        let task = cx.open_window(options, move |window, cx| {
            cx.new(|cx| {
                let mut surface = PopupSurface::new(build_key, panel, dispatch, icons, shell, cx);
                if fixed {
                    surface.limit_to_panel(size(px(rect.width), px(rect.height)), window);
                }
                surface
            })
        });
        self.popup_window = Some(PopupWindow {
            window: None,
            output,
            display_id,
            key: session.key.clone(),
            anchor_x: session.anchor_x,
            generation: session.generation,
            rect,
        });
        let generation = session.generation;
        let join = cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |shell, cx| {
                shell.finish_open_popup(output, generation, result, cx);
            });
        });
        join.detach();
    }

    fn finish_open_popup(
        &mut self,
        output: u64,
        generation: u64,
        result: anyhow::Result<WindowHandle<PopupSurface>>,
        cx: &mut Context<Self>,
    ) {
        let pending_matches =
            self.popup.current().is_some_and(|session| {
                session.output == output && session.generation == generation
            }) && self.popup_window.as_ref().is_some_and(|pw| {
                pw.output == output && pw.generation == generation && pw.window.is_none()
            });
        match result {
            Ok(handle) => {
                if !pending_matches {
                    close_window_deferred(handle, cx);
                    return;
                }
                if let Some(pw) = self.popup_window.as_mut() {
                    pw.window = Some(handle);
                }
                if handle
                    .update(cx, |surface, window, cx| surface.install(window, cx))
                    .is_err()
                {
                    self.popup_window = None;
                    self.window_menu = None;
                    self.hide_tooltip(cx);
                    let _ = self.popup.dismiss();
                    self.set_visible(None);
                    return;
                }
                if let Some((key, panel)) = self.current_popup_panel() {
                    self.sync_popup_surface_content(key, panel, cx);
                }
            }
            Err(_error) => {
                if !pending_matches {
                    return;
                }
                self.popup_window = None;
                self.window_menu = None;
                let _ = self.popup.dismiss();
                self.set_visible(None);
            }
        }
    }

    fn apply_popup_content(&mut self, session: PopupSession, cx: &mut Context<Self>) {
        let panel = Self::popup_panel_for_session(&session);
        if self
            .popup_window
            .as_ref()
            .is_some_and(|pw| pw.generation == session.generation && pw.window.is_some())
        {
            self.sync_popup_surface_content(session.key, panel, cx);
        }
    }

    fn sync_popup_surface_content(&mut self, key: String, panel: Panel, cx: &mut Context<Self>) {
        let Some(session) = self.popup.current().cloned() else {
            return;
        };
        if session.key != key {
            return;
        }
        let generation = session.generation;
        let output = session.output;
        if self
            .popup_window
            .as_ref()
            .is_none_or(|pw| pw.generation != generation || pw.window.is_none())
        {
            return;
        }
        let Some(rect) = self.popup_rect_for_panel(&key, &panel, output, session.anchor_x) else {
            return;
        };
        let Some(pw) = self.popup_window.as_mut() else {
            return;
        };
        let Some(handle) = pw.window else {
            return;
        };
        if !layout::popup_geometry_compatible(pw.rect, rect) {
            // Width, placement or layer margins changed (e.g. ordinary panel to
            // window menu, or a different anchor): never reuse the old surface.
            self.remove_popup_window_only(cx);
            self.open_popup_window(&session, panel, rect, cx);
            return;
        }
        let resized = (pw.rect.height - rect.height).abs() > 0.01;
        pw.rect = rect;
        let panel_size = size(px(rect.width), px(rect.height));
        let result = handle.update(cx, |surface, window, cx| {
            surface.sync(key.clone(), panel.clone(), cx);
            if resized {
                surface.resize_panel(panel_size, window);
            }
        });
        if result.is_err() {
            // The popup may be the window currently dispatching an event; retry after
            // its update finishes. A genuinely closed window is cleaned up by the
            // window-closed observer.
            cx.defer(move |cx| {
                let _ = handle.update(cx, |surface, window, cx| {
                    surface.sync(key, panel, cx);
                    if resized {
                        surface.resize_panel(panel_size, window);
                    }
                });
            });
        }
    }

    fn remove_popup_window_only(&mut self, cx: &mut Context<Self>) {
        if let Some(pw) = self.popup_window.take()
            && let Some(handle) = pw.window
        {
            close_window_deferred(handle, cx);
        }
    }

    fn close_popup_window(&mut self, cx: &mut Context<Self>) {
        self.window_menu = None;
        self.hide_tooltip(cx);
        self.remove_popup_window_only(cx);
        self.set_visible(None);
    }

    fn set_visible(&self, key: Option<&str>) {
        let value = key.map(str::to_string);
        self.frontend.visible.send_if_modified(|current| {
            if *current == value {
                false
            } else {
                *current = value;
                true
            }
        });
    }

    pub(super) fn on_popup_blur(&mut self, window_id: WindowId, cx: &mut Context<Self>) {
        let matches_window = self
            .popup_window
            .as_ref()
            .and_then(|pw| pw.window)
            .is_some_and(|handle| handle.window_id() == window_id);
        if !matches_window {
            return;
        }
        if self.popup.dismiss_by_blur(Instant::now()).is_some() {
            self.close_popup_window(cx);
        }
    }

    pub(super) fn on_popup_escape(&mut self, window_id: WindowId, cx: &mut Context<Self>) {
        let matches_window = self
            .popup_window
            .as_ref()
            .and_then(|pw| pw.window)
            .is_some_and(|handle| handle.window_id() == window_id);
        if !matches_window {
            return;
        }
        if self.popup.dismiss().is_some() {
            self.close_popup_window(cx);
        }
    }

    fn tooltip_request(
        &mut self,
        window_id: WindowId,
        text: Option<String>,
        x: f32,
        pointer_x: f32,
        cx: &mut Context<Self>,
    ) {
        if self.popup.current().is_some() {
            self.hide_tooltip(cx);
            return;
        }
        let Some(output) = self.bars.iter().find_map(|(key, slot)| {
            slot.window
                .and_then(|handle| (handle.window_id() == window_id).then_some(*key))
        }) else {
            if text.is_none() {
                self.tooltip.batch.request_hide();
                self.schedule_tooltip_flush(cx);
            }
            return;
        };
        match text.filter(|text| !text.is_empty()) {
            Some(text) => self
                .tooltip
                .batch
                .request_show(TooltipRequest { output, x, text }),
            None => {
                if hide_is_stale(x, pointer_x) {
                    return;
                }
                self.tooltip.batch.request_hide();
            }
        }
        self.schedule_tooltip_flush(cx);
    }

    fn schedule_tooltip_flush(&mut self, cx: &mut Context<Self>) {
        if self.tooltip.batch.scheduled {
            return;
        }
        self.tooltip.batch.scheduled = true;
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |shell, cx| shell.flush_tooltip_batch(cx));
        });
    }

    fn flush_tooltip_batch(&mut self, cx: &mut Context<Self>) {
        match self.tooltip.batch.resolve() {
            TooltipResolution::Show(request) => self.apply_tooltip_show(request, cx),
            TooltipResolution::Hide => self.hide_tooltip(cx),
            TooltipResolution::None => {}
        }
    }

    fn apply_tooltip_show(&mut self, request: TooltipRequest, cx: &mut Context<Self>) {
        let TooltipRequest { output, x, text } = request;
        if self
            .tooltip
            .window
            .as_ref()
            .is_some_and(|window| window.output == output && window.text == text)
        {
            return;
        }
        if self
            .tooltip
            .pending
            .as_ref()
            .is_some_and(|pending| pending.output == output && pending.text == text)
        {
            return;
        }

        self.tooltip.generation = self.tooltip.generation.wrapping_add(1);
        let generation = self.tooltip.generation;
        self.tooltip.pending = Some(PendingTooltip {
            output,
            x,
            text,
            generation,
        });
        self.tooltip.task = None;
        self.remove_tooltip_window_only(cx);
        let join = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOOLTIP_SHOW_DELAY).await;
            let _ = this.update(cx, |shell, cx| {
                shell.show_tooltip_if_current(output, generation, cx);
            });
        });
        self.tooltip.task = Some(join);
    }

    fn hide_tooltip(&mut self, cx: &mut Context<Self>) {
        self.tooltip.batch.clear_requests();
        self.tooltip.generation = self.tooltip.generation.wrapping_add(1);
        self.tooltip.pending = None;
        self.tooltip.task = None;
        self.remove_tooltip_window_only(cx);
    }

    fn remove_tooltip_window_only(&mut self, cx: &mut Context<Self>) {
        if let Some(tooltip) = self.tooltip.window.take()
            && let Some(handle) = tooltip.window
        {
            close_window_deferred(handle, cx);
        }
    }

    fn bar_output_for_window(&self, window_id: WindowId) -> Option<u64> {
        self.bars.iter().find_map(|(output, slot)| {
            slot.window
                .and_then(|handle| (handle.window_id() == window_id).then_some(*output))
        })
    }

    fn on_bar_pointer_leave(&mut self, window_id: WindowId, cx: &mut Context<Self>) {
        if self.bar_output_for_window(window_id).is_some() {
            self.hide_tooltip(cx);
        }
    }

    fn bar_window_hovered(&self, output: u64, cx: &mut Context<Self>) -> bool {
        let Some(handle) = self.bars.get(&output).and_then(|slot| slot.window) else {
            return false;
        };
        handle
            .update(cx, |_, window, _| window.is_window_hovered())
            .unwrap_or(false)
    }

    fn show_tooltip_if_current(&mut self, output: u64, generation: u64, cx: &mut Context<Self>) {
        let pending_matches =
            self.tooltip.pending.as_ref().is_some_and(|pending| {
                pending.generation == generation && pending.output == output
            });
        if !pending_matches {
            return;
        }
        let window_hovered = self.bar_window_hovered(output, cx);
        if !pending_show_allowed(self.tooltip.generation, generation, window_hovered) {
            if self.tooltip.generation == generation {
                self.tooltip.pending = None;
            }
            return;
        }
        let Some(pending) = self.tooltip.pending.take() else {
            return;
        };
        let Some((display_id, screen_width, screen_height, bar_height)) =
            self.tooltip_geometry(output)
        else {
            return;
        };
        let text_system = cx.text_system().clone();
        let mut measure =
            |line: &str| bar::measure_text(&text_system, line, layout::TOOLTIP_FONT_PX);
        let Some(rect) = layout::tooltip_rect(
            screen_width,
            screen_height,
            bar_height,
            pending.x,
            &pending.text,
            &mut measure,
        ) else {
            return;
        };
        self.open_tooltip_window(output, display_id, pending.text, rect, generation, cx);
    }

    fn tooltip_geometry(&self, output: u64) -> Option<(DisplayId, f32, f32, f32)> {
        let slot = self.bars.get(&output)?;
        let screen = Self::effective_screen(slot);
        Some((
            slot.display_id,
            (screen.width as f32).max(1.0),
            (screen.height as f32).max(1.0),
            self.snapshot.config.bar.height as f32,
        ))
    }

    fn open_tooltip_window(
        &mut self,
        output: u64,
        display_id: DisplayId,
        text: String,
        rect: TooltipRect,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let options = tooltip_window_options(display_id, rect);
        let build_text = text.clone();
        let task = cx.open_window(options, move |window, cx| {
            TooltipSurface::install_passthrough(window);
            cx.new(|_| TooltipSurface { text: build_text })
        });
        self.tooltip.window = Some(TooltipWindow {
            window: None,
            output,
            text,
            generation,
        });
        let join = cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |shell, cx| {
                shell.finish_open_tooltip(output, generation, result, cx);
            });
        });
        join.detach();
    }

    fn finish_open_tooltip(
        &mut self,
        output: u64,
        generation: u64,
        result: anyhow::Result<WindowHandle<TooltipSurface>>,
        cx: &mut Context<Self>,
    ) {
        let pending_matches = self.tooltip.generation == generation
            && self.tooltip.window.as_ref().is_some_and(|tooltip| {
                tooltip.output == output
                    && tooltip.generation == generation
                    && tooltip.window.is_none()
            });
        match result {
            Ok(handle) => {
                if !pending_matches {
                    close_window_deferred(handle, cx);
                    return;
                }
                if let Some(tooltip) = self.tooltip.window.as_mut() {
                    tooltip.window = Some(handle);
                }
                // Reassert click-through once the surface handle is live, after
                // any initial layer-shell configure.
                let _ = handle.update(cx, |_, window, _| {
                    TooltipSurface::install_passthrough(window);
                });
            }
            Err(_) => {
                if pending_matches {
                    self.tooltip.window = None;
                }
            }
        }
    }

    fn on_window_closed(&mut self, window_id: WindowId, cx: &mut Context<Self>) {
        self.switch_window_closed(window_id, cx);
        let was_tooltip = self
            .tooltip
            .window
            .as_ref()
            .and_then(|tooltip| tooltip.window)
            .is_some_and(|handle| handle.window_id() == window_id);
        if was_tooltip {
            self.tooltip.window = None;
            return;
        }
        let was_popup = self
            .popup_window
            .as_ref()
            .and_then(|pw| pw.window)
            .is_some_and(|handle| handle.window_id() == window_id);
        if was_popup {
            self.popup_window = None;
            self.window_menu = None;
            let _ = self.popup.dismiss();
            self.hide_tooltip(cx);
            self.set_visible(None);
            return;
        }
        let closed_bar = self.bars.iter().find_map(|(key, slot)| {
            slot.window
                .and_then(|handle| (handle.window_id() == window_id).then_some(*key))
        });
        if let Some(key) = closed_bar {
            self.bars.remove(&key);
            self.module_centers.borrow_mut().remove(&key);
            self.idle_statuses.borrow_mut().remove(&key);
            if self
                .tooltip
                .window
                .as_ref()
                .is_some_and(|window| window.output == key)
                || self
                    .tooltip
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.output == key)
            {
                self.hide_tooltip(cx);
            }
            if self.popup.dismiss_output(key).is_some() {
                self.close_popup_window(cx);
            }
        }
    }
}

fn display_info(display: &dyn PlatformDisplay) -> DisplayInfo {
    let debug = format!("{display:?}");
    let bounds = display.bounds();
    DisplayInfo {
        id: u64::from(display.id()),
        name: monitor::parse_display_name(&debug),
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
    }
}

fn bar_window_options(display: &DisplayInfo, height: u32) -> WindowOptions {
    let height = height.max(1);
    WindowOptions {
        titlebar: None,
        focus: false,
        show: true,
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: layout::BAR_NAMESPACE.to_string(),
            layer: Layer::Bottom,
            anchor: Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            exclusive_zone: Some(px(height as f32)),
            exclusive_edge: None,
            margin: None,
            keyboard_interactivity: KeyboardInteractivity::None,
        }),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(display.x), px(display.y)),
            // With both horizontal edges anchored, zero requests the full
            // logical width from the compositor, including fractional scale.
            size(px(0.), px(height as f32)),
        ))),
        display_id: Some(DisplayId::new(display.id)),
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: Some(layout::APP_ID.to_string()),
        is_resizable: false,
        is_movable: false,
        is_minimizable: false,
        ..Default::default()
    }
}

fn popup_window_options(display_id: DisplayId, rect: PopupRect, fixed: bool) -> WindowOptions {
    // Sway can drop on-demand focus while arranging the layer, before
    // the user even clicks. Request keyboard focus on map so the first
    // outside click produces a blur. Keep the layer fixed during navigation
    // and limit pointer input to the currently visible panel.
    let (anchor, height, keyboard_interactivity) = if fixed {
        (
            Anchor::TOP | Anchor::LEFT | Anchor::BOTTOM,
            0.0,
            KeyboardInteractivity::Exclusive,
        )
    } else {
        (
            Anchor::TOP | Anchor::LEFT,
            rect.height.max(1.0),
            KeyboardInteractivity::OnDemand,
        )
    };
    WindowOptions {
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: layout::POPUP_NAMESPACE.to_string(),
            layer: Layer::Overlay,
            anchor,
            exclusive_zone: Some(px(-1.0)),
            exclusive_edge: None,
            margin: Some((px(rect.top), px(0.0), px(0.0), px(rect.left))),
            keyboard_interactivity,
        }),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(rect.left), px(rect.top)),
            Size {
                width: px(rect.width.max(1.0)),
                height: px(height),
            },
        ))),
        display_id: Some(display_id),
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: Some(layout::APP_ID.to_string()),
        is_resizable: false,
        is_movable: false,
        is_minimizable: false,
        ..Default::default()
    }
}

fn tooltip_window_options(display_id: DisplayId, rect: TooltipRect) -> WindowOptions {
    WindowOptions {
        titlebar: None,
        focus: false,
        show: true,
        kind: WindowKind::LayerShell(LayerShellOptions {
            namespace: layout::TOOLTIP_NAMESPACE.to_string(),
            layer: Layer::Overlay,
            anchor: Anchor::TOP | Anchor::LEFT,
            exclusive_zone: Some(px(-1.0)),
            exclusive_edge: None,
            margin: Some((px(rect.top), px(0.0), px(0.0), px(rect.left))),
            keyboard_interactivity: KeyboardInteractivity::None,
        }),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(rect.left), px(rect.top)),
            Size {
                width: px(rect.width.max(1.0)),
                height: px(rect.height.max(1.0)),
            },
        ))),
        display_id: Some(display_id),
        window_background: WindowBackgroundAppearance::Transparent,
        app_id: Some(layout::APP_ID.to_string()),
        is_resizable: false,
        is_movable: false,
        is_minimizable: false,
        ..Default::default()
    }
}

fn close_window_deferred<V: 'static + Render>(handle: WindowHandle<V>, cx: &mut Context<Shell>) {
    cx.defer(move |cx| {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_window_uses_exact_local_margins_and_ignores_bar_exclusion() {
        let rect = layout::popup_rect_for("main", 1800.0, 1125.0, 30.0, 900.0, 380.0, 240.0);
        let options = popup_window_options(DisplayId::new(7), rect, false);
        let WindowKind::LayerShell(layer) = options.kind else {
            panic!("expected layer shell popup");
        };
        assert_eq!(layer.layer, Layer::Overlay);
        assert_eq!(
            layer.keyboard_interactivity,
            KeyboardInteractivity::OnDemand
        );
        assert_eq!(layer.exclusive_zone, Some(px(-1.0)));
        let (top, right, bottom, left) = layer.margin.expect("margins set");
        assert_eq!(f32::from(top), 36.0);
        assert_eq!(f32::from(right), 0.0);
        assert_eq!(f32::from(bottom), 0.0);
        assert_eq!(f32::from(left), rect.left);
        assert_eq!(options.display_id, Some(DisplayId::new(7)));
        let bounds = options.window_bounds.expect("bounds").get_bounds();
        assert_eq!(f32::from(bounds.size.width), 380.0);
        assert_eq!(f32::from(bounds.size.height), 240.0);
    }

    #[test]
    fn fixed_popup_takes_focus_on_map_and_keeps_its_bottom_anchor() {
        let rect = layout::popup_rect_for("tray-menu-1", 1800.0, 1125.0, 30.0, 900.0, 320.0, 240.0);
        let options = popup_window_options(DisplayId::new(7), rect, true);
        let WindowKind::LayerShell(layer) = options.kind else {
            panic!("expected layer shell popup");
        };
        assert_eq!(
            layer.keyboard_interactivity,
            KeyboardInteractivity::Exclusive
        );
        assert!(layer.anchor.contains(Anchor::TOP | Anchor::BOTTOM));
        assert_eq!(layer.exclusive_zone, Some(px(-1.0)));
    }

    #[test]
    fn tooltip_window_is_noninteractive_overlay_below_bar() {
        let rect = layout::tooltip_rect(
            1800.0,
            1125.0,
            30.0,
            1798.0,
            "first\nsecond",
            &mut |line: &str| line.chars().count() as f32 * 7.0,
        )
        .unwrap();
        let options = tooltip_window_options(DisplayId::new(3), rect);
        let WindowKind::LayerShell(layer) = options.kind else {
            panic!("expected layer shell tooltip");
        };
        assert_eq!(layer.namespace, layout::TOOLTIP_NAMESPACE);
        assert_eq!(layer.layer, Layer::Overlay);
        assert_eq!(layer.anchor, Anchor::TOP | Anchor::LEFT);
        assert_eq!(layer.exclusive_zone, Some(px(-1.0)));
        assert_eq!(layer.keyboard_interactivity, KeyboardInteractivity::None);
        assert!(!options.focus);
        let (top, right, bottom, left) = layer.margin.expect("margins set");
        assert_eq!(f32::from(top), rect.top);
        assert_eq!(f32::from(top), 36.0);
        assert_eq!(f32::from(right), 0.0);
        assert_eq!(f32::from(bottom), 0.0);
        assert_eq!(f32::from(left), rect.left);
        assert_eq!(
            f32::from(left) + f32::from(px(rect.width)) + layout::PANEL_GAP,
            1800.0
        );
        assert_eq!(options.display_id, Some(DisplayId::new(3)));
        let bounds = options.window_bounds.expect("bounds").get_bounds();
        assert_eq!(f32::from(bounds.size.width), rect.width);
        assert_eq!(f32::from(bounds.size.height), rect.height);
        assert!(rect.height > 30.0);
    }

    #[test]
    fn public_tooltip_signature_matches_strip_contract() {
        let _: fn(&gpui::Window, &mut gpui::App, Option<String>, f32) = tooltip;
    }

    #[test]
    fn popup_geometry_uses_panels_width_and_height_for_window_menus() {
        let panel = Panel {
            title: "Window".into(),
            radio: None,
            rows: vec![Row::Text("Close".into())],
        };
        let max_height = layout::popup_max_height(1125.0, 30.0);
        let width = crate::panels::popup_width("window-42");
        let height = crate::panels::popup_height("window-42", &panel, max_height);
        assert_eq!(width, 232.0);
        let rect = layout::popup_rect_for("window-42", 1800.0, 1125.0, 30.0, 900.0, width, height);
        assert_eq!(rect.left, 900.0);
        assert_eq!(rect.width, 232.0);
        assert_eq!(rect.top, 36.0);
        assert!(rect.height <= max_height);

        let normal_width = crate::panels::popup_width("main");
        let normal_height = crate::panels::popup_height("main", &panel, max_height);
        assert_eq!(normal_width, 380.0);
        let normal = layout::popup_rect_for(
            "main",
            1800.0,
            1125.0,
            30.0,
            900.0,
            normal_width,
            normal_height,
        );
        assert_eq!(normal.left, 710.0);
        assert_eq!(normal.width, 380.0);
    }

    #[test]
    fn tray_menu_popup_passes_through_panel_width_and_height() {
        let panel = Panel {
            title: "Example App".into(),
            radio: None,
            rows: vec![Row::Buttons(vec![Item {
                id: "tray-menu-row".into(),
                text: "Lock".into(),
                ..Default::default()
            }])],
        };
        let max_height = layout::popup_max_height(1125.0, 30.0);
        for key in ["tray-menu-7", "tray-menu-7-1_2"] {
            let width = crate::panels::popup_width(key);
            let height = crate::panels::popup_height(key, &panel, max_height);
            let rect = layout::popup_rect_for(key, 1800.0, 1125.0, 30.0, 900.0, width, height);
            assert_eq!(rect.width, width.max(1.0));
            assert_eq!(rect.height, height.clamp(1.0, max_height.max(1.0)));
            assert_eq!(rect.top, 36.0);
        }
    }

    #[test]
    fn popup_rect_uses_fixed_width_and_below_bar_origin() {
        let width = crate::panels::popup_width("main");
        let rect = layout::popup_rect_for("main", 1920.0, 1080.0, 30.0, 1900.0, width, 200.0);
        assert_eq!(rect.width, 380.0);
        assert_eq!(rect.top, 36.0);
        assert_eq!(rect.left, 1920.0 - 380.0 - layout::PANEL_GAP);
        assert_eq!(rect.height, 200.0);
    }
}
