use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, DispatchPhase, Element, ElementId, EntityId, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollDelta, ScrollHandle, ScrollWheelEvent, Size,
    Style, Window, div, fill, point, prelude::*, px, relative, size,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_ACTION,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};

use crate::theme::{Role, color};

const BAR_WIDTH: Pixels = px(10.);
const MIN_THUMB: Pixels = px(20.);
const WHEEL_DURATION: Duration = Duration::from_millis(140);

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
pub(super) struct WheelState(Rc<RefCell<WheelMotion>>);

#[derive(Default)]
struct WheelMotion {
    batch: WheelBatch,
    smooth: bool,
    precise: bool,
    animation: Option<WheelAnimation>,
    revision: u64,
    detents: Option<Point<f32>>,
}

struct WheelAnimation {
    axis: Axis,
    handle: ScrollHandle,
    from: Pixels,
    target: Pixels,
    visible: Pixels,
    started: Instant,
}

fn interpolate_wheel(from: Pixels, to: Pixels, elapsed: Duration) -> Pixels {
    let progress = (elapsed.as_secs_f32() / WHEEL_DURATION.as_secs_f32()).clamp(0., 1.);
    let ease = 1. - (1. - progress).powi(3);
    from + (to - from) * ease
}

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
    pub(super) fn set_smooth(&self, smooth: bool) {
        let mut state = self.0.borrow_mut();
        if state.smooth == smooth {
            return;
        }
        state.smooth = smooth;
        if smooth {
            state.detents = Some(point(
                system_wheel_amount(SPI_GETWHEELSCROLLCHARS),
                system_wheel_amount(SPI_GETWHEELSCROLLLINES),
            ));
        } else {
            state.animation = None;
        }
    }

    pub(super) fn cancel_animation(&self) {
        let mut state = self.0.borrow_mut();
        state.animation = None;
        state.batch.delta = Point::default();
        state.precise = false;
    }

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
        {
            let mut state = self.0.borrow_mut();
            if !state.batch.queued || state.batch.shift != event.modifiers.shift {
                state.precise = false;
            }
            let precise = state
                .detents
                .is_some_and(|detents| precise_wheel(event.delta, detents));
            state.precise |= precise;
            if !state.batch.push(delta, event.modifiers.shift) {
                return;
            }
        }
        let state = self.clone();
        // Windows supplies separate wheel messages for the two axes of a touchpad.
        window.on_next_frame(move |window, app| {
            let mut wheel = state.0.borrow_mut();
            let batch = std::mem::take(&mut wheel.batch);
            wheel.revision = wheel.revision.wrapping_add(1);
            let revision = wheel.revision;
            let smooth = wheel.smooth && !wheel.precise;
            let (axis, delta) = batch.movement();
            let mut continuation = wheel.animation.take().filter(|animation| {
                smooth
                    && axis == animation.axis
                    && animation.axis.offset(&animation.handle) == animation.visible
                    && (delta > px(0.)) == (animation.target > animation.visible)
            });
            let action = batch.action(|axis| {
                let handle = match axis {
                    Axis::Horizontal => horizontal.clone()?,
                    Axis::Vertical => vertical.clone()?,
                };
                let range = axis.length(handle.max_offset());
                let offset = continuation
                    .as_ref()
                    .map_or_else(|| axis.offset(&handle), |animation| animation.target);
                Some((handle, offset, range))
            });
            if let Some((axis, handle, target)) = action {
                if !smooth {
                    if axis.set_offset(&handle, target) {
                        app.notify(view);
                    }
                    return;
                }
                let from = axis.offset(&handle);
                continuation = Some(WheelAnimation {
                    axis,
                    handle,
                    from,
                    target,
                    visible: from,
                    started: Instant::now(),
                });
            }
            if let Some(animation) = continuation {
                wheel.animation = Some(animation);
                drop(wheel);
                state.request_frame(revision, view, window);
            }
        });
        window.refresh();
    }

    fn request_frame(&self, revision: u64, view: EntityId, window: &mut Window) {
        let state = self.clone();
        window.on_next_frame(move |window, app| {
            let mut wheel = state.0.borrow_mut();
            if revision != wheel.revision || wheel.batch.queued {
                return;
            }
            let Some(mut animation) = wheel.animation.take() else {
                return;
            };
            let axis = animation.axis;
            let handle = &animation.handle;
            if axis.offset(handle) != animation.visible {
                return;
            }
            let elapsed = animation.started.elapsed();
            let requested = interpolate_wheel(animation.from, animation.target, elapsed);
            if axis.set_offset(handle, requested) {
                app.notify(view);
            }
            animation.visible = axis.offset(handle);
            if elapsed < WHEEL_DURATION && animation.visible != animation.target {
                wheel.animation = Some(animation);
                drop(wheel);
                state.request_frame(revision, view, window);
            }
        });
        window.refresh();
    }
}

fn system_wheel_amount(action: SYSTEM_PARAMETERS_INFO_ACTION) -> f32 {
    let mut amount = 3u32;
    // The two GET actions write one u32 to the supplied pointer.
    let _ = unsafe {
        SystemParametersInfoW(
            action,
            0,
            Some((&mut amount as *mut u32).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    amount as f32
}

fn precise_wheel(delta: ScrollDelta, detents: Point<f32>) -> bool {
    let ScrollDelta::Lines(lines) = delta else {
        return true;
    };
    // GPUI on Windows emits line deltas for both input devices. Sub-detent
    // deltas can pass through without adding a second layer of interpolation.
    let fractional = |lines: f32, detent: f32| {
        if lines == 0. || detent == 0. {
            return false;
        }
        let ticks = lines / detent;
        (ticks - ticks.round()).abs() > 0.001
    };
    fractional(lines.x, detents.x) || fractional(lines.y, detents.y)
}

pub(super) fn scrollbars(
    vertical: Option<ScrollHandle>,
    horizontal: Option<ScrollHandle>,
) -> impl IntoElement {
    scrollbars_with_wheel(vertical, horizontal, None)
}

pub(super) fn scrollbars_with_wheel(
    vertical: Option<ScrollHandle>,
    horizontal: Option<ScrollHandle>,
    wheel: Option<WheelState>,
) -> impl IntoElement {
    div().absolute().inset_0().child(Scrollbars {
        vertical,
        horizontal,
        wheel,
    })
}

struct Scrollbars {
    vertical: Option<ScrollHandle>,
    horizontal: Option<ScrollHandle>,
    wheel: Option<WheelState>,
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
            bar.paint(&bars.drag, self.wheel.clone(), window);
        }
        if let Some(bar) = bars.horizontal.take() {
            bar.paint(&bars.drag, self.wheel.clone(), window);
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

    fn paint(self, drag: &DragState, wheel: Option<WheelState>, window: &mut Window) {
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
            if let Some(wheel) = &wheel {
                wheel.cancel_animation();
            }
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
    fn wheel_interpolation_stays_between_endpoints_at_and_past_duration() {
        assert_eq!(
            interpolate_wheel(px(-80.), px(-20.), Duration::ZERO),
            px(-80.)
        );
        let halfway = interpolate_wheel(px(-80.), px(-20.), WHEEL_DURATION / 2);
        assert!(px(-80.) < halfway && halfway < px(-20.));
        assert_eq!(
            interpolate_wheel(px(-80.), px(-20.), WHEEL_DURATION),
            px(-20.)
        );
        assert_eq!(
            interpolate_wheel(px(-20.), px(-80.), WHEEL_DURATION * 2),
            px(-80.)
        );
    }

    #[test]
    fn precise_wheel_distinguishes_full_detents_from_fractional_lines() {
        let detents = point(3., 6.);
        assert!(!precise_wheel(ScrollDelta::Lines(point(-6., 6.)), detents));
        assert!(precise_wheel(ScrollDelta::Lines(point(0., 5.95)), detents));
        assert!(precise_wheel(
            ScrollDelta::Pixels(point(px(0.), px(8.))),
            detents
        ));
    }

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
