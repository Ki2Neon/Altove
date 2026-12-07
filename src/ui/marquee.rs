use std::{cell::Cell, collections::HashSet, ops::Range, rc::Rc};

use gpui::{
    App, Bounds, ClickEvent, Context, DispatchPhase, Div, Element, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Rgba, ScrollHandle, Style, Styled, WeakEntity,
    Window, div, point, px,
};

use crate::theme::{Role, color};

use super::{Explorer, ItemId, Items, Tab, window_chrome};

const EDGE: Pixels = px(24.);

fn crosses_drag_threshold(distance: Point<Pixels>, threshold: Point<Pixels>) -> bool {
    distance.x.abs() >= threshold.x || distance.y.abs() >= threshold.y
}

pub(super) fn blank_click(event: &ClickEvent, window: &Window) -> bool {
    let ClickEvent::Mouse(event) = event else {
        return false;
    };
    event.up.button == MouseButton::Left
        && !crosses_drag_threshold(
            event.up.position - event.down.position,
            window_chrome::marquee_threshold(window),
        )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FileLayout {
    pub(super) left: Pixels,
    pub(super) width: Pixels,
    pub(super) height: Pixels,
    pub(super) column_pitch: Pixels,
    pub(super) row_pitch: Pixels,
    pub(super) columns: usize,
    pub(super) horizontal: bool,
}

#[derive(Clone, Copy)]
struct Geometry {
    layout: FileLayout,
    viewport: Bounds<Pixels>,
    origin: Point<Pixels>,
    rows: usize,
}

impl Geometry {
    fn span(self, bounds: Bounds<Pixels>) -> Span {
        let layout = self.layout;
        Span {
            rows: covered_slots(
                bounds.top(),
                bounds.bottom(),
                layout.row_pitch,
                layout.height,
                self.rows,
            ),
            columns: covered_slots(
                bounds.left() - layout.left,
                bounds.right() - layout.left,
                layout.column_pitch,
                layout.width,
                layout.columns,
            ),
        }
    }

    fn content_point(self, position: Point<Pixels>) -> Point<Pixels> {
        position - self.origin
    }

    fn clamped_point(self, position: Point<Pixels>) -> Point<Pixels> {
        self.content_point(point(
            position
                .x
                .clamp(self.viewport.left(), self.viewport.right()),
            position
                .y
                .clamp(self.viewport.top(), self.viewport.bottom()),
        ))
    }
}

fn covered_slots(
    start: Pixels,
    end: Pixels,
    pitch: Pixels,
    extent: Pixels,
    count: usize,
) -> Range<usize> {
    if start >= end || pitch <= px(0.) || extent <= px(0.) {
        return 0..0;
    }
    // A slot is hit when its start precedes the far edge and its end exceeds the near edge.
    let pitch = f32::from(pitch);
    let first = (((f32::from(start - extent) / pitch).floor() + 1.) as usize).min(count);
    let last = ((f32::from(end) / pitch).ceil() as usize).min(count);
    first..last.max(first)
}

#[derive(Default)]
struct Span {
    rows: Range<usize>,
    columns: Range<usize>,
}

impl Span {
    fn difference(&self, other: &Self, mut visit: impl FnMut(usize, usize)) {
        if self.columns.is_empty() {
            return;
        }
        for row in outside(&self.rows, &other.rows) {
            for column in self.columns.clone() {
                visit(row, column);
            }
        }
        if self.columns != other.columns {
            for row in self.rows.start.max(other.rows.start)..self.rows.end.min(other.rows.end) {
                for column in outside(&self.columns, &other.columns) {
                    visit(row, column);
                }
            }
        }
    }
}

fn outside(range: &Range<usize>, other: &Range<usize>) -> impl Iterator<Item = usize> {
    (range.start..range.end.min(other.start)).chain(range.start.max(other.end)..range.end)
}

#[derive(Clone, Copy)]
enum Mode {
    Replace,
    Add,
    Toggle,
}

impl Mode {
    fn new(modifiers: Modifiers) -> Self {
        if modifiers.shift {
            Self::Add
        } else if modifiers.control {
            Self::Toggle
        } else {
            Self::Replace
        }
    }

    fn selected(self, baseline: bool, inside: bool) -> bool {
        match self {
            Self::Replace => inside,
            Self::Add => baseline || inside,
            Self::Toggle => baseline ^ inside,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Data {
    view: u64,
    listing: u64,
    query: u64,
    items: usize,
}

impl Data {
    fn of(tab: &Tab) -> Self {
        let items = match tab.displayed() {
            Items::Files(rows) => rows.as_ptr().cast::<()>(),
            Items::Shell(rows) => rows.as_ptr().cast::<()>(),
        };
        Self {
            view: tab.id,
            listing: tab.generation,
            query: tab.query_generation,
            items: items as usize,
        }
    }
}

struct Gesture {
    id: u64,
    data: Data,
    layout: FileLayout,
    projection: u64,
    start: Point<Pixels>,
    anchor: Point<Pixels>,
    pointer: Point<Pixels>,
    threshold: Point<Pixels>,
    mode: Mode,
    baseline: HashSet<ItemId>,
    original_cursor: Option<usize>,
    original_anchor: Option<usize>,
    span: Span,
    allow_drag: bool,
    past_threshold: bool,
    frame_queued: bool,
}

impl Gesture {
    fn active(&self) -> bool {
        self.allow_drag && self.past_threshold
    }
}

#[derive(Default)]
pub(super) struct Selection {
    pub(super) viewport: Rc<Cell<Option<Bounds<Pixels>>>>,
    layout: Option<FileLayout>,
    gesture: Option<Gesture>,
    next_id: u64,
}

pub(super) struct Input(pub(super) WeakEntity<Explorer>);

impl IntoElement for Input {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for Input {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<gpui::ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        app: &mut App,
    ) -> (LayoutId, ()) {
        (window.request_layout(Style::default(), [], app), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) {
        let view = self.0.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, app| {
            if phase == DispatchPhase::Capture {
                let _ = view.update(app, |this, cx| {
                    if (event.dragging() && this.move_column_resize(event.position.x, cx))
                        || this.move_marquee(event, window, cx)
                    {
                        cx.stop_propagation();
                    }
                });
            }
        });
        let view = self.0.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, app| {
            if phase == DispatchPhase::Capture {
                let _ = view.update(app, |this, cx| {
                    let resize = event.button == MouseButton::Left
                        && this.move_column_resize(event.position.x, cx);
                    if resize {
                        this.finish_column_resize(false, window, cx);
                    }
                    if resize || this.finish_marquee(event, window, cx) {
                        cx.stop_propagation();
                    }
                });
            }
        });
    }
}

impl Explorer {
    pub(super) fn update_marquee_layout(
        &mut self,
        layout: FileLayout,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.marquee.layout = Some(layout);
        if self
            .marquee
            .gesture
            .as_ref()
            .is_some_and(|drag| !self.same_marquee_view(drag))
        {
            self.cancel_marquee(window, cx);
        }
    }

    fn same_marquee_view(&self, drag: &Gesture) -> bool {
        drag.data == Data::of(self.current())
            && self.marquee.layout == Some(drag.layout)
            && drag.projection == self.assets.projection.revision()
            && self.popup.is_none()
            && !self.modal_settings
            && (!drag.allow_drag || (self.current().pending.is_none() && self.editor.is_none()))
    }

    fn marquee_geometry(&self) -> Option<Geometry> {
        let layout = self.marquee.layout?;
        let viewport = self.marquee.viewport.get()?;
        let tab = self.current();
        let vertical = &tab.scroll.0.borrow().base_handle;
        let list = vertical.bounds();
        let clip = viewport.intersect(&list);
        if clip.size.width <= px(0.) || clip.size.height <= px(0.) {
            return None;
        }
        let horizontal = if layout.horizontal {
            tab.horizontal_scroll.offset().x
        } else {
            px(0.)
        };
        Some(Geometry {
            layout,
            viewport: clip,
            origin: point(
                viewport.left() + horizontal,
                list.top() + vertical.offset().y,
            ),
            rows: self.assets.projection.len(tab.displayed().len()),
        })
    }

    pub(super) fn begin_marquee(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.popup.is_some() || self.modal_settings || self.current().displayed().is_empty() {
            return;
        }
        let Some(geometry) = self.marquee_geometry() else {
            return;
        };
        if !geometry.viewport.contains(&event.position) {
            return;
        }
        let anchor = geometry.content_point(event.position);
        if self.marquee_hit_item(anchor, geometry) {
            return;
        }
        self.cancel_marquee(window, cx);
        self.marquee.next_id = self.marquee.next_id.wrapping_add(1);
        let tab = self.current();
        let id = self.marquee.next_id;
        self.marquee.gesture = Some(Gesture {
            id,
            data: Data::of(tab),
            layout: geometry.layout,
            projection: self.assets.projection.revision(),
            start: event.position,
            anchor,
            pointer: event.position,
            threshold: window_chrome::marquee_threshold(window),
            mode: Mode::new(event.modifiers),
            baseline: tab.selected.clone(),
            original_cursor: tab.cursor,
            original_anchor: tab.anchor,
            span: Span::default(),
            allow_drag: tab.pending.is_none() && self.editor.is_none(),
            past_threshold: false,
            frame_queued: false,
        });
        window_chrome::set_marquee_capture(window, Some(id));
        cx.stop_propagation();
    }

    fn marquee_hit_item(&self, point: Point<Pixels>, geometry: Geometry) -> bool {
        let layout = geometry.layout;
        let row = (f32::from(point.y) / f32::from(layout.row_pitch)).floor() as usize;
        if row >= geometry.rows || point.y < px(0.) {
            return false;
        }
        let count = self.current().displayed().len();
        let Some(slots) = self.assets.projection.item_slots(row, count) else {
            // A group header fills its entire display row.
            return true;
        };
        let x = point.x - layout.left;
        if x < px(0.) {
            return false;
        }
        let column = (f32::from(x) / f32::from(layout.column_pitch)).floor() as usize;
        column < slots.len()
            && x - layout.column_pitch * column < layout.width
            && point.y - layout.row_pitch * row < layout.height
    }

    pub(super) fn move_marquee(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(drag) = &self.marquee.gesture else {
            return false;
        };
        if event.pressed_button != Some(MouseButton::Left) || !self.same_marquee_view(drag) {
            return self.cancel_marquee(window, cx);
        }
        if self.update_marquee_pointer(event.position, window) {
            self.queue_marquee_frame(window, cx);
        }
        true
    }

    fn update_marquee_pointer(&mut self, position: Point<Pixels>, window: &mut Window) -> bool {
        let Some(drag) = self.marquee.gesture.as_mut() else {
            return false;
        };
        drag.pointer = position;
        if !drag.past_threshold && crosses_drag_threshold(position - drag.start, drag.threshold) {
            drag.past_threshold = true;
            if drag.allow_drag {
                window.focus(&self.list_focus);
                if matches!(drag.mode, Mode::Replace) {
                    self.current_mut().clear_selection();
                }
                return true;
            }
        }
        drag.active()
    }

    pub(super) fn finish_marquee(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(drag) = &self.marquee.gesture else {
            return false;
        };
        if event.button != MouseButton::Left {
            return false;
        }
        if !self.same_marquee_view(drag) {
            return self.cancel_marquee(window, cx);
        }
        if self.update_marquee_pointer(event.position, window) {
            self.step_marquee(window, cx, false);
        }
        let clicked_blank = self.marquee.gesture.take().is_some_and(|drag| {
            !drag.past_threshold
                && self.marquee_geometry().is_some_and(|geometry| {
                    geometry.viewport.contains(&event.position)
                        && !self.marquee_hit_item(geometry.content_point(event.position), geometry)
                })
        });
        window_chrome::set_marquee_capture(window, None);
        if clicked_blank {
            self.clear_workspace_click(window, cx);
        } else {
            cx.notify();
        }
        true
    }

    pub(super) fn cancel_marquee(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let Some(drag) = self.marquee.gesture.take() else {
            return false;
        };
        window_chrome::set_marquee_capture(window, None);
        if drag.active()
            && let Some(tab) = self.tabs.iter_mut().find(|tab| drag.data == Data::of(tab))
        {
            tab.selected = drag.baseline;
            tab.cursor = drag.original_cursor;
            tab.anchor = drag.original_anchor;
            self.reset_selection_panes(cx);
        }
        cx.notify();
        true
    }

    pub(super) fn marquee_capture_lost(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .marquee
            .gesture
            .as_ref()
            .is_some_and(|drag| drag.id == id)
        {
            self.cancel_marquee(window, cx);
        }
    }

    fn queue_marquee_frame(&mut self, window: &mut Window, cx: &Context<Self>) {
        let Some(drag) = self.marquee.gesture.as_mut() else {
            return;
        };
        if drag.frame_queued {
            return;
        }
        drag.frame_queued = true;
        let id = drag.id;
        let entity = cx.weak_entity();
        window.on_next_frame(move |window, app| {
            let _ = entity.update(app, |this, cx| {
                if let Some(drag) = this.marquee.gesture.as_mut().filter(|drag| drag.id == id) {
                    drag.frame_queued = false;
                    this.step_marquee(window, cx, true);
                }
            });
        });
        window.refresh();
    }

    fn step_marquee(&mut self, window: &mut Window, cx: &mut Context<Self>, autoscroll: bool) {
        let Some(drag) = self.marquee.gesture.as_ref() else {
            return;
        };
        if !self.same_marquee_view(drag) {
            self.cancel_marquee(window, cx);
            return;
        }
        let Some(mut geometry) = self.marquee_geometry() else {
            self.cancel_marquee(window, cx);
            return;
        };
        let scrolled = if autoscroll {
            let tab = self.current();
            let viewport = geometry.viewport;
            let vertical = &tab.scroll.0.borrow().base_handle;
            let y = edge_scroll(drag.pointer.y, viewport.top(), viewport.bottom());
            let vertical_change = scroll_offset(vertical, point(px(0.), y));
            let horizontal_change = if geometry.layout.horizontal {
                let x = edge_scroll(drag.pointer.x, viewport.left(), viewport.right());
                scroll_offset(&tab.horizontal_scroll, point(x, px(0.)))
            } else {
                Point::default()
            };
            let change = vertical_change + horizontal_change;
            geometry.origin += change;
            change != Point::default()
        } else {
            false
        };
        let bounds = rectangle(drag.anchor, geometry.clamped_point(drag.pointer));
        let next = geometry.span(bounds);
        self.apply_marquee_span(next);
        cx.notify();
        if scrolled {
            self.queue_marquee_frame(window, cx);
        }
    }

    fn apply_marquee_span(&mut self, next: Span) {
        let Some(drag) = self.marquee.gesture.as_mut() else {
            return;
        };
        let projection = &self.assets.projection;
        let tab = &mut self.tabs[self.active];
        let items = tab.displayed();
        let mut changes = Vec::new();
        let mut changes_in = |span: &Span, other: &Span, inside: bool| {
            span.difference(other, |row, column| {
                if let Some(index) = projection.item_slots(row, items.len()).and_then(|slots| {
                    (column < slots.len()).then(|| projection.item_index(slots.start + column))
                }) && let Some(item) = items.get(index)
                {
                    changes.push((item.id(), index, inside));
                }
            });
        };
        changes_in(&drag.span, &next, false);
        changes_in(&next, &drag.span, true);
        drag.span = next;

        let mut cursor = None;
        for (id, index, inside) in changes {
            if drag.mode.selected(drag.baseline.contains(&id), inside) {
                tab.selected.insert(id);
                cursor = Some(index);
            } else {
                tab.selected.remove(&id);
            }
        }
        if let Some(cursor) = cursor {
            tab.cursor = Some(cursor);
            tab.anchor.get_or_insert(cursor);
        } else if tab.selected.is_empty() {
            tab.clear_selection();
        }
    }

    pub(super) fn marquee_overlay(&self) -> Option<Div> {
        let drag = self.marquee.gesture.as_ref().filter(|drag| drag.active())?;
        let geometry = self.marquee_geometry()?;
        let clip_origin = self.marquee.viewport.get()?.origin;
        let anchor = geometry.origin + drag.anchor;
        let cursor = geometry.origin + geometry.clamped_point(drag.pointer);
        let bounds = rectangle(anchor, cursor).intersect(&geometry.viewport);
        if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
            return None;
        }
        let offset = bounds.origin - clip_origin;
        let accent = color(Role::Accent);
        Some(
            div()
                .absolute()
                .left(offset.x)
                .top(offset.y)
                .w(bounds.size.width)
                .h(bounds.size.height)
                .border_1()
                .border_color(accent)
                .bg(Rgba { a: 0.18, ..accent }),
        )
    }
}

fn rectangle(a: Point<Pixels>, b: Point<Pixels>) -> Bounds<Pixels> {
    Bounds::from_corners(
        point(a.x.min(b.x), a.y.min(b.y)),
        point(a.x.max(b.x), a.y.max(b.y)),
    )
}

fn edge_scroll(pointer: Pixels, start: Pixels, end: Pixels) -> Pixels {
    let zone = EDGE.min((end - start) / 2.);
    if pointer < start + zone {
        ((start + zone - pointer) / 4.).min(EDGE)
    } else if pointer > end - zone {
        -((pointer - end + zone) / 4.).min(EDGE)
    } else {
        px(0.)
    }
}

fn scroll_offset(handle: &ScrollHandle, delta: Point<Pixels>) -> Point<Pixels> {
    if delta == Point::default() {
        return delta;
    }
    let before = handle.offset();
    let limit = handle.max_offset();
    let after = point(
        (before.x + delta.x).clamp(-limit.width.max(px(0.)), px(0.)),
        (before.y + delta.y).clamp(-limit.height.max(px(0.)), px(0.)),
    );
    if before != after {
        handle.set_offset(after);
    }
    after - before
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_click_stops_at_either_drag_threshold() {
        let threshold = point(px(4.), px(6.));
        assert!(!crosses_drag_threshold(point(px(3.), px(-5.)), threshold));
        assert!(crosses_drag_threshold(point(px(4.), px(0.)), threshold));
        assert!(crosses_drag_threshold(point(px(0.), px(-6.)), threshold));
    }

    #[test]
    fn marquee_slots_exclude_touching_edges_gaps_and_blank_rows() {
        let covered = |start, end| covered_slots(px(start), px(end), px(12.), px(10.), 3);
        assert_eq!(covered(10., 12.), 1..1);
        assert_eq!(covered(9., 12.), 0..1);
        assert_eq!(covered(10., 13.), 1..2);
        assert_eq!(covered(-20., 40.), 0..3);
        assert_eq!(covered(40., 60.), 3..3);
        assert!(covered(3., 3.).is_empty());
    }

    #[test]
    fn marquee_band_changes_only_visit_new_or_removed_cells() {
        let before = Span {
            rows: 1..3,
            columns: 2..4,
        };
        let after = Span {
            rows: 2..4,
            columns: 3..5,
        };
        let mut removed = Vec::new();
        let mut added = Vec::new();
        before.difference(&after, |row, column| removed.push((row, column)));
        after.difference(&before, |row, column| added.push((row, column)));
        removed.sort_unstable();
        added.sort_unstable();
        assert_eq!(removed, [(1, 2), (1, 3), (2, 2)]);
        assert_eq!(added, [(2, 4), (3, 3), (3, 4)]);
        assert!(Mode::Add.selected(true, false));
        assert!(!Mode::Toggle.selected(true, true));
        assert!(Mode::Toggle.selected(false, true));
    }
}
