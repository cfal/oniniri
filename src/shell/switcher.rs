//! Short-lived keyboard layer. The compositor supplies the cycle bindings.
//! Alt release commits, and a lost surface can only cancel the preview.
use super::*;
use gpui::{FocusHandle, KeyDownEvent, ModifiersChangedEvent, WeakEntity, Window, div, rgb};

type Token = (u64, u64);

pub(super) struct Picker {
    token: Token,
    window: Option<WindowHandle<Surface>>,
    closing: bool,
}

struct Surface {
    shell: WeakEntity<Shell>,
    preview: SwitchPreview,
    focus: FocusHandle,
    capacity: usize,
    activation: Option<Subscription>,
}

impl Shell {
    fn preview(&self) -> Option<&SwitchPreview> {
        self.snapshot
            .views
            .get(&Service::Desktop)?
            .switcher
            .as_ref()
    }

    pub(super) fn sync_switcher(&mut self, cx: &mut Context<Self>) {
        let current = self.preview().map(|p| (p.epoch, p.serial));
        if let Some(picker) = &self.switcher {
            if Some(picker.token) == current {
                if !picker.closing
                    && let Some(handle) = picker.window
                    && let Some(preview) = self.preview()
                {
                    let _ = handle.update(cx, |surface, _, cx| {
                        if surface.preview != *preview {
                            surface.preview = preview.clone();
                            cx.notify();
                        }
                    });
                }
                return;
            }
            if let Some(handle) = picker.window {
                close_window_deferred(handle, cx);
            }
            self.switcher = None;
        }
        let Some(token) = current else { return };
        self.hide_tooltip(cx);
        if self.popup.dismiss().is_some() {
            self.close_popup_window(cx);
        }
        self.switcher = Some(Picker {
            token,
            window: None,
            closing: false,
        });
        let Some(slot) = self
            .keyboard_target("")
            .and_then(|(id, _)| self.bars.get(&id))
        else {
            self.finish_switch(token, false, cx);
            return;
        };
        let Some(preview) = self.preview().cloned() else {
            return;
        };
        let capacity = preview
            .labels
            .len()
            .min(9)
            .min(((slot.display.height - 80.) / 36.).max(1.) as usize);
        let width = (slot.display.width - 36.).clamp(1., 520.);
        let height = capacity as f32 * 36. + 54.;
        let options = WindowOptions {
            kind: WindowKind::LayerShell(LayerShellOptions {
                namespace: "oniniri-switcher".into(),
                layer: Layer::Overlay,
                anchor: Anchor::empty(),
                exclusive_zone: Some(px(-1.)),
                keyboard_interactivity: KeyboardInteractivity::Exclusive,
                ..Default::default()
            }),
            titlebar: None,
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.), px(0.)),
                size(px(width), px(height)),
            ))),
            display_id: Some(slot.display_id),
            app_id: Some(layout::APP_ID.into()),
            ..Default::default()
        };
        let shell = cx.weak_entity();
        let open = cx.open_window(options, move |window, cx| {
            window.set_input_region(Some(&[]));
            cx.new(|cx| Surface {
                shell,
                preview,
                focus: cx.focus_handle(),
                capacity,
                activation: None,
            })
        });
        cx.spawn(async move |this, cx| {
            let result = open.await;
            let _ = this.update(cx, |shell, cx| {
                let Ok(handle) = result else {
                    shell.finish_switch(token, false, cx);
                    return;
                };
                let Some(picker) = shell
                    .switcher
                    .as_mut()
                    .filter(|p| p.token == token && !p.closing)
                else {
                    close_window_deferred(handle, cx);
                    return;
                };
                picker.window = Some(handle);
                let Some(preview) = shell.preview().cloned() else {
                    return;
                };
                if handle
                    .update(cx, |surface, window, cx| {
                        surface.preview = preview;
                        surface.install(window, cx);
                    })
                    .is_err()
                {
                    shell.finish_switch(token, false, cx);
                }
            });
        })
        .detach();
    }

    fn finish_switch(&mut self, token: Token, commit: bool, cx: &mut Context<Self>) {
        let Some(picker) = self
            .switcher
            .as_mut()
            .filter(|p| p.token == token && !p.closing)
        else {
            return;
        };
        picker.closing = true;
        if let Some(handle) = picker.window.take() {
            close_window_deferred(handle, cx);
        }
        let timer = cx.background_executor().timer(Duration::from_millis(5));
        cx.spawn(async move |this, cx| {
            // Release layer keyboard ownership before focusing a client.
            timer.await;
            let _ = this.update(cx, |shell, cx| {
                if shell.switcher.as_ref().is_none_or(|p| p.token != token) {
                    return;
                }
                let verb = if commit {
                    "switch-commit"
                } else {
                    "switch-cancel"
                };
                let mut cmd = Command::new(Service::Desktop, verb, token.1.to_string());
                cmd.epoch = token.0;
                let sent = shell.frontend.send(cmd);
                shell.report_command_result(sent, verb, cx);
            });
        })
        .detach();
    }

    pub(super) fn switch_window_closed(&mut self, id: WindowId, cx: &mut Context<Self>) {
        if let Some(picker) = &self.switcher
            && picker.window.is_some_and(|handle| handle.window_id() == id)
        {
            self.finish_switch(picker.token, false, cx);
        }
    }
}

impl Surface {
    fn finish(&self, commit: bool, cx: &mut Context<Self>) {
        let token = (self.preview.epoch, self.preview.serial);
        let weak = self.shell.clone();
        let _ = weak.update(cx, |shell, cx| shell.finish_switch(token, commit, cx));
    }

    fn install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        window.set_input_region(Some(&[]));
        self.activation = Some(cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.finish(false, cx);
            }
        }));
        // Quick taps can release Alt before Wayland maps the layer. Read
        // the initial modifier mask once the compositor has entered it.
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            for ms in [55, 450] {
                cx.background_executor()
                    .timer(Duration::from_millis(ms))
                    .await;
                let active = handle.update(cx, |_, window, cx| {
                    if window.is_window_active() {
                        if !window.modifiers().alt {
                            let _ = this.update(cx, |surface, cx| surface.finish(true, cx));
                        }
                        true
                    } else {
                        false
                    }
                });
                if !matches!(active, Ok(false)) {
                    return;
                }
            }
            let _ = this.update(cx, |surface, cx| surface.finish(false, cx));
        })
        .detach();
        cx.notify();
    }
}

impl Render for Surface {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let preview = &self.preview;
        let n = preview.labels.len();
        let start = preview
            .selected
            .saturating_sub(self.capacity / 2)
            .min(n.saturating_sub(self.capacity));
        div()
            .size_full()
            .flex()
            .flex_col()
            .p(px(10.))
            .bg(rgb(0x111821))
            .text_color(rgb(0xebf0f5))
            .font(bar::ui_font())
            .text_size(px(14.))
            .track_focus(&self.focus)
            .on_modifiers_changed(
                cx.listener(|this, event: &ModifiersChangedEvent, window, cx| {
                    if !event.modifiers.alt && window.is_window_active() {
                        this.finish(true, cx);
                    }
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if layout::is_escape_key(&event.keystroke.key) {
                    this.finish(false, cx);
                }
            }))
            .child(
                div()
                    .px(px(10.))
                    .h(px(34.))
                    .text_color(rgb(0xb9c8da))
                    .child(format!(
                        "Windows   {} / {}        Release Alt to select    ·    Esc to cancel",
                        preview.selected + 1,
                        n
                    )),
            )
            .children(
                preview
                    .labels
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(self.capacity)
                    .map(|(index, label)| {
                        div()
                            .h(px(36.))
                            .line_height(px(36.))
                            .px(px(10.))
                            .rounded(px(5.))
                            .truncate()
                            .when(index == preview.selected, |row| {
                                row.bg(rgb(0x354758)).text_color(rgb(0xf6c85f))
                            })
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(label.title.clone()),
                            )
                            .child(
                                div()
                                    .max_w(px(184.))
                                    .truncate()
                                    .text_size(px(12.))
                                    .text_color(rgb(0xc6d3e2))
                                    .child(label.location.clone()),
                            )
                    }),
            )
    }
}
