use gpui::{App, Context, Global, Window, point, px};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::ScreenToClient,
    UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, GetCursorPos, WindowFromPoint},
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
    pub(super) fn drop_tab_across_windows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = window.window_handle();
        let Some(drag) = cx.try_global::<TabDragState>().and_then(|state| state.0) else {
            return;
        };
        if drag.window != source {
            return;
        }
        forget_tab_drag(drag, cx);
        if self.operation.is_some() || self.find_tab(drag.tab).is_none() {
            return;
        }
        let mut screen_position = POINT::default();
        if unsafe { GetCursorPos(&mut screen_position) }.is_err() {
            return;
        }
        // GPUI captures the mouse, so the release reaches the source window.
        let hit = unsafe { WindowFromPoint(screen_position) };
        let target = unsafe { GetAncestor(hit, GA_ROOT) }.0 as isize;
        if target == 0 || target == owner_hwnd(window) {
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
                    break;
                }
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
        let target = if strip.contains(&pointer) {
            let unscrolled_pointer = pointer - self.tab_strip.offset();
            self.tabs.iter().enumerate().find_map(|(index, tab)| {
                self.tab_strip
                    .bounds_for_item(index)
                    .filter(|bounds| bounds.contains(&unscrolled_pointer))
                    .map(|_| tab.id)
            })
        } else {
            None
        };
        let previous_count = self.tabs.len();
        self.receive_tab(drag, target, window, cx);
        if self.tabs.len() > previous_count {
            window.activate_window();
        }
    }
}
