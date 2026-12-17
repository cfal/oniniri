//! Short-lived keyboard layer. The compositor supplies the cycle bindings.
//! Alt release commits, and a lost surface can only cancel the preview.
mod capture;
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
    layout: CardLayout,
    icons: IconView,
    visible: Vec<String>,
    images: HashMap<String, Arc<gpui::RenderImage>>,
    capture: Option<Task<()>>,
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
                            surface.load_cards(cx);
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
        let layout = CardLayout::new(
            slot.display.width,
            slot.display.height,
            preview.labels.len(),
        );
        let icons = self.icons.clone();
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
                size(px(layout.width), px(layout.height)),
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
                layout,
                icons,
                visible: Vec::new(),
                images: HashMap::new(),
                capture: None,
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
        cx.on_release(|surface, cx| {
            for (_, image) in surface.images.drain() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        self.load_cards(cx);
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

const INSET: f32 = 16.;
const GAP: f32 = 12.;
const FRAME: f32 = 10.;
const CAPTION: f32 = 52.;
const FOOTER: f32 = 30.;

#[derive(Clone, Copy)]
struct CardLayout {
    capacity: usize,
    card: f32,
    image: f32,
    width: f32,
    height: f32,
}

impl CardLayout {
    fn new(width: f32, height: f32, count: usize) -> Self {
        let room = (width - 64. - 2. * INSET).max(1.);
        let capacity = (((room + GAP) / (288. + GAP)) as usize)
            .clamp(1, 5)
            .min(count.max(1));
        let gaps = (capacity - 1) as f32 * GAP;
        let card = ((room - gaps) / capacity as f32).floor().min(404.);
        let fixed = 2. * (INSET + FRAME) + CAPTION + FOOTER;
        let image = ((card - 2. * FRAME) * 0.625)
            .round()
            .min(height - fixed - 40.)
            .max(1.);
        Self {
            capacity,
            card,
            image,
            width: 2. * INSET + gaps + card * capacity as f32,
            height: image + fixed,
        }
    }

    fn range(self, preview: &SwitchPreview) -> std::ops::Range<usize> {
        let n = preview.labels.len();
        let start = preview
            .selected
            .saturating_sub(self.capacity / 2)
            .min(n.saturating_sub(self.capacity));
        start..(start + self.capacity).min(n)
    }
}

impl Surface {
    fn load_cards(&mut self, cx: &mut Context<Self>) {
        let range = self.layout.range(&self.preview);
        let visible: Vec<_> = self.preview.labels[range]
            .iter()
            .filter_map(|entry| entry.toplevel.clone())
            .collect();
        if self.visible == visible {
            return;
        }
        let first = self.visible.is_empty();
        self.visible = visible;
        self.images.retain(|id, image| {
            if self.visible.contains(id) {
                return true;
            }
            cx.drop_image(image.clone(), None);
            false
        });
        self.capture = None;
        let mut missing: Vec<_> = self
            .visible
            .iter()
            .filter(|id| !self.images.contains_key(*id))
            .cloned()
            .collect();
        if missing.is_empty() {
            return;
        }
        if let Some(selected) = self
            .preview
            .labels
            .get(self.preview.selected)
            .and_then(|e| e.toplevel.as_ref())
        {
            missing.sort_by_key(|id| id != selected);
        }
        self.capture = Some(cx.spawn(async move |this, cx| {
            // A quick Alt+Tab usually finishes before any capture is needed.
            cx.background_executor()
                .timer(Duration::from_millis(if first { 85 } else { 24 }))
                .await;
            let (tx, rx) = async_channel::bounded(missing.len());
            let _worker = cx.background_executor().spawn(async move {
                capture::snapshots(missing, tx);
            });
            while let Ok((id, image)) = rx.recv().await {
                if this
                    .update(cx, |surface, cx| {
                        if surface.visible.contains(&id) {
                            let data = gpui::RenderImage::new(vec![image::Frame::new(image)]);
                            surface.images.insert(id, Arc::new(data));
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn card(&self, index: usize, cx: &mut Context<Self>) -> gpui::Div {
        let label = &self.preview.labels[index];
        let selected = index == self.preview.selected;
        let image = label.toplevel.as_ref().and_then(|id| self.images.get(id));
        let icon = Icon::Name(label.app_id.clone());
        let visual = if let Some(image) = image {
            gpui::img(image.clone())
                .size_full()
                .object_fit(gpui::ObjectFit::Contain)
                .into_any_element()
        } else {
            (self.icons)(&icon, 48., cx)
        };
        let accent = rgb(0xf6c85f);
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(self.layout.card))
            .p(px(FRAME - 2.))
            .border_2()
            .rounded(px(12.))
            .bg(rgb(if selected { 0x302e27 } else { 0x1c2632 }))
            .border_color(if selected { accent } else { rgb(0x2b3746) })
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .rounded(px(6.))
                    .bg(rgb(0x0c1118))
                    .w_full()
                    .h(px(self.layout.image))
                    .child(visual),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .pt(px(8.))
                    .h(px(CAPTION))
                    .gap(px(10.))
                    .child((self.icons)(&icon, 26., cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .truncate()
                                    .line_height(px(23.))
                                    .text_size(px(15.))
                                    .when(selected, |row| row.text_color(accent))
                                    .child(label.title.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .line_height(px(18.))
                                    .text_size(px(12.))
                                    .text_color(rgb(0xb2bdcc))
                                    .child(label.location.clone()),
                            ),
                    ),
            )
    }
}

impl Render for Surface {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let preview = &self.preview;
        let range = self.layout.range(preview);
        div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .p(px(INSET))
            .bg(rgb(0x111821))
            .text_color(rgb(0xebf0f5))
            .font(bar::ui_font())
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
                    .flex()
                    .flex_shrink_0()
                    .justify_center()
                    .gap(px(GAP))
                    .children(range.map(|i| self.card(i, cx)).collect::<Vec<_>>()),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_end()
                    .h(px(FOOTER))
                    .text_size(px(13.))
                    .text_color(rgb(0xb9c8da))
                    .child(format!(
                        "{} / {}",
                        preview.selected + 1,
                        preview.labels.len()
                    ))
                    .child(
                        div()
                            .truncate()
                            .child("Release Alt to select    ·    Esc to cancel"),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_card_stays_visible_through_scrolling_wrapping_and_removal() {
        let mut preview = SwitchPreview {
            labels: vec![SwitchEntry::default(); 8],
            selected: 0,
            epoch: 1,
            serial: 1,
        };
        for (width, height) in [(320., 480.), (1440., 900.), (3840., 2160.)] {
            let layout = CardLayout::new(width, height, preview.labels.len());
            assert!((1..=5).contains(&layout.capacity));
            assert!(layout.width <= width && layout.height <= height);
            for i in [0, 1, 5, 7, 0] {
                preview.selected = i;
                let range = layout.range(&preview);
                assert_eq!(range.len(), layout.capacity);
                assert!(range.contains(&i));
            }
        }
        let layout = CardLayout::new(1440., 900., 8);
        preview.labels.truncate(2);
        preview.selected = 1;
        assert_eq!(layout.range(&preview), 0..2);
    }
}
