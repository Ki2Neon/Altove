use std::{cell::RefCell, collections::HashMap};

use gpui::{Bounds, Pixels, ScrollHandle, Window, point, px};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{ClientToScreen, ScreenToClient},
    System::SystemServices::{MK_LBUTTON, MK_RBUTTON},
    UI::{
        HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
        Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            DefWindowProcW, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION,
            HTCLIENT, HTCLOSE, HTLEFT, HTMAXBUTTON, HTMINBUTTON, HTRIGHT, HTTOP, HTTOPLEFT,
            HTTOPRIGHT, IsZoomed, SM_CXDRAG, SM_CYDRAG, SM_CYFRAME, SW_RESTORE, SWP_NOACTIVATE,
            SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow, WM_CANCELMODE, WM_CAPTURECHANGED,
            WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN,
            WM_NCRBUTTONDOWN, WM_NCRBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP,
        },
    },
};

use super::{Settings, owner_hwnd, views::TAB_ROW_HEIGHT};

thread_local! {
    static WINDOWS: RefCell<HashMap<isize, Chrome>> = RefCell::new(HashMap::new());
}

const SUBCLASS_ID: usize = 1;

struct Chrome {
    settings: Settings,
    tabs: Vec<Bounds<Pixels>>,
    tab_strip: Bounds<Pixels>,
    tab_buttons: [Bounds<Pixels>; 2],
    caption_buttons: Option<Bounds<Pixels>>,
    right_drag: Option<RightDrag>,
}

#[derive(Clone, Copy)]
struct RightDrag {
    down: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    start: POINT,
    window: RECT,
    threshold: POINT,
    moving: bool,
}

pub(super) fn install(window: &Window, settings: Settings) {
    let id = owner_hwnd(window);
    let hwnd = HWND(id as *mut _);
    if id != 0 && unsafe { SetWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID, 0) }.as_bool() {
        WINDOWS.with_borrow_mut(|windows| {
            windows.insert(
                id,
                Chrome {
                    settings,
                    tabs: Vec::new(),
                    tab_strip: Bounds::default(),
                    tab_buttons: [Bounds::default(); 2],
                    caption_buttons: None,
                    right_drag: None,
                },
            );
        });
    }
}

pub(super) fn is_installed(window: &Window) -> bool {
    WINDOWS.with_borrow(|windows| windows.contains_key(&owner_hwnd(window)))
}

pub(super) fn tab_controls(
    bounds: &[Bounds<Pixels>],
    scroll: &ScrollHandle,
    tab_count: usize,
    window: &Window,
) {
    if let [strip, new_tab, merge, ..] = bounds {
        with_chrome(HWND(owner_hwnd(window) as *mut _), |chrome| {
            chrome.tab_strip = *strip;
            chrome.tab_buttons = [*new_tab, *merge];
            chrome.tabs.clear();
            let offset = scroll.offset();
            chrome.tabs.extend((0..tab_count).filter_map(|index| {
                let mut tab = scroll.bounds_for_item(index)?;
                tab.origin += offset;
                Some(tab)
            }));
        });
    }
}

pub(super) fn titlebar(bounds: Vec<Bounds<Pixels>>, window: &mut Window, _: &mut gpui::App) {
    with_chrome(HWND(owner_hwnd(window) as *mut _), |chrome| {
        chrome.caption_buttons = bounds.last().copied();
    });
}

fn with_chrome<T>(hwnd: HWND, update: impl FnOnce(&mut Chrome) -> T) -> Option<T> {
    WINDOWS.with_borrow_mut(|windows| windows.get_mut(&(hwnd.0 as isize)).map(update))
}

unsafe extern "system" fn subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    match message {
        WM_NCHITTEST => {
            if let Some(hit) = titlebar_hit(hwnd, wparam, lparam) {
                return hit;
            }
        }
        WM_RBUTTONDOWN | WM_NCRBUTTONDOWN => {
            if begin_right_drag(hwnd, message, wparam, lparam) {
                return LRESULT(0);
            }
        }
        WM_MOUSEMOVE => {
            if move_right_drag(hwnd, wparam, lparam) {
                return LRESULT(0);
            }
        }
        WM_RBUTTONUP | WM_NCRBUTTONUP => {
            if let Some(drag) = take_right_drag(hwnd) {
                release_capture(hwnd);
                if !drag.moving {
                    // Deliver the saved click through GPUI's original handlers at its press position.
                    let (up, flags) = if drag.down == WM_RBUTTONDOWN {
                        (WM_RBUTTONUP, wparam)
                    } else {
                        (WM_NCRBUTTONUP, drag.wparam)
                    };
                    unsafe {
                        DefSubclassProc(hwnd, drag.down, drag.wparam, drag.lparam);
                        return DefSubclassProc(hwnd, up, flags, drag.lparam);
                    }
                }
                return LRESULT(0);
            }
        }
        WM_CAPTURECHANGED => {
            take_right_drag(hwnd);
        }
        WM_CANCELMODE | WM_LBUTTONDOWN | WM_NCLBUTTONDOWN => {
            if take_right_drag(hwnd).is_some() {
                release_capture(hwnd);
            }
        }
        WM_NCDESTROY => {
            WINDOWS.with_borrow_mut(|windows| windows.remove(&(hwnd.0 as isize)));
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID) };
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn titlebar_hit(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    let mut position = message_point(lparam);
    if !unsafe { ScreenToClient(hwnd, &mut position) }.as_bool() {
        return None;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(1);
    let scale = 96. / dpi as f32;
    let pointer = point(px(position.x as f32 * scale), px(position.y as f32 * scale));
    let hit = with_chrome(hwnd, |chrome| {
        let buttons = chrome.caption_buttons?;
        if pointer.x < px(0.)
            || pointer.x >= buttons.right()
            || pointer.y < px(0.)
            || pointer.y >= TAB_ROW_HEIGHT
        {
            return None;
        }
        Some(if buttons.contains(&pointer) {
            let left = pointer.x - buttons.left();
            let third = buttons.size.width / 3.;
            if left < third {
                HTMINBUTTON
            } else if left < third * 2. {
                HTMAXBUTTON
            } else {
                HTCLOSE
            }
        } else if chrome
            .tab_buttons
            .iter()
            .any(|button| button.contains(&pointer))
            || (chrome.tab_strip.contains(&pointer)
                && chrome.tabs.iter().any(|tab| tab.contains(&pointer)))
        {
            HTCLIENT
        } else {
            HTCAPTION
        })
    })??;

    let frame_hit = unsafe { DefWindowProcW(hwnd, WM_NCHITTEST, wparam, lparam) };
    if matches!(
        frame_hit.0 as u32,
        HTLEFT | HTRIGHT | HTTOP | HTTOPLEFT | HTTOPRIGHT | HTBOTTOM | HTBOTTOMLEFT | HTBOTTOMRIGHT
    ) {
        return Some(frame_hit);
    }
    if !unsafe { IsZoomed(hwnd) }.as_bool()
        && position.y <= unsafe { GetSystemMetricsForDpi(SM_CYFRAME, dpi) }
    {
        return Some(LRESULT(HTTOP as isize));
    }
    Some(LRESULT(hit as isize))
}

fn begin_right_drag(hwnd: HWND, down: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
    if (down == WM_RBUTTONDOWN && wparam.0 & MK_LBUTTON.0 as usize != 0)
        || !with_chrome(hwnd, |chrome| {
            chrome
                .settings
                .0
                .0
                .try_borrow()
                .is_ok_and(|prefs| prefs.right_drag_window)
        })
        .unwrap_or_default()
    {
        return false;
    }

    let mut start = message_point(lparam);
    let mut window = RECT::default();
    if (down == WM_RBUTTONDOWN && !unsafe { ClientToScreen(hwnd, &mut start) }.as_bool())
        || unsafe { GetWindowRect(hwnd, &mut window) }.is_err()
    {
        return false;
    }
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let threshold = POINT {
        x: unsafe { GetSystemMetricsForDpi(SM_CXDRAG, dpi) }.max(1),
        y: unsafe { GetSystemMetricsForDpi(SM_CYDRAG, dpi) }.max(1),
    };
    unsafe { SetCapture(hwnd) };
    if unsafe { GetCapture() } != hwnd {
        return false;
    }
    with_chrome(hwnd, |chrome| {
        chrome.right_drag = Some(RightDrag {
            down,
            wparam,
            lparam,
            start,
            window,
            threshold,
            moving: false,
        });
    })
    .is_some()
}

fn move_right_drag(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> bool {
    let Some(mut drag) = with_chrome(hwnd, |chrome| chrome.right_drag).flatten() else {
        return false;
    };
    if wparam.0 & MK_RBUTTON.0 as usize == 0 {
        take_right_drag(hwnd);
        release_capture(hwnd);
        return false;
    }

    let mut pointer = message_point(lparam);
    if !unsafe { ClientToScreen(hwnd, &mut pointer) }.as_bool() {
        return true;
    }
    if !drag.moving {
        if (pointer.x - drag.start.x).abs() < drag.threshold.x
            && (pointer.y - drag.start.y).abs() < drag.threshold.y
        {
            return true;
        }
        drag.moving = true;
        if unsafe { IsZoomed(hwnd) }.as_bool() {
            // Keep the same horizontal grab fraction when restoring a maximized window.
            let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
            let mut restored = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut restored) }.is_ok() {
                let width = (drag.window.right - drag.window.left).max(1);
                let x = (drag.start.x - drag.window.left).clamp(0, width);
                let restored_width = (restored.right - restored.left).max(1);
                let y = (drag.start.y - drag.window.top)
                    .clamp(0, (restored.bottom - restored.top).max(1));
                drag.start.x = restored.left + (x * restored_width / width);
                drag.start.y = restored.top + y;
                drag.window = restored;
            }
        }
        with_chrome(hwnd, |chrome| {
            if chrome.right_drag.is_some() {
                chrome.right_drag = Some(drag);
            }
        });
    }

    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            drag.window.left + pointer.x - drag.start.x,
            drag.window.top + pointer.y - drag.start.y,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
        )
    };
    true
}

fn take_right_drag(hwnd: HWND) -> Option<RightDrag> {
    with_chrome(hwnd, |chrome| chrome.right_drag.take()).flatten()
}

fn release_capture(hwnd: HWND) {
    if unsafe { GetCapture() } == hwnd {
        let _ = unsafe { ReleaseCapture() };
    }
}

fn message_point(lparam: LPARAM) -> POINT {
    POINT {
        x: lparam.0 as i16 as i32,
        y: (lparam.0 >> 16) as i16 as i32,
    }
}
