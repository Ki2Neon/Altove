use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, Element, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, GlobalElementId, InspectorElementId, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, PaintQuad, Pixels, Point, ShapedLine,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill,
    point, prelude::*, px, relative,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::theme::{Role, color};

pub(crate) mod ime;

actions!(
    input,
    [
        Backspace,
        DeleteChar,
        Left,
        Right,
        ExtendLeft,
        ExtendRight,
        Start,
        End,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Commit,
        Revert
    ]
);

#[derive(Clone, Copy)]
pub enum InputEvent {
    Changed,
    Commit,
    Revert,
}

pub struct Input {
    pub focus: FocusHandle,
    value: String,
    placeholder: SharedString,
    anchor: usize,
    cursor: usize,
    marked: Option<Range<usize>>,
    preedit: Option<Preedit>,
    ime: Option<flume::Sender<ime::Update>>,
    composition_events: bool,
    selecting: bool,
    layout: Option<(ShapedLine, Bounds<Pixels>, Pixels)>,
}

impl EventEmitter<InputEvent> for Input {}

pub fn bind_keys(app: &mut App) {
    app.bind_keys(key_bindings());
}

pub(crate) fn has_editing_binding(key: &str) -> bool {
    key_bindings()
        .iter()
        .any(|binding| binding.keystrokes()[0].unparse() == key)
}

fn key_bindings() -> [KeyBinding; 14] {
    let context = Some("AltoveInput");
    [
        KeyBinding::new("backspace", Backspace, context),
        KeyBinding::new("delete", DeleteChar, context),
        KeyBinding::new("left", Left, context),
        KeyBinding::new("right", Right, context),
        KeyBinding::new("shift-left", ExtendLeft, context),
        KeyBinding::new("shift-right", ExtendRight, context),
        KeyBinding::new("home", Start, context),
        KeyBinding::new("end", End, context),
        KeyBinding::new("ctrl-a", SelectAll, context),
        KeyBinding::new("ctrl-c", Copy, context),
        KeyBinding::new("ctrl-x", Cut, context),
        KeyBinding::new("ctrl-v", Paste, context),
        KeyBinding::new("enter", Commit, context),
        KeyBinding::new("escape", Revert, context),
    ]
}

impl Input {
    pub fn new(placeholder: &'static str, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            value: String::new(),
            placeholder: placeholder.into(),
            anchor: 0,
            cursor: 0,
            marked: None,
            preedit: None,
            ime: None,
            composition_events: false,
            selecting: false,
            layout: None,
        }
    }

    pub fn value(&self) -> &str {
        self.preedit
            .as_ref()
            .map_or(&self.value, |preedit| &preedit.value)
    }

    pub fn with_composition_events(mut self) -> Self {
        self.composition_events = true;
        self
    }

    pub fn is_composing(&self) -> bool {
        self.preedit.is_some() || self.marked.is_some()
    }

    pub fn set(&mut self, text: String, cx: &mut Context<Self>) {
        self.value = text;
        self.anchor = self.value.len();
        self.cursor = self.anchor;
        self.marked = None;
        self.preedit = None;
        self.layout = None;
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.anchor = 0;
        self.cursor = self.value.len();
        cx.notify();
    }

    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn adjacent(&self, forward: bool) -> usize {
        let mut positions = self.value.grapheme_indices(true).map(|(index, _)| index);
        if forward {
            positions
                .find(|&index| index > self.cursor)
                .unwrap_or(self.value.len())
        } else {
            positions
                .rev()
                .find(|&index| index < self.cursor)
                .unwrap_or(0)
        }
    }

    fn move_to(&mut self, position: usize, extend: bool, cx: &mut Context<Self>) {
        self.cursor = position;
        if !extend {
            self.anchor = position;
        }
        cx.notify();
    }

    fn step(&mut self, forward: bool, extend: bool, cx: &mut Context<Self>) {
        let range = self.selection();
        let position = if extend || range.is_empty() {
            self.adjacent(forward)
        } else if forward {
            range.end
        } else {
            range.start
        };
        self.move_to(position, extend, cx);
    }

    fn delete(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection().is_empty() {
            self.anchor = self.adjacent(forward);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn copy(&self, cx: &mut App) {
        let range = self.selection();
        if !range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.value[range].to_owned()));
        }
    }

    fn mouse_offset(&self, position: Point<Pixels>) -> usize {
        if self.value.is_empty() {
            return 0;
        }
        self.layout
            .as_ref()
            .map_or(self.value.len(), |(line, bounds, scroll)| {
                line.closest_index_for_x(position.x - bounds.left() + *scroll)
            })
    }

    fn replacement_range(&self, utf16: Option<Range<usize>>) -> Range<usize> {
        utf16
            .map(|range| byte_range(&self.value, range))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection())
    }

    fn connect_ime(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ime.is_some() {
            return;
        }
        let (sender, receiver) = flume::unbounded();
        self.ime = Some(sender);
        let id = cx.entity_id();
        let hwnd = ime::hwnd(window);
        cx.on_release(move |_, _| ime::blur(hwnd, id)).detach();
        cx.on_focus_out(&self.focus, window, move |input, _, window, cx| {
            ime::blur(ime::hwnd(window), id);
            input.cancel_preedit(cx);
        })
        .detach();
        cx.spawn_in(window, async move |view, cx| {
            while let Ok(update) = receiver.recv_async().await {
                if view
                    .update_in(cx, |input, window, cx| {
                        if input.focus.is_focused(window)
                            && ime::current(ime::hwnd(window), id, update.session)
                        {
                            input.ime_event(update.event, window, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn ime_event(&mut self, event: ime::Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ime::Event::Start => {
                self.begin_preedit();
                if self.composition_events {
                    cx.emit(InputEvent::Changed);
                }
            }
            ime::Event::Cancel => self.cancel_preedit(cx),
            ime::Event::Composition {
                result,
                text,
                cursor,
            } => {
                if let Some(result) = result.filter(|result| !result.is_empty()) {
                    self.restore_preedit();
                    self.replace_text_in_range(None, &result, window, cx);
                }
                if let Some(text) = text {
                    if text.is_empty() {
                        self.cancel_preedit(cx);
                    } else {
                        self.begin_preedit();
                        let cursor = cursor.map(|cursor| cursor..cursor);
                        self.replace_and_mark_text_in_range(None, &text, cursor, window, cx);
                    }
                } else if let (Some(mark), Some(cursor)) = (&self.marked, cursor) {
                    let offset = byte_offset(&self.value[mark.clone()], cursor);
                    self.move_to(mark.start + offset, false, cx);
                }
            }
        }
    }

    fn begin_preedit(&mut self) {
        if self.preedit.is_none() {
            self.preedit = Some(Preedit {
                value: self.value.clone(),
                anchor: self.anchor,
                cursor: self.cursor,
            });
        }
    }

    fn restore_preedit(&mut self) -> bool {
        let Some(preedit) = self.preedit.take() else {
            return false;
        };
        self.value = preedit.value;
        self.anchor = preedit.anchor;
        self.cursor = preedit.cursor;
        self.marked = None;
        self.layout = None;
        true
    }

    fn cancel_preedit(&mut self, cx: &mut Context<Self>) {
        if self.restore_preedit() {
            if self.composition_events {
                cx.emit(InputEvent::Changed);
            }
            cx.notify();
        }
    }
}

struct Preedit {
    value: String,
    anchor: usize,
    cursor: usize,
}

fn byte_offset(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > utf16 {
            return index;
        }
    }
    text.len()
}

fn byte_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start = byte_offset(text, range.start);
    start..byte_offset(text, range.end).max(start)
}

fn utf16_range(text: &str, range: Range<usize>) -> Range<usize> {
    text[..range.start].encode_utf16().count()..text[..range.end].encode_utf16().count()
}

impl EntityInputHandler for Input {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = byte_range(&self.value, range);
        *actual = Some(utf16_range(&self.value, range.clone()));
        Some(self.value[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: utf16_range(&self.value, self.selection()),
            reversed: self.cursor < self.anchor,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked
            .clone()
            .map(|range| utf16_range(&self.value, range))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.preedit = None;
        if self.marked.take().is_some() {
            cx.emit(InputEvent::Changed);
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.replacement_range(range);
        let text = text.replace(['\r', '\n', '\0'], "");
        self.cursor = range.start + text.len();
        self.anchor = self.cursor;
        self.value.replace_range(range, &text);
        self.marked = None;
        self.preedit = None;
        self.layout = None;
        cx.emit(InputEvent::Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.replacement_range(range);
        let start = range.start;
        self.value.replace_range(range, text);
        self.marked = (!text.is_empty()).then_some(start..start + text.len());
        let selection = selection.map_or(text.len()..text.len(), |range| byte_range(text, range));
        self.anchor = start + selection.start;
        self.cursor = start + selection.end;
        self.layout = None;
        if self.composition_events {
            cx.emit(InputEvent::Changed);
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (line, _, scroll) = self.layout.as_ref()?;
        let range = byte_range(&self.value, range);
        Some(Bounds::from_corners(
            point(
                bounds.left() + line.x_for_index(range.start) - *scroll,
                bounds.top(),
            ),
            point(
                bounds.left() + line.x_for_index(range.end) - *scroll,
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(
            self.value[..self.mouse_offset(position)]
                .encode_utf16()
                .count(),
        )
    }
}

struct InputLine(Entity<Input>);

struct LineState {
    line: ShapedLine,
    scroll: Pixels,
    overlay: Option<PaintQuad>,
    caret: Option<PaintQuad>,
}

impl IntoElement for InputLine {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for InputLine {
    type RequestLayoutState = ();
    type PrepaintState = LineState;

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> LineState {
        let input = self.0.read(cx);
        let style = window.text_style();
        let empty = input.value.is_empty();
        let text = if empty {
            input.placeholder.clone()
        } else {
            input.value.clone().into()
        };
        let range = input.selection();
        let focused = input.focus.is_focused(window);
        let run = TextRun {
            len: text.len(),
            font: style.font(),
            color: if empty {
                color(Role::Muted).into()
            } else {
                style.color
            },
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = input.marked.as_ref().map_or_else(
            || {
                if focused && !range.is_empty() {
                    vec![
                        TextRun {
                            len: range.start,
                            ..run.clone()
                        },
                        TextRun {
                            len: range.len(),
                            color: color(Role::SelectionText).into(),
                            ..run.clone()
                        },
                        TextRun {
                            len: text.len() - range.end,
                            ..run.clone()
                        },
                    ]
                } else {
                    vec![run.clone()]
                }
            },
            |mark| {
                vec![
                    TextRun {
                        len: mark.start,
                        ..run.clone()
                    },
                    TextRun {
                        len: mark.len(),
                        underline: Some(UnderlineStyle {
                            color: Some(run.color),
                            thickness: px(1.),
                            wavy: false,
                        }),
                        ..run.clone()
                    },
                    TextRun {
                        len: text.len() - mark.end,
                        ..run.clone()
                    },
                ]
            },
        );
        let line = window.text_system().shape_line(
            text,
            style.font_size.to_pixels(window.rem_size()),
            &runs,
            None,
        );
        let caret_x = line.x_for_index(input.cursor);
        let scroll = (caret_x + px(2.) - bounds.size.width).max(px(0.));
        let x = |offset| bounds.left() + line.x_for_index(offset) - scroll;
        let overlay = (focused && !range.is_empty()).then(|| {
            fill(
                Bounds::from_corners(
                    point(x(range.start), bounds.top()),
                    point(x(range.end), bounds.bottom()),
                ),
                color(Role::Selected),
            )
        });
        let caret = (focused && range.is_empty()).then(|| {
            fill(
                Bounds::from_corners(
                    point(x(input.cursor), bounds.top()),
                    point(x(input.cursor) + px(1.), bounds.bottom()),
                ),
                color(Role::Accent),
            )
        });
        LineState {
            line,
            scroll,
            overlay,
            caret,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        state: &mut LineState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let input = self.0.read(cx);
        let focus = input.focus.clone();
        if focus.is_focused(window)
            && let Some(sender) = &input.ime
        {
            let caret = point(
                bounds.left() + state.line.x_for_index(input.cursor) - state.scroll,
                bounds.bottom(),
            );
            ime::focus(window, self.0.entity_id(), sender, caret);
        }
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.0.clone()), cx);
        if let Some(overlay) = state.overlay.take() {
            window.paint_quad(overlay);
        }
        let origin = point(bounds.left() - state.scroll, bounds.top());
        let _ = state.line.paint(origin, window.line_height(), window, cx);
        if let Some(caret) = state.caret.take() {
            window.paint_quad(caret);
        }
        self.0.update(cx, |input, _| {
            input.layout = Some((state.line.clone(), bounds, state.scroll))
        });
    }
}

impl Render for Input {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.connect_ime(window, cx);
        div()
            .id("input")
            .w_full()
            .overflow_hidden()
            .line_height(px(22.))
            .px_2()
            .py_1()
            .border_1()
            .border_color(color(Role::Border))
            .rounded_md()
            .bg(color(Role::Surface))
            .text_color(color(Role::Ink))
            .cursor(CursorStyle::IBeam)
            .key_context("AltoveInput")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Left, _, cx| this.step(false, false, cx)))
            .on_action(cx.listener(|this, _: &Right, _, cx| this.step(true, false, cx)))
            .on_action(cx.listener(|this, _: &ExtendLeft, _, cx| this.step(false, true, cx)))
            .on_action(cx.listener(|this, _: &ExtendRight, _, cx| this.step(true, true, cx)))
            .on_action(cx.listener(|this, _: &Start, _, cx| this.move_to(0, false, cx)))
            .on_action(
                cx.listener(|this, _: &End, _, cx| this.move_to(this.value.len(), false, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_action(
                cx.listener(|this, _: &Backspace, window, cx| this.delete(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &DeleteChar, window, cx| this.delete(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &Cut, window, cx| {
                if !this.selection().is_empty() {
                    this.copy(cx);
                    this.replace_text_in_range(None, "", window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Paste, window, cx| {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    this.replace_text_in_range(None, &text, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Commit, _, cx| {
                if !this.is_composing() {
                    cx.emit(InputEvent::Commit);
                }
            }))
            .on_action(cx.listener(|this, _: &Revert, _, cx| {
                if !this.is_composing() {
                    cx.emit(InputEvent::Revert);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus);
                    this.selecting = true;
                    this.move_to(this.mouse_offset(event.position), event.modifiers.shift, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.selecting {
                    this.move_to(this.mouse_offset(event.position), true, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .child(InputLine(cx.entity()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_ranges_keep_emoji_and_japanese_on_utf8_boundaries() {
        let text = "A🚲日本";
        assert_eq!(&text[byte_range(text, 1..3)], "🚲");
        assert_eq!(&text[byte_range(text, 2..4)], "🚲日");
        assert_eq!(utf16_range(text, 5..text.len()), 3..5);
    }
}
