use gpui::{App, Context, Global, Pixels, Point, Window, point, px};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::{ClientToScreen, ScreenToClient},
    UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint},
};

use super::{Explorer, TabDrag, owner_hwnd, views::CAPTION_BUTTONS_WIDTH};

struct TabDragState(Option<TabDrag>);

impl Global for TabDragState {}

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
        if !unsafe { ClientToScreen(owner, &mut screen_position) }.as_bool() {
            return;
        }
        // GPUI captures the mouse, so the release reaches the source window.
        let hit = unsafe { WindowFromPoint(screen_position) };
        let target = unsafe { GetAncestor(hit, GA_ROOT) }.0 as isize;
        let viewport = window.viewport_size();
        if target == owner_hwnd(window)
            || (target == 0
                && position.x >= px(0.)
                && position.x < viewport.width
                && position.y >= px(0.)
                && position.y < viewport.height)
        {
            return;
        }
        cx.stop_active_drag(window);
        // GPUI must return the source entity and window before the target can move a tab out of it.
        cx.defer(move |app| {
            for candidate in app.windows() {
                if candidate == source {
                    continue;
                }
                let Some(candidate) = candidate.downcast::<Self>() else {
                    continue;
                };
                let found = candidate.update(app, |this, window, cx| {
                    if owner_hwnd(window) != target {
                        return false;
                    }
                    this.complete_tab_drop(drag, screen_position, window, cx);
                    true
                });
                if found.unwrap_or(false) {
                    return;
                }
            }
            if let Some(source) = source.downcast::<Self>() {
                let _ = source.update(app, |this, window, cx| {
                    if let Some(index) = this.find_tab(drag.tab) {
                        this.move_tab_to_window(index, window, cx);
                    }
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
        if pointer.y < strip.top()
            || pointer.y >= strip.bottom()
            || pointer.x < px(0.)
            || pointer.x >= window.viewport_size().width - CAPTION_BUTTONS_WIDTH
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
