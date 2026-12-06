use gpui::{App, Context, Global, Pixels, Point, Window, point, px};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{ClientToScreen, ScreenToClient},
    UI::WindowsAndMessaging::{
        GA_ROOT, GW_HWNDNEXT, GetAncestor, GetWindow, GetWindowRect, IsIconic, IsWindowVisible,
        WindowFromPoint,
    },
};

use super::{
    Explorer, TabDrag, owner_hwnd,
    window_chrome::{self, TabRelease},
};

struct TabDragState(Option<TabDrag>);

impl Global for TabDragState {}

enum TabDrop {
    Unmatched,
    Handled,
    Pinned,
}

pub(super) fn remember_tab_drag(drag: TabDrag, app: &mut App) {
    app.set_global(TabDragState(Some(drag)));
}

pub(super) fn forget_tab_drag(drag: TabDrag, app: &mut App) {
    if app
        .try_global::<TabDragState>()
        .and_then(|state| state.0)
        .is_some_and(|pending| pending.window == drag.window && pending.tab == drag.tab)
    {
        app.global_mut::<TabDragState>().0 = None;
    }
}

impl Explorer {
    pub(super) fn drop_tab_across_windows(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = window.window_handle();
        let Some(drag) = cx.try_global::<TabDragState>().and_then(|state| state.0) else {
            return;
        };
        if drag.window != source {
            return;
        }
        forget_tab_drag(drag, cx);
        if !self.can_transfer_tabs() || self.find_tab(drag.tab).is_none() {
            return;
        }
        let scale = window.scale_factor();
        let mut screen_position = POINT {
            x: (f32::from(position.x) * scale).round() as i32,
            y: (f32::from(position.y) * scale).round() as i32,
        };
        let owner = HWND(owner_hwnd(window) as *mut _);
        let screen_position = unsafe { ClientToScreen(owner, &mut screen_position) }
            .as_bool()
            .then_some(screen_position);
        // GPUI captures the mouse, so the release reaches the source window.
        let target = screen_position.map_or(0, |point| root_at(point).0 as isize);
        if target == owner_hwnd(window) {
            if let Some(drop) =
                screen_position.and_then(|point| window_chrome::quick_access_target(window, point))
            {
                self.pin_tab(drag, drop, window, cx);
                return;
            }
            if self.tab_strip.bounds().contains(&position) {
                self.receive_tab(drag, self.tab_insertion(position), window, cx);
                return;
            }
        }
        cx.stop_active_drag(window);
        // GPUI must return the source entity and window before the target can move a tab out of it.
        cx.defer(move |app| {
            if let Some(point) = screen_position
                && !matches!(
                    drop_on_explorer(drag, target, point, app),
                    TabDrop::Unmatched
                )
            {
                return;
            }
            if let Some(source) = source.downcast::<Self>() {
                let _ = source.update(app, |this, window, cx| {
                    if this.tabs.len() > 1
                        && let Some(index) = this.find_tab(drag.tab)
                    {
                        this.detach_tab(index, screen_position, window, cx);
                    }
                });
            }
        });
    }

    pub(super) fn finish_sole_tab_move(
        &mut self,
        release: TabRelease,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.len() != 1 || self.current().id != release.tab || !self.can_transfer_tabs() {
            return;
        }
        let drag = TabDrag {
            window: window.window_handle(),
            tab: release.tab,
            pinnable: self.current().folder_for_operation().is_some(),
        };
        if let Some(drop) = release.original_drop {
            if self.pin_tab(drag, drop, window, cx) {
                window_chrome::restore_tab_origin(window, &release.original);
            }
            return;
        }
        cx.defer(move |app| {
            if matches!(
                drop_on_explorer(drag, release.target, release.position, app),
                TabDrop::Pinned
            ) && let Some(source) = drag.window.downcast::<Self>()
            {
                let _ = source.update(app, |_, window, _| {
                    window_chrome::restore_tab_origin(window, &release.original);
                });
            }
        });
    }

    fn complete_tab_drop(
        &mut self,
        drag: TabDrag,
        mut position: POINT,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owner = HWND(owner_hwnd(window) as *mut _);
        if self.modal_settings || !unsafe { ScreenToClient(owner, &mut position) }.as_bool() {
            return;
        }
        let scale = window.scale_factor();
        let pointer = point(px(position.x as f32 / scale), px(position.y as f32 / scale));
        let strip = self.tab_strip.bounds();
        if pointer.x < strip.left()
            || pointer.x >= strip.right()
            || pointer.y < strip.top()
            || pointer.y >= strip.bottom()
        {
            return;
        }
        let target = self.tab_insertion(pointer);
        let previous_count = self.tabs.len();
        self.receive_tab(drag, target, window, cx);
        if self.tabs.len() > previous_count {
            window.activate_window();
        }
    }

    pub(super) fn tab_insertion(&self, pointer: Point<Pixels>) -> Option<u64> {
        let strip = self.tab_strip.bounds();
        if pointer.x >= strip.right() {
            return None;
        }
        let pointer = pointer - self.tab_strip.offset();
        self.tabs.iter().enumerate().find_map(|(index, tab)| {
            self.tab_strip
                .bounds_for_item(index)
                .filter(|bounds| pointer.x < bounds.left() + bounds.size.width / 2.)
                .map(|_| tab.id)
        })
    }

    pub(super) fn cancel_tab_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(drag) = cx.try_global::<TabDragState>().and_then(|state| state.0) else {
            return false;
        };
        if drag.window != window.window_handle() {
            return false;
        }
        forget_tab_drag(drag, cx);
        cx.stop_active_drag(window)
    }
}

fn drop_on_explorer(drag: TabDrag, owner: isize, position: POINT, app: &mut App) -> TabDrop {
    if owner == 0 {
        return TabDrop::Unmatched;
    }
    app.windows()
        .into_iter()
        .filter(|candidate| *candidate != drag.window)
        .filter_map(|candidate| candidate.downcast::<Explorer>())
        .find_map(|candidate| {
            candidate
                .update(app, |this, window, cx| {
                    if owner_hwnd(window) != owner {
                        return None;
                    }
                    if let Some(drop) = window_chrome::quick_access_target(window, position) {
                        return Some(if this.pin_tab(drag, drop, window, cx) {
                            TabDrop::Pinned
                        } else {
                            TabDrop::Handled
                        });
                    }
                    this.complete_tab_drop(drag, position, window, cx);
                    Some(TabDrop::Handled)
                })
                .ok()
                .flatten()
        })
        .unwrap_or(TabDrop::Unmatched)
}

fn root_at(position: POINT) -> HWND {
    let hit = unsafe { WindowFromPoint(position) };
    if hit.is_invalid() {
        hit
    } else {
        unsafe { GetAncestor(hit, GA_ROOT) }
    }
}

pub(super) fn window_at_tab_release(position: POINT, source: HWND) -> isize {
    let hit = root_at(position);
    if hit != source {
        return hit.0 as isize;
    }
    // A moved window covers the pointer. Resolve the first visible window underneath it.
    let mut candidate = source;
    while let Ok(next) = unsafe { GetWindow(candidate, GW_HWNDNEXT) } {
        if next.is_invalid() || next == candidate {
            break;
        }
        candidate = next;
        let mut bounds = RECT::default();
        if unsafe { IsWindowVisible(candidate).as_bool() && !IsIconic(candidate).as_bool() }
            && unsafe { GetWindowRect(candidate, &mut bounds) }.is_ok()
            && contains(bounds, position)
        {
            return candidate.0 as isize;
        }
    }
    0
}

fn contains(bounds: RECT, point: POINT) -> bool {
    point.x >= bounds.left
        && point.x < bounds.right
        && point.y >= bounds.top
        && point.y < bounds.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_at_drop_uses_negative_coordinates_and_excludes_right_bottom_edges() {
        let bounds = RECT {
            left: -900,
            top: -200,
            right: -200,
            bottom: 500,
        };
        assert!(contains(bounds, POINT { x: -900, y: -200 }));
        assert!(contains(bounds, POINT { x: -201, y: 499 }));
        assert!(!contains(bounds, POINT { x: -200, y: 499 }));
        assert!(!contains(bounds, POINT { x: -201, y: 500 }));
    }
}
