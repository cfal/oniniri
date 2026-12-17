//! Noninteractive tooltip layer root view. The window is an overlay layer
//! surface anchored below the bar with keyboard interactivity none.

use crate::shell::bar::ui_font;
use crate::shell::layout::{
    TOOLTIP_FONT_PX, TOOLTIP_LINE_HEIGHT_PX, TOOLTIP_PADDING_X, TOOLTIP_PADDING_Y,
};
use gpui::prelude::*;
use gpui::{Context, Render, Window, div, px, rgb};

pub(super) struct TooltipSurface {
    pub(super) text: String,
}

impl TooltipSurface {
    /// Keep the tooltip layer surface completely click-through. Reapplying the
    /// empty input region after the window handle exists also covers surfaces
    /// whose initial commit preceded the layer-surface configure.
    pub(super) fn install_passthrough(window: &mut Window) {
        window.set_input_region(Some(&[]));
    }
}

impl Render for TooltipSurface {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .overflow_hidden()
            .px(px(TOOLTIP_PADDING_X))
            .py(px(TOOLTIP_PADDING_Y))
            .bg(rgb(0x1b2029))
            .border_1()
            .border_color(rgb(0x2d3642))
            .text_color(rgb(0xffffff))
            .font(ui_font())
            .text_size(px(TOOLTIP_FONT_PX))
            .line_height(px(TOOLTIP_LINE_HEIGHT_PX))
            .whitespace_normal()
            .child(self.text.clone())
    }
}
