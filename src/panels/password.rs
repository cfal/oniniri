//! Password input row: a real GPUI text input with IME support whose display
//! is masked. The editing buffer is kept separate from rendering so its
//! Unicode/UTF-16 and selection behavior can be tested without a window.

use std::ops::Range;

use gpui::{
    App, Bounds, Context, CursorStyle, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, FocusHandle, Focusable, GlobalElementId, InspectorElementId, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, Render,
    Role, ShapedLine, SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, div,
    fill, point, prelude::*, px, rgb, rgba, size,
};

use super::{
    ACCENT, BORDER, INPUT_BG, MUTED, PanelBackspace, PanelDelete, PanelEnd, PanelHome, PanelLeft,
    PanelPaste, PanelRight, PanelSelectAll, PanelSelectLeft, PanelSelectRight, PanelSubmit, TEXT,
};
use crate::model::{Action, Command, Dispatch};

const BULLET: &str = "•";
const BULLET_LEN: usize = '•'.len_utf8();
const PLACEHOLDER: &str = "Enter password";

/// The editable text state for a password field. All ranges are UTF-8 byte
/// offsets into `content` and always land on character boundaries.
#[derive(Clone, Debug, Default)]
pub(crate) struct PasswordEditor {
    pub content: String,
    pub selected_range: Range<usize>,
    pub selection_reversed: bool,
    pub marked_range: Option<Range<usize>>,
}

impl PasswordEditor {
    pub fn clear(&mut self) {
        self.content.clear();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    pub fn masked_text(&self) -> String {
        BULLET.repeat(self.content.chars().count())
    }

    pub fn display_index(&self, content_byte: usize) -> usize {
        let byte = floor_boundary(&self.content, content_byte.min(self.content.len()));
        self.content[..byte].chars().count() * BULLET_LEN
    }

    pub fn cursor_display_index(&self) -> usize {
        self.display_index(self.cursor_offset())
    }

    pub fn display_index_for_utf16(&self, offset_utf16: usize) -> usize {
        self.display_index(Self::offset_from_utf16(&self.content, offset_utf16))
    }

    pub fn char_count(&self) -> usize {
        self.content.chars().count()
    }

    pub fn content_byte_for_boundary_chars(&self, chars: usize) -> usize {
        self.content
            .char_indices()
            .nth(chars)
            .map_or(self.content.len(), |(idx, _)| idx)
    }

    pub fn utf16_offset_for_display_index(&self, display_index: usize) -> usize {
        let chars = (display_index / BULLET_LEN).min(self.char_count());
        let byte = self.content_byte_for_boundary_chars(chars);
        self.content[..byte].encode_utf16().count()
    }

    pub fn offset_from_utf16(text: &str, offset: usize) -> usize {
        let mut utf8 = 0;
        let mut utf16 = 0;
        for ch in text.chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    pub fn offset_to_utf16(text: &str, offset: usize) -> usize {
        let offset = floor_boundary(text, offset.min(text.len()));
        text[..offset].encode_utf16().count()
    }

    pub fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let start = Self::offset_from_utf16(&self.content, range.start);
        let end = Self::offset_from_utf16(&self.content, range.end);
        if start <= end { start..end } else { end..start }
    }

    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        Self::offset_to_utf16(&self.content, range.start)
            ..Self::offset_to_utf16(&self.content, range.end)
    }

    pub fn text_for_range(&self, range_utf16: &Range<usize>) -> (String, Range<usize>) {
        let range = self.range_from_utf16(range_utf16);
        let actual = self.range_to_utf16(&range);
        (self.content[range].to_string(), actual)
    }

    pub fn selected_utf16(&self) -> (Range<usize>, bool) {
        (
            self.range_to_utf16(&self.selected_range),
            self.selection_reversed,
        )
    }

    pub fn set_selected_utf16(&mut self, range_utf16: &Range<usize>, reversed: bool) {
        let range = self.range_from_utf16(range_utf16);
        self.selected_range = range;
        self.selection_reversed = reversed;
    }

    pub fn text_length_utf16(&self) -> usize {
        self.content.encode_utf16().count()
    }

    pub fn marked_utf16(&self) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|r| self.range_to_utf16(r))
    }

    pub fn unmark(&mut self) {
        self.marked_range = None;
    }

    fn replace_byte_range(&mut self, range: Range<usize>, new_text: &str) {
        let start = floor_boundary(&self.content, range.start.min(self.content.len()));
        let end = ceil_boundary(&self.content, range.end.clamp(start, self.content.len()));
        self.content.replace_range(start..end, new_text);
        let cursor = start + new_text.len();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    fn target_range(&self, range_utf16: Option<&Range<usize>>) -> Range<usize> {
        if let Some(range) = range_utf16 {
            self.range_from_utf16(range)
        } else if let Some(marked) = self.marked_range.clone() {
            marked
        } else {
            self.selected_range.clone()
        }
    }

    pub fn replace_utf16(&mut self, range_utf16: Option<&Range<usize>>, new_text: &str) {
        let range = self.target_range(range_utf16);
        let text = sanitize(new_text);
        self.replace_byte_range(range, &text);
    }

    pub fn replace_and_mark_utf16(
        &mut self,
        range_utf16: Option<&Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<&Range<usize>>,
    ) {
        let range = self.target_range(range_utf16);
        let text = sanitize(new_text);
        let start = floor_boundary(&self.content, range.start.min(self.content.len()));
        let end = ceil_boundary(&self.content, range.end.clamp(start, self.content.len()));
        self.content.replace_range(start..end, &text);
        if text.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(start..start + text.len());
        }

        let insertion_start_utf16 = Self::offset_to_utf16(&self.content, start);
        let inserted_utf16 = text.encode_utf16().count();
        self.selected_range = match new_selected_range_utf16 {
            Some(selected) => {
                let start_utf16 = insertion_start_utf16 + selected.start.min(inserted_utf16);
                let end_utf16 = insertion_start_utf16 + selected.end.min(inserted_utf16);
                let start = Self::offset_from_utf16(&self.content, start_utf16);
                let end = Self::offset_from_utf16(&self.content, end_utf16);
                if start <= end { start..end } else { end..start }
            }
            None => {
                let cursor = start + text.len();
                cursor..cursor
            }
        };
        self.selection_reversed = false;
    }

    pub fn paste_text(&mut self, text: &str) {
        self.replace_utf16(None, text);
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .char_indices()
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .char_indices()
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    pub(crate) fn move_to(&mut self, offset: usize) {
        let offset = floor_boundary(&self.content, offset.min(self.content.len()));
        self.selected_range = offset..offset;
        self.selection_reversed = false;
    }

    pub(crate) fn select_to(&mut self, offset: usize) {
        let offset = floor_boundary(&self.content, offset.min(self.content.len()));
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
    }

    pub fn left(&mut self) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            self.move_to(prev);
        } else {
            let start = self.selected_range.start;
            self.move_to(start);
        }
    }

    pub fn right(&mut self) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.selected_range.end);
            self.move_to(next);
        } else {
            let end = self.selected_range.end;
            self.move_to(end);
        }
    }

    pub fn select_left(&mut self) {
        let prev = self.previous_boundary(self.cursor_offset());
        self.select_to(prev);
    }

    pub fn select_right(&mut self) {
        let next = self.next_boundary(self.cursor_offset());
        self.select_to(next);
    }

    pub fn select_all(&mut self) {
        self.move_to(0);
        self.select_to(self.content.len());
    }

    pub fn home(&mut self) {
        self.move_to(0);
    }

    pub fn end(&mut self) {
        self.move_to(self.content.len());
    }

    pub fn backspace(&mut self) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if prev == self.cursor_offset() {
                return;
            }
            self.selected_range = prev..self.cursor_offset();
            self.selection_reversed = false;
        }
        self.replace_utf16(None, "");
    }

    pub fn delete(&mut self) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if next == self.cursor_offset() {
                return;
            }
            self.selected_range = self.cursor_offset()..next;
            self.selection_reversed = false;
        }
        self.replace_utf16(None, "");
    }
}

pub fn sanitize(text: &str) -> String {
    text.chars()
        .filter(|ch| *ch != '\n' && *ch != '\r')
        .collect()
}

fn floor_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn ceil_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

// ---------------------------------------------------------------------------
// GPUI entity
// ---------------------------------------------------------------------------

pub(crate) struct PasswordField {
    pub slot: usize,
    pub label: String,
    pub placeholder: SharedString,
    pub focus_handle: FocusHandle,
    pub editor: PasswordEditor,
    pub submit: Command,
    pub dispatch: Dispatch,
    is_selecting: bool,
    last_layout: Option<ShapedLine>,
    last_shaped_text: Option<String>,
    last_bounds: Option<Bounds<Pixels>>,
}

impl PasswordField {
    pub fn new(
        slot: usize,
        label: String,
        submit: Command,
        dispatch: Dispatch,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            slot,
            label,
            placeholder: SharedString::new_static(PLACEHOLDER),
            focus_handle: cx.focus_handle().tab_stop(true),
            editor: PasswordEditor::default(),
            submit,
            dispatch,
            is_selecting: false,
            last_layout: None,
            last_shaped_text: None,
            last_bounds: None,
        }
    }

    /// Clear the sensitive buffer without needing a window (used from
    /// `Popup::sync` when the panel changes).
    pub fn reset_without_window(&mut self, cx: &mut Context<Self>) {
        self.editor.clear();
        self.is_selecting = false;
        self.last_layout = None;
        self.last_shaped_text = None;
        self.last_bounds = None;
        cx.notify();
    }

    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_without_window(cx);
        window.notify_text_input_changed(&self.focus_handle);
        window.notify_text_selection_changed(&self.focus_handle);
    }

    fn after_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_input_changed(&self.focus_handle);
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn after_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn on_backspace(&mut self, _: &PanelBackspace, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.backspace();
        self.after_edit(window, cx);
    }

    fn on_delete(&mut self, _: &PanelDelete, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.delete();
        self.after_edit(window, cx);
    }

    fn on_left(&mut self, _: &PanelLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.left();
        self.after_selection(window, cx);
    }

    fn on_right(&mut self, _: &PanelRight, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.right();
        self.after_selection(window, cx);
    }

    fn on_select_left(&mut self, _: &PanelSelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.select_left();
        self.after_selection(window, cx);
    }

    fn on_select_right(
        &mut self,
        _: &PanelSelectRight,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.select_right();
        self.after_selection(window, cx);
    }

    fn on_select_all(&mut self, _: &PanelSelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.select_all();
        self.after_selection(window, cx);
    }

    fn on_home(&mut self, _: &PanelHome, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.home();
        self.after_selection(window, cx);
    }

    fn on_end(&mut self, _: &PanelEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.end();
        self.after_selection(window, cx);
    }

    fn on_paste(&mut self, _: &PanelPaste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.editor.paste_text(&text);
            self.after_edit(window, cx);
        }
    }

    fn on_submit(&mut self, _: &PanelSubmit, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.marked_range.is_some() {
            self.editor.unmark();
            self.after_edit(window, cx);
            return;
        }
        if self.editor.content.is_empty() {
            return;
        }
        let value = std::mem::take(&mut self.editor.content);
        let mut command = self.submit.clone();
        command.input = value;
        let x = f32::from(window.mouse_position().x);
        let dispatch = self.dispatch.clone();
        dispatch(Action::Send(command), x, window, cx);
        self.reset(window, cx);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        window.request_virtual_keyboard();
        window.focus(&self.focus_handle, cx);
        let index = self.index_for_position(event.position);
        if event.modifiers.shift {
            self.editor.select_to(index);
        } else {
            self.editor.move_to(index);
        }
        self.after_selection(window, cx);
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = false;
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting && event.dragging() {
            let index = self.index_for_position(event.position);
            self.editor.select_to(index);
            self.after_selection(window, cx);
        }
    }

    fn index_for_position(&self, position: Point<Pixels>) -> usize {
        let Some(bounds) = self.last_bounds.as_ref() else {
            return self.editor.content.len();
        };
        let Some(line) = self.last_layout.as_ref() else {
            return self.editor.content.len();
        };
        if self.editor.content.is_empty() {
            return 0;
        }
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.editor.content.len();
        }
        let display_index = line.closest_index_for_x(position.x - bounds.left());
        let chars = (display_index / BULLET_LEN).min(self.editor.char_count());
        self.editor.content_byte_for_boundary_chars(chars)
    }
}

impl Focusable for PasswordField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PasswordField {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .w_full()
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(rgb(MUTED))
                    .child(self.label.clone()),
            )
            .child(
                div()
                    .id(("password-input", self.slot as u64))
                    .key_context("PanelPasswordInput")
                    .track_focus(&self.focus_handle)
                    .tab_stop(true)
                    .role(Role::PasswordInput)
                    .aria_label(self.label.clone())
                    .aria_description("Password field")
                    .cursor(CursorStyle::IBeam)
                    .on_action(cx.listener(Self::on_backspace))
                    .on_action(cx.listener(Self::on_delete))
                    .on_action(cx.listener(Self::on_left))
                    .on_action(cx.listener(Self::on_right))
                    .on_action(cx.listener(Self::on_select_left))
                    .on_action(cx.listener(Self::on_select_right))
                    .on_action(cx.listener(Self::on_select_all))
                    .on_action(cx.listener(Self::on_home))
                    .on_action(cx.listener(Self::on_end))
                    .on_action(cx.listener(Self::on_paste))
                    .on_action(cx.listener(Self::on_submit))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .h(px(36.))
                    .w_full()
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .bg(rgb(INPUT_BG))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded(px(8.))
                    .focus(|style| style.border_color(rgb(ACCENT)))
                    .child(PasswordTextElement { input: cx.entity() }),
            )
    }
}

impl EntityInputHandler for PasswordField {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (text, actual) = self.editor.text_for_range(&range_utf16);
        *actual_range = Some(actual);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let (range, reversed) = self.editor.selected_utf16();
        Some(UTF16Selection { range, reversed })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.editor.marked_utf16()
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.unmark();
        self.after_edit(window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.replace_utf16(range_utf16.as_ref(), new_text);
        self.after_edit(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.replace_and_mark_utf16(
            range_utf16.as_ref(),
            new_text,
            new_selected_range_utf16.as_ref(),
        );
        self.after_edit(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let line = self.last_layout.as_ref()?;
        let expected = if self.editor.content.is_empty() {
            self.placeholder.to_string()
        } else {
            self.editor.masked_text()
        };
        if self.last_shaped_text.as_deref() != Some(expected.as_str()) {
            return None;
        }
        let start = self.editor.display_index_for_utf16(range_utf16.start);
        let end = self.editor.display_index_for_utf16(range_utf16.end);
        Some(Bounds::from_corners(
            point(bounds.left() + line.x_for_index(start), bounds.top()),
            point(bounds.left() + line.x_for_index(end), bounds.bottom()),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let expected = if self.editor.content.is_empty() {
            self.placeholder.to_string()
        } else {
            self.editor.masked_text()
        };
        let bounds = self.last_bounds.as_ref()?;
        let line = self.last_layout.as_ref()?;
        if self.last_shaped_text.as_deref() != Some(expected.as_str()) {
            return None;
        }
        let local = bounds.localize(&position)?;
        let display_index = line.closest_index_for_x(local.x);
        Some(self.editor.utf16_offset_for_display_index(display_index))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor
            .set_selected_utf16(&range_utf16, self.editor.selection_reversed);
        self.after_selection(window, cx);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.editor.text_length_utf16())
    }
}

struct PasswordTextElement {
    input: Entity<PasswordField>,
}

struct PasswordPrepaint {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl Element for PasswordTextElement {
    type RequestLayoutState = ();
    type PrepaintState = PasswordPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content_empty = input.editor.content.is_empty();
        let display_text: SharedString = if content_empty {
            input.placeholder.clone()
        } else {
            input.editor.masked_text().into()
        };
        let style = window.text_style();
        let text_color = if content_empty {
            rgb(MUTED).into()
        } else {
            rgb(TEXT).into()
        };
        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if !content_empty && let Some(marked) = input.editor.marked_range.clone() {
            let start = input.editor.display_index(marked.start);
            let end = input.editor.display_index(marked.end);
            vec![
                TextRun {
                    len: start,
                    ..run.clone()
                },
                TextRun {
                    len: end.saturating_sub(start),
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len().saturating_sub(end),
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);
        let cursor_index = input.editor.cursor_display_index();
        let cursor_pos = line.x_for_index(cursor_index);
        let selected_range = input.editor.selected_range.clone();
        let (selection, cursor) = if content_empty || selected_range.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_pos, bounds.top()),
                        size(px(2.), bounds.bottom() - bounds.top()),
                    ),
                    rgb(ACCENT),
                )),
            )
        } else {
            let start = input.editor.display_index(selected_range.start);
            let end = input.editor.display_index(selected_range.end);
            (
                Some(fill(
                    Bounds::from_corners(
                        point(bounds.left() + line.x_for_index(start), bounds.top()),
                        point(bounds.left() + line.x_for_index(end), bounds.bottom()),
                    ),
                    rgba(0x63e1a240),
                )),
                None,
            )
        };
        PasswordPrepaint {
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        let line = prepaint.line.take().unwrap();
        let _ = line.paint(
            bounds.origin,
            window.line_height(),
            gpui::TextAlign::Left,
            None,
            window,
            cx,
        );
        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }
        let shaped_text = line.text.to_string();
        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(line);
            input.last_shaped_text = Some(shaped_text);
            input.last_bounds = Some(bounds);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_move_select_and_delete_ascii() {
        let mut e = PasswordEditor::default();
        e.replace_utf16(None, "secret");
        assert_eq!(e.content, "secret");
        assert_eq!(e.selected_range, 6..6);
        e.left();
        e.left();
        assert_eq!(e.cursor_offset(), 4);
        e.replace_utf16(None, "X");
        assert_eq!(e.content, "secrXet");
        assert_eq!(e.cursor_offset(), 5);
        e.backspace();
        assert_eq!(e.content, "secret");
        assert_eq!(e.cursor_offset(), 4);
        e.delete();
        assert_eq!(e.content, "secrt");
        assert_eq!(e.cursor_offset(), 4);
    }

    #[test]
    fn selection_replace() {
        let mut e = PasswordEditor::default();
        e.replace_utf16(None, "abcdef");
        e.home();
        e.select_right();
        e.select_right();
        assert_eq!(e.selected_range, 0..2);
        assert_eq!(&e.content[e.selected_range.clone()], "ab");
        e.replace_utf16(None, "XY");
        assert_eq!(e.content, "XYcdef");
        assert_eq!(e.selected_range, 2..2);

        e.select_all();
        assert_eq!(e.selected_range, 0..e.content.len());
        assert_eq!(&e.content[e.selected_range.clone()], "XYcdef");
        e.backspace();
        assert_eq!(e.content, "");
    }

    #[test]
    fn shifts_selection_and_collapses() {
        let mut e = PasswordEditor::default();
        e.replace_utf16(None, "hello");
        e.home();
        e.select_left();
        assert_eq!(e.selected_range, 0..0);
        e.select_right();
        e.select_right();
        assert_eq!(e.selected_range, 0..2);
        e.left();
        assert_eq!(e.selected_range, 0..0);
        e.select_all();
        e.right();
        assert_eq!(e.selected_range, 5..5);
    }

    #[test]
    fn masking_preserves_one_bullet_per_character() {
        let mut e = PasswordEditor::default();
        assert_eq!(e.masked_text(), "");
        e.replace_utf16(None, "päss🔒");
        assert_eq!(e.content.chars().count(), 5);
        assert_eq!(e.masked_text(), "•••••");
        assert_eq!(e.masked_text().len(), 5 * BULLET_LEN);
    }

    #[test]
    fn utf16_ranges_handle_multibyte_and_emoji() {
        let mut e = PasswordEditor::default();
        e.replace_utf16(None, "a🔒b");
        // UTF-16: 'a' = 1 unit, '🔒' = 2 units, 'b' = 1 unit.
        assert_eq!(e.text_length_utf16(), 4);
        let (text, actual) = e.text_for_range(&Range { start: 1, end: 3 });
        assert_eq!(text, "🔒");
        assert_eq!(actual, 1..3);

        e.select_all();
        e.set_selected_utf16(&(1..3), false);
        assert_eq!(e.selected_range, 1..5);
        assert_eq!(&e.content[e.selected_range.clone()], "🔒");

        e.end();
        e.backspace();
        assert_eq!(e.content, "a🔒");
        assert_eq!(e.cursor_offset(), e.content.len());
        e.backspace();
        assert_eq!(e.content, "a");
    }

    #[test]
    fn ime_composition_marks_and_replaces_range() {
        let mut e = PasswordEditor::default();
        e.replace_utf16(None, "ab");
        // Compose at the end: marked text replaces the selection.
        e.replace_and_mark_utf16(None, "に", Some(&(1..1)));
        assert_eq!(e.content, "abに");
        assert_eq!(e.marked_range, Some(2..5));
        assert_eq!(e.marked_utf16(), Some(2..3));
        // Update the composition in place.
        e.replace_and_mark_utf16(None, "日本", Some(&(2..2)));
        assert_eq!(e.content, "ab日本");
        assert_eq!(e.marked_range, Some(2..8));
        // Commit by unmarking.
        e.unmark();
        assert_eq!(e.marked_range, None);
        assert_eq!(e.content, "ab日本");
        // Empty replacement cancels the marked range.
        e.replace_and_mark_utf16(Some(&(2..3)), "x", None);
        assert_eq!(e.content, "abx本");
        assert!(e.marked_range.is_some());
        e.replace_and_mark_utf16(None, "", None);
        assert_eq!(e.marked_range, None);
    }

    #[test]
    fn newlines_are_stripped_from_password_input() {
        let mut e = PasswordEditor::default();
        e.paste_text("line1\nline2\r\n");
        assert_eq!(e.content, "line1line2");
        assert_eq!(e.cursor_offset(), e.content.len());
    }

    #[test]
    fn mouse_index_maps_masked_display_to_content() {
        let mut e = PasswordEditor::default();
        e.replace_utf16(None, "a🔒b");
        // Display positions are bullet byte boundaries: 0,3,6,9.
        assert_eq!(e.utf16_offset_for_display_index(0), 0);
        assert_eq!(e.utf16_offset_for_display_index(3), 1);
        assert_eq!(e.utf16_offset_for_display_index(6), 3);
        assert_eq!(e.utf16_offset_for_display_index(9), 4);
        assert_eq!(e.utf16_offset_for_display_index(100), 4);
    }

    #[test]
    fn display_indices_map_from_utf16_offsets() {
        let mut e = PasswordEditor::default();
        e.replace_utf16(None, "a🔒b");
        assert_eq!(e.display_index_for_utf16(0), 0);
        assert_eq!(e.display_index_for_utf16(1), BULLET_LEN);
        assert_eq!(e.display_index_for_utf16(3), 2 * BULLET_LEN);
        assert_eq!(e.display_index_for_utf16(4), 3 * BULLET_LEN);
    }

    #[test]
    fn clear_removes_content_and_composition() {
        let mut e = PasswordEditor::default();
        e.replace_and_mark_utf16(None, "secret", None);
        e.clear();
        assert_eq!(e.content, "");
        assert_eq!(e.selected_range, 0..0);
        assert_eq!(e.marked_range, None);
        assert_eq!(e.masked_text(), "");
    }

    #[test]
    fn utf16_conversion_handles_offsets_inside_surrogates() {
        let text = "🔒x";
        // An offset that lands in the middle of the surrogate pair clamps to
        // the next complete character.
        assert_eq!(PasswordEditor::offset_from_utf16(text, 1), "🔒".len());
        assert_eq!(PasswordEditor::offset_to_utf16(text, "🔒".len()), 2);
        assert_eq!(PasswordEditor::offset_to_utf16(text, 1), 0);
    }
}
