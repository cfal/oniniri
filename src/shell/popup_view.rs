//! Root view for one popup layer-shell surface. Wraps the shared `Popup`
//! component with Escape handling, on-demand focus and focus-loss reporting.

use crate::model::{Dispatch, IconView, Panel};
use crate::shell::Shell;
use crate::shell::bar::ui_font;
use crate::shell::layout::{BAR_FONT_PX, is_escape_key, suppress_repeating_escape};
use gpui::prelude::*;
use gpui::{
    Context, FocusHandle, Focusable, KeyDownEvent, Render, Subscription, WeakEntity, Window, div,
    px, rgb,
};

pub(super) struct PopupSurface {
    popup: gpui::Entity<crate::panels::Popup>,
    focus: FocusHandle,
    shell: WeakEntity<Shell>,
    seen_active: bool,
    subscriptions: Option<[Subscription; 2]>,
}

impl PopupSurface {
    pub(super) fn new(
        key: String,
        panel: Panel,
        dispatch: Dispatch,
        icons: IconView,
        shell: WeakEntity<Shell>,
        cx: &mut Context<Self>,
    ) -> Self {
        let popup = cx.new(|cx| crate::panels::Popup::new(key, panel, dispatch, icons, cx));
        Self {
            popup,
            focus: cx.focus_handle(),
            shell,
            seen_active: false,
            subscriptions: None,
        }
    }

    pub(super) fn install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let shell = self.shell.clone();
        let activation = cx.observe_window_activation(window, move |surface, window, cx| {
            let active = window.is_window_active();
            if active {
                // Sway can send enter and leave in one batch while mapping an
                // on-demand layer. Only arm dismissal for sustained focus.
                cx.on_next_frame(window, |surface, window, _| {
                    surface.seen_active = window.is_window_active();
                });
            } else if surface.seen_active {
                surface.seen_active = false;
                let window_id = window.window_handle().window_id();
                let _ = shell.update(cx, |shell, cx| shell.on_popup_blur(window_id, cx));
            }
        });
        // Toggling a radio replaces its button when the service confirms the
        // new action. Keep Escape and Tab working if the focused button went
        // away, without stealing focus from a surviving input or another app.
        let restore = cx.on_focus_lost(window, |_, window, cx| {
            if let Some(parent) = window.focus_lost_restore_target(cx) {
                window.focus(&parent, cx);
            }
        });
        self.subscriptions = Some([activation, restore]);
        let popup_focus = self.popup.focus_handle(cx);
        window.focus(&popup_focus, cx);
        window.activate_window();
    }

    pub(super) fn sync(&mut self, key: String, panel: Panel, cx: &mut Context<Self>) {
        self.popup
            .update(cx, |popup, cx| popup.sync(key, panel, cx));
        cx.notify();
    }
}

impl Render for PopupSurface {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .id("popup-root")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|_this, event: &KeyDownEvent, _window, cx| {
                if suppress_repeating_escape(&event.keystroke.key, event.is_held) {
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if is_escape_key(&event.keystroke.key) {
                    cx.stop_propagation();
                    let window_id = window.window_handle().window_id();
                    let shell = this.shell.clone();
                    let _ = shell.update(cx, |shell, cx| shell.on_popup_escape(window_id, cx));
                }
            }))
            .font(ui_font())
            .text_size(px(BAR_FONT_PX))
            .text_color(rgb(0xffffff))
            .bg(rgb(0x0f1319))
            .overflow_y_scroll()
            .child(self.popup.clone())
    }
}
