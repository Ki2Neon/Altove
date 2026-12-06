use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    App, Bounds, DispatchPhase, Element, ElementId, EntityId, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollHandle, ScrollWheelEvent, Size, Style,
    Window, div, fill, point, prelude::*, px, relative, size,
};

use crate::theme::{Role, color};

const BAR_WIDTH: Pixels = px(10.);
const MIN_THUMB: Pixels = px(20.);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Axis {
    Horizontal,
    Vertical,
}

impl Axis {
    fn coordinate(self, point: Point<Pixels>) -> Pixels {
        match self {
            Self::Horizontal => point.x,
            Self::Vertical => point.y,
        }
    }

    fn length(self, size: Size<Pixels>) -> Pixels {
        match self {
            Self::Horizontal => size.width,
            Self::Vertical => size.height,
        }
    }

    fn offset(self, handle: &ScrollHandle) -> Pixels {
        self.coordinate(handle.offset())
    }

    fn set_offset(self, handle: &ScrollHandle, value: Pixels) -> bool {
        let mut offset = handle.offset();
        let coordinate = match self {
            Self::Horizontal => &mut offset.x,
            Self::Vertical => &mut offset.y,
        };
        let value = clamp_offset(value, self.length(handle.max_offset()));
        if *coordinate == value {
            return false;
        }
        *coordinate = value;
        handle.set_offset(offset);
        true
    }
}

fn clamp_offset(value: Pixels, range: Pixels) -> Pixels {
    value.clamp(-range.max(px(0.)), px(0.))
}

#[derive(Clone, Default)]
pub(super) struct WheelState(Rc<RefCell<WheelBatch>>);

#[derive(Default)]
struct WheelBatch {
    queued: bool,
    shift: bool,
    delta: Point<Pixels>,
}

impl WheelBatch {
    fn push(&mut self, delta: Point<Pixels>, shift: bool) -> bool {
        if delta == Point::default() {
            return false;
        }
        if self.shift != shift {
            // A modifier transition starts a new direction even within one frame.
            self.delta = Point::default();
            self.shift = shift;
        }
        if shift {
            // Win32 usually supplies X already. Use Y only for an unconverted Shift+wheel.
            self.delta.x += if delta.x == px(0.) { delta.y } else { delta.x };
        } else {
            self.delta += delta;
        }
        !std::mem::replace(&mut self.queued, true)
    }

    fn movement(&self) -> (Axis, Pixels) {
        if self.delta.x.abs() > self.delta.y.abs() {
            (Axis::Horizontal, self.delta.x)
        } else {
            (Axis::Vertical, self.delta.y)
        }
    }

    fn action<Handle>(
        &self,
        geometry: impl FnOnce(Axis) -> Option<(Handle, Pixels, Pixels)>,
    ) -> Option<(Axis, Handle, Pixels)> {
        let (axis, delta) = self.movement();
        let (handle, offset, range) = geometry(axis)?;
        let target = clamp_offset(offset + delta, range);
        (target != offset).then_some((axis, handle, target))
    }
}

impl WheelState {
    pub(super) fn handle(
        &self,
        event: &ScrollWheelEvent,
        vertical: Option<ScrollHandle>,
        horizontal: Option<ScrollHandle>,
        view: EntityId,
        window: &mut Window,
        app: &mut App,
    ) {
        app.stop_propagation();
        let delta = event.delta.pixel_delta(window.line_height());
        if !self.0.borrow_mut().push(delta, event.modifiers.shift) {
            return;
        }
        let state = self.clone();
        // Windows supplies separate wheel messages for the two axes of a touchpad.
        window.on_next_frame(move |_, app| {
            let batch = std::mem::take(&mut *state.0.borrow_mut());
            let action = batch.action(|axis| {
                let handle = match axis {
                    Axis::Horizontal => horizontal.as_ref()?,
                    Axis::Vertical => vertical.as_ref()?,
                };
                Some((
                    handle,
                    axis.offset(handle),
                    axis.length(handle.max_offset()),
                ))
            });
            if let Some((axis, handle, target)) = action
                && axis.set_offset(handle, target)
            {
                app.notify(view);
            }
        });
        window.refresh();
    }
}

pub(super) fn scrollbars(
    vertical: Option<ScrollHandle>,
    horizontal: Option<ScrollHandle>,
) -> impl IntoElement {
    div().absolute().inset_0().child(Scrollbars {
        vertical,
        horizontal,
    })
}

struct Scrollbars {
    vertical: Option<ScrollHandle>,
    horizontal: Option<ScrollHandle>,
}

impl IntoElement for Scrollbars {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

type DragState = Rc<Cell<Option<Drag>>>;

#[derive(Clone, Copy)]
struct Drag {
    axis: Axis,
    grab: Pixels,
}

struct Bars {
    vertical: Option<Bar>,
    horizontal: Option<Bar>,
    drag: DragState,
}

impl Element for Scrollbars {
    type RequestLayoutState = ();
    type PrepaintState = Bars;

    fn id(&self) -> Option<ElementId> {
        Some("scrollbars".into())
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
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = Style {
            size: size(relative(1.).into(), relative(1.).into()),
            ..Default::default()
        };
        (window.request_layout(style, [], app), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) -> Bars {
        let drag = window.with_element_state(
            id.expect("scrollbars have an element id"),
            |state: Option<DragState>, _| {
                let drag = state.unwrap_or_default();
                (drag.clone(), drag)
            },
        );

        let vertical = self
            .vertical
            .as_ref()
            .filter(|handle| can_scroll(Axis::Vertical, handle));
        let horizontal = self
            .horizontal
            .as_ref()
            .filter(|handle| can_scroll(Axis::Horizontal, handle));
        let vertical_bar = vertical.and_then(|handle| {
            let top = bounds.top().max(handle.bounds().top());
            let bottom = handle
                .bounds()
                .bottom()
                .min(bounds.bottom() - gutter(horizontal.is_some()));
            Bar::new(
                Axis::Vertical,
                handle,
                Bounds::new(
                    point(bounds.right() - BAR_WIDTH, top),
                    size(BAR_WIDTH, bottom - top),
                ),
                window,
            )
        });
        let horizontal_bar = horizontal.and_then(|handle| {
            Bar::new(
                Axis::Horizontal,
                handle,
                Bounds::new(
                    point(bounds.left(), bounds.bottom() - BAR_WIDTH),
                    size(bounds.size.width - gutter(vertical.is_some()), BAR_WIDTH),
                ),
                window,
            )
        });
        if drag.get().is_some_and(|drag| match drag.axis {
            Axis::Horizontal => horizontal_bar.is_none(),
            Axis::Vertical => vertical_bar.is_none(),
        }) {
            drag.set(None);
        }
        Bars {
            vertical: vertical_bar,
            horizontal: horizontal_bar,
            drag,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        bars: &mut Bars,
        window: &mut Window,
        _: &mut App,
    ) {
        if let Some(bar) = bars.vertical.take() {
            bar.paint(&bars.drag, window);
        }
        if let Some(bar) = bars.horizontal.take() {
            bar.paint(&bars.drag, window);
        }
    }
}

fn can_scroll(axis: Axis, handle: &ScrollHandle) -> bool {
    axis.length(handle.bounds().size) > px(0.) && axis.length(handle.max_offset()) > px(0.)
}

fn gutter(visible: bool) -> Pixels {
    if visible { BAR_WIDTH } else { px(0.) }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Thumb {
    start: Pixels,
    length: Pixels,
}

impl Thumb {
    fn new(track: Pixels, viewport: Pixels, range: Pixels, offset: Pixels) -> Option<Self> {
        if track <= px(0.) || viewport <= px(0.) || range <= px(0.) {
            return None;
        }
        let length = (track * (viewport / (viewport + range))).clamp(MIN_THUMB.min(track), track);
        let start = (track - length) * (-clamp_offset(offset, range) / range);
        Some(Self { start, length })
    }

    fn drop_offset(self, position: Pixels, track: Pixels, range: Pixels) -> Option<Pixels> {
        let travel = track - self.length;
        (travel > px(0.)).then(|| -range * (position / travel).clamp(0., 1.))
    }
}

struct Bar {
    axis: Axis,
    handle: ScrollHandle,
    track: Bounds<Pixels>,
    thumb: Thumb,
    hitbox: Hitbox,
}

impl Bar {
    fn new(
        axis: Axis,
        handle: &ScrollHandle,
        track: Bounds<Pixels>,
        window: &mut Window,
    ) -> Option<Self> {
        let thumb = Thumb::new(
            axis.length(track.size),
            axis.length(handle.bounds().size),
            axis.length(handle.max_offset()),
            axis.offset(handle),
        )?;
        let hitbox = window.insert_hitbox(track, HitboxBehavior::BlockMouseExceptScroll);
        Some(Self {
            axis,
            handle: handle.clone(),
            track,
            thumb,
            hitbox,
        })
    }

    fn paint(self, drag: &DragState, window: &mut Window) {
        let Self {
            axis,
            handle,
            track,
            thumb,
            hitbox,
        } = self;
        let thumb_bounds = match axis {
            Axis::Horizontal => Bounds::new(
                track.origin + point(thumb.start, px(2.)),
                size(thumb.length, BAR_WIDTH - px(4.)),
            ),
            Axis::Vertical => Bounds::new(
                track.origin + point(px(2.), thumb.start),
                size(BAR_WIDTH - px(4.), thumb.length),
            ),
        };
        window.paint_quad(fill(track, color(Role::Panel)));
        window.paint_quad(fill(thumb_bounds, color(Role::Muted)));

        let origin = axis.coordinate(track.origin);
        let view = window.current_view();
        let down_drag = drag.clone();
        let down_handle = handle.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, app| {
            if phase != DispatchPhase::Bubble
                || event.button != MouseButton::Left
                || !hitbox.is_hovered(window)
            {
                return;
            }
            let hit = axis.coordinate(event.position) - origin;
            if (thumb.start..=thumb.start + thumb.length).contains(&hit) {
                down_drag.set(Some(Drag {
                    axis,
                    grab: hit - thumb.start,
                }));
            } else {
                let page = axis.length(down_handle.bounds().size);
                let offset =
                    axis.offset(&down_handle) + if hit < thumb.start { page } else { -page };
                if axis.set_offset(&down_handle, offset) {
                    app.notify(view);
                }
            }
            app.stop_propagation();
        });

        let move_drag = drag.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, app| {
            if phase != DispatchPhase::Capture {
                return;
            }
            let Some(drag) = move_drag.get().filter(|drag| drag.axis == axis) else {
                return;
            };
            if !event.dragging() {
                move_drag.set(None);
                return;
            }
            let position = axis.coordinate(event.position) - origin - drag.grab;
            if let Some(offset) = thumb.drop_offset(
                position,
                axis.length(track.size),
                axis.length(handle.max_offset()),
            ) && axis.set_offset(&handle, offset)
            {
                app.notify(view);
            }
            app.stop_propagation();
        });

        let up_drag = drag.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, app| {
            if phase == DispatchPhase::Capture
                && event.button == MouseButton::Left
                && up_drag.get().is_some_and(|drag| drag.axis == axis)
            {
                up_drag.set(None);
                app.stop_propagation();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_selects_only_the_dominant_axis_and_breaks_ties_vertically() {
        let mut batch = WheelBatch::default();
        assert!(batch.push(point(px(0.), px(-8.)), false));
        assert!(!batch.push(point(px(7.), px(0.)), false));
        assert_eq!(batch.movement(), (Axis::Vertical, px(-8.)));
        assert!(!batch.push(point(px(1.), px(0.)), false));
        assert_eq!(batch.movement(), (Axis::Vertical, px(-8.)));
        assert!(!batch.push(point(px(1.), px(0.)), false));
        assert_eq!(batch.movement(), (Axis::Horizontal, px(9.)));
    }

    #[test]
    fn wheel_treats_shift_as_horizontal_with_or_without_preconverted_input() {
        let mut batch = WheelBatch::default();
        assert!(!batch.push(Point::default(), true));
        assert!(batch.push(point(px(0.), px(-100.)), false));
        assert!(!batch.push(point(px(0.), px(-1.)), true));
        assert!(!batch.push(point(px(-2.), px(-99.)), true));
        assert_eq!(batch.movement(), (Axis::Horizontal, px(-3.)));
        assert!(!batch.push(point(px(0.), px(1.)), false));
        assert_eq!(batch.movement(), (Axis::Vertical, px(1.)));
    }

    #[test]
    fn wheel_does_not_fall_back_to_the_other_axis_at_an_edge() {
        let mut batch = WheelBatch::default();
        batch.push(point(px(-2.), px(-1.)), false);
        let action = batch.action(|axis| match axis {
            Axis::Horizontal => Some(((), px(-10.), px(10.))),
            Axis::Vertical => panic!("the losing axis must never be consulted"),
        });
        assert_eq!(action, None);
        assert_eq!(batch.action(|_| None::<((), Pixels, Pixels)>), None);
    }

    #[test]
    fn wheel_clamps_empty_and_shrunken_ranges_at_both_edges() {
        assert_eq!(clamp_offset(px(-2.), px(0.)), px(0.));
        assert_eq!(clamp_offset(px(-2.), px(1.)), px(-1.));
        assert_eq!(clamp_offset(px(1.), px(1.)), px(0.));
        assert_eq!(clamp_offset(px(-100.), px(35.)), px(-35.));
    }

    #[test]
    fn thumb_appears_at_first_overflow_and_reaches_both_endpoints() {
        assert_eq!(Thumb::new(px(100.), px(100.), px(0.), px(0.)), None);
        assert_eq!(Thumb::new(px(100.), px(0.), px(1.), px(0.)), None);
        assert!(Thumb::new(px(100.), px(100.), px(1.), px(0.)).is_some());

        let thumb = Thumb::new(px(100.), px(100.), px(999.), px(-999.)).unwrap();
        assert_eq!(
            thumb,
            Thumb {
                start: px(80.),
                length: px(20.)
            }
        );
        assert_eq!(thumb.drop_offset(px(-1.), px(100.), px(999.)), Some(px(0.)));
        assert_eq!(
            thumb.drop_offset(px(80.), px(100.), px(999.)),
            Some(px(-999.))
        );
        assert_eq!(
            thumb.drop_offset(px(81.), px(100.), px(999.)),
            Some(px(-999.))
        );

        let tiny = Thumb::new(px(10.), px(100.), px(999.), px(-999.)).unwrap();
        assert_eq!(
            tiny,
            Thumb {
                start: px(0.),
                length: px(10.)
            }
        );
        assert_eq!(tiny.drop_offset(px(1.), px(10.), px(999.)), None);
    }
}
