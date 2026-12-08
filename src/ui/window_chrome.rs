use std::{cell::RefCell, collections::HashMap, rc::Rc};

use gpui::{Bounds, Pixels, ScrollHandle, Window, point, px};
use windows::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        ClientToScreen, GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow, ScreenToClient,
    },
    System::SystemServices::{MK_LBUTTON, MK_RBUTTON, SS_BLACKRECT, SS_CENTER, SS_CENTERIMAGE},
    UI::{
        HiDpi::{GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI},
        Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture, VK_ESCAPE},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowPlacement, GetWindowRect,
            HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTCLOSE, HTLEFT,
            HTMAXBUTTON, HTMINBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsIconic, IsZoomed,
            LWA_ALPHA, SM_CXDRAG, SM_CYDRAG, SM_CYFRAME, SW_RESTORE, SW_SHOWNOACTIVATE,
            SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes,
            SetWindowPlacement, SetWindowPos, ShowWindow, WINDOW_STYLE, WINDOWPLACEMENT,
            WM_CANCELMODE, WM_CAPTURECHANGED, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN,
            WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN,
            WM_NCRBUTTONDOWN, WM_NCRBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP, WS_EX_LAYERED,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
};

use windows::core::{PCWSTR, w};

use super::{
    Explorer, Settings, navigation::QuickAccessGeometry, owner_hwnd,
    tab_drop::window_at_tab_release, views::TAB_ROW_HEIGHT,
};
use crate::{app_icon_art::Colors, app_icon_shell, prefs::ShortcutDrop};

#[path = "window_icon.rs"]
mod window_icon;
use window_icon::{IconKey, WindowIcons};

thread_local! {
    static WINDOWS: RefCell<HashMap<isize, Chrome>> = RefCell::new(HashMap::new());
}

const SUBCLASS_ID: usize = 1;

struct Chrome {
    settings: Settings,
    icon_key: Option<IconKey>,
    icons: Option<Rc<WindowIcons>>,
    taskbar_properties: bool,
    tabs: Vec<Bounds<Pixels>>,
    tab_strip: Bounds<Pixels>,
    tab_buttons: [Bounds<Pixels>; 2],
    caption_buttons: Option<Bounds<Pixels>>,
    sole_tab: Option<u64>,
    sole_tab_pinnable: bool,
    sole_tab_close: Bounds<Pixels>,
    quick_access: Option<QuickAccessGeometry>,
    tab_move: Option<TabMove>,
    tab_releases: flume::Sender<TabRelease>,
    pointer_capture: Option<PointerCapture>,
    capture_losses: flume::Sender<PointerCapture>,
    right_drag: Option<RightDrag>,
}

pub(super) enum PointerCapture {
    Marquee(u64),
    ColumnResize(u64),
}

pub(super) struct TabRelease {
    pub(super) tab: u64,
    pub(super) position: POINT,
    pub(super) target: isize,
    pub(super) original_drop: Option<ShortcutDrop>,
    pub(super) original: WINDOWPLACEMENT,
}

#[derive(Clone)]
struct TabMove {
    tab: u64,
    down_flags: WPARAM,
    down_position: LPARAM,
    start: POINT,
    bounds: RECT,
    original: WINDOWPLACEMENT,
    threshold: POINT,
    moving: bool,
    quick_access: Option<Rc<OriginalQuickAccess>>,
    guide: HWND,
    marker: HWND,
    marked_drop: Option<ShortcutDrop>,
}

#[derive(Clone)]
struct OriginalQuickAccess {
    geometry: QuickAccessGeometry,
    origin: POINT,
    scale: f32,
}

impl OriginalQuickAccess {
    fn point(&self, pointer: POINT) -> gpui::Point<Pixels> {
        point(
            px((pointer.x - self.origin.x) as f32 / self.scale),
            px((pointer.y - self.origin.y) as f32 / self.scale),
        )
    }

    fn target(&self, pointer: POINT) -> Option<ShortcutDrop> {
        self.geometry.target(self.point(pointer))
    }

    fn create_guide(&self) -> HWND {
        self.create_layer(
            self.geometry.bounds,
            w!("クイックアクセスに追加"),
            WINDOW_STYLE(SS_CENTER.0 | SS_CENTERIMAGE.0),
            192,
        )
    }

    fn create_marker(&self, drop: ShortcutDrop) -> HWND {
        self.geometry
            .marker(drop)
            .map_or(HWND::default(), |bounds| {
                self.create_layer(bounds, w!(""), WINDOW_STYLE(SS_BLACKRECT.0), 135)
            })
    }

    fn create_layer(
        &self,
        bounds: Bounds<Pixels>,
        label: PCWSTR,
        style: WINDOW_STYLE,
        opacity: u8,
    ) -> HWND {
        let physical = |value: Pixels| (f32::from(value) * self.scale).round() as i32;
        let window = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                w!("STATIC"),
                label,
                WS_POPUP | style,
                self.origin.x + physical(bounds.left()),
                self.origin.y + physical(bounds.top()),
                physical(bounds.size.width),
                physical(bounds.size.height),
                None,
                None,
                None,
                None,
            )
        };
        let Ok(window) = window else {
            return HWND::default();
        };
        if unsafe { SetLayeredWindowAttributes(window, COLORREF(0), opacity, LWA_ALPHA) }.is_ok() {
            let _ = unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
            window
        } else {
            let _ = unsafe { DestroyWindow(window) };
            HWND::default()
        }
    }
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

pub(super) fn install(
    window: &Window,
    settings: Settings,
) -> (flume::Receiver<TabRelease>, flume::Receiver<PointerCapture>) {
    let (tab_releases, releases) = flume::bounded(1);
    let (capture_losses, losses) = flume::unbounded();
    let id = owner_hwnd(window);
    let hwnd = HWND(id as *mut _);
    if id != 0 && unsafe { SetWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID, 0) }.as_bool() {
        WINDOWS.with_borrow_mut(|windows| {
            windows.insert(
                id,
                Chrome {
                    settings,
                    icon_key: None,
                    icons: None,
                    taskbar_properties: false,
                    tabs: Vec::new(),
                    tab_strip: Bounds::default(),
                    tab_buttons: [Bounds::default(); 2],
                    caption_buttons: None,
                    sole_tab: None,
                    sole_tab_pinnable: false,
                    sole_tab_close: Bounds::default(),
                    quick_access: None,
                    tab_move: None,
                    tab_releases,
                    pointer_capture: None,
                    capture_losses,
                    right_drag: None,
                },
            );
        });
    }
    (releases, losses)
}

pub(super) fn set_marquee_capture(window: &Window, gesture: Option<u64>) {
    with_chrome(HWND(owner_hwnd(window) as *mut _), |chrome| {
        chrome.pointer_capture = gesture.map(PointerCapture::Marquee);
    });
}

pub(super) fn set_column_resize_capture(window: &Window, gesture: Option<u64>) {
    with_chrome(HWND(owner_hwnd(window) as *mut _), |chrome| {
        chrome.pointer_capture = gesture.map(PointerCapture::ColumnResize);
    });
}

pub(super) fn marquee_threshold(window: &Window) -> gpui::Point<Pixels> {
    let hwnd = HWND(owner_hwnd(window) as *mut _);
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let dpi = if dpi == 0 { 96 } else { dpi };
    let threshold = drag_threshold(dpi);
    let scale = window.scale_factor();
    point(
        px(threshold.x as f32 / scale),
        px(threshold.y as f32 / scale),
    )
}

pub(super) fn is_installed(window: &Window) -> bool {
    WINDOWS.with_borrow(|windows| windows.contains_key(&owner_hwnd(window)))
}

pub(super) fn refresh_app_icon(window: &Window, colors: Colors, cx: &gpui::Context<Explorer>) {
    let hwnd = HWND(owner_hwnd(window) as *mut _);
    // SAFETY: The Window supplies its live HWND on the UI thread.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let key = IconKey {
        colors,
        dpi: if dpi == 0 { 96 } else { dpi },
    };
    let Some(previous_key) = with_chrome(hwnd, |chrome| chrome.icon_key.replace(key)) else {
        return;
    };
    if previous_key == Some(key) {
        return;
    }
    if previous_key.map(|key| key.colors) != Some(colors) {
        let ready = app_icon_shell::sync(colors);
        cx.spawn_in(window, async move |view, cx| {
            let Ok(icon) = ready.recv_async().await else {
                return;
            };
            let _ = view.update_in(cx, |_, window, _| {
                let hwnd = HWND(owner_hwnd(window) as *mut _);
                let current = with_chrome(hwnd, |chrome| chrome.icon_key.map(|key| key.colors));
                if current.flatten() != Some(colors) {
                    return;
                }
                let result = app_icon_shell::set_window_properties(hwnd, &icon);
                with_chrome(hwnd, |chrome| chrome.taskbar_properties = result.is_ok());
                if let Err(error) = result {
                    eprintln!("Altove のタスクバーアイコンを設定できません: {error}");
                }
            });
        })
        .detach();
    }
    let icons = match WindowIcons::new(key) {
        Ok(icons) => Rc::new(icons),
        Err(error) => {
            eprintln!("Altove のウィンドウアイコンを作成できません: {error}");
            return;
        }
    };
    let Some(previous) = with_chrome(hwnd, |chrome| chrome.icons.replace(icons.clone())) else {
        return;
    };
    icons.publish(hwnd);
    drop(previous);
}

pub(super) fn tab_controls(
    bounds: &[Bounds<Pixels>],
    scroll: &ScrollHandle,
    tab_count: usize,
    sole_tab: Option<u64>,
    sole_tab_pinnable: bool,
    window: &Window,
) {
    if let [strip, new_tab, merge, ..] = bounds {
        with_chrome(HWND(owner_hwnd(window) as *mut _), |chrome| {
            chrome.tab_strip = *strip;
            chrome.tab_buttons = [*new_tab, *merge];
            chrome.sole_tab = sole_tab;
            chrome.sole_tab_pinnable = sole_tab_pinnable;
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

pub(super) fn set_quick_access_geometry(window: &Window, geometry: Option<QuickAccessGeometry>) {
    with_chrome(HWND(owner_hwnd(window) as *mut _), |chrome| {
        chrome.quick_access = geometry.filter(|bounds| {
            bounds.bounds.size.width > px(0.) && bounds.bounds.size.height > px(0.)
        });
    });
}

pub(super) fn quick_access_target(window: &Window, mut screen: POINT) -> Option<ShortcutDrop> {
    let hwnd = HWND(owner_hwnd(window) as *mut _);
    if !unsafe { ScreenToClient(hwnd, &mut screen) }.as_bool() {
        return None;
    }
    let scale = window.scale_factor();
    let pointer = point(px(screen.x as f32 / scale), px(screen.y as f32 / scale));
    with_chrome(hwnd, |chrome| {
        chrome
            .quick_access
            .as_ref()
            .and_then(|bounds| bounds.target(pointer))
    })
    .flatten()
}

pub(super) fn restore_tab_origin(window: &Window, placement: &WINDOWPLACEMENT) {
    let hwnd = HWND(owner_hwnd(window) as *mut _);
    let _ = unsafe { SetWindowPlacement(hwnd, placement) };
}

pub(super) fn sole_tab_control(
    bounds: Vec<Bounds<Pixels>>,
    window: &mut Window,
    _: &mut gpui::App,
) {
    if let Some(close) = bounds.get(1) {
        with_chrome(HWND(owner_hwnd(window) as *mut _), |chrome| {
            chrome.sole_tab_close = *close;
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
    if let Some(result) = crate::input::ime::message(hwnd, message, wparam, lparam) {
        return result;
    }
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
            if move_sole_tab(hwnd, wparam, lparam) || move_right_drag(hwnd, wparam, lparam) {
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
            take_tab_move(hwnd);
            lose_pointer_capture(hwnd);
        }
        WM_CANCELMODE => {
            lose_pointer_capture(hwnd);
            cancel_tab_move(hwnd);
            if take_right_drag(hwnd).is_some() {
                release_capture(hwnd);
            }
        }
        WM_KILLFOCUS => {
            lose_pointer_capture(hwnd);
            cancel_tab_move(hwnd);
        }
        WM_KEYDOWN if wparam.0 == VK_ESCAPE.0 as usize && cancel_tab_move(hwnd) => {
            return LRESULT(0);
        }
        WM_LBUTTONDOWN | WM_NCLBUTTONDOWN => {
            if take_right_drag(hwnd).is_some() {
                release_capture(hwnd);
            }
            if message == WM_LBUTTONDOWN && begin_sole_tab(hwnd, wparam, lparam) {
                return LRESULT(0);
            }
        }
        WM_LBUTTONUP => {
            // GPUI releases its Win32 capture before dispatching this mouse-up.
            with_chrome(hwnd, |chrome| chrome.pointer_capture = None);
            if let Some(drag) = take_tab_move(hwnd) {
                release_capture(hwnd);
                let mut position = message_point(lparam);
                if drag.moving {
                    if unsafe { ClientToScreen(hwnd, &mut position) }.as_bool() {
                        let original_drop = drag
                            .quick_access
                            .as_ref()
                            .and_then(|region| region.target(position));
                        let target = window_at_tab_release(position, hwnd);
                        if target != 0 || original_drop.is_some() {
                            with_chrome(hwnd, |chrome| {
                                let _ = chrome.tab_releases.try_send(TabRelease {
                                    tab: drag.tab,
                                    position,
                                    target,
                                    original_drop,
                                    original: drag.original,
                                });
                            });
                        }
                    }
                    return LRESULT(0);
                }
                // Preserve the original GPUI click, including focus, for a stationary press.
                unsafe {
                    DefSubclassProc(hwnd, WM_LBUTTONDOWN, drag.down_flags, drag.down_position)
                };
            }
        }
        WM_NCDESTROY => {
            take_tab_move(hwnd);
            let chrome = WINDOWS.with_borrow_mut(|windows| windows.remove(&(hwnd.0 as isize)));
            if chrome
                .as_ref()
                .is_some_and(|chrome| chrome.taskbar_properties)
            {
                app_icon_shell::clear_window_properties(hwnd);
            }
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID) };
            let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
            drop(chrome);
            return result;
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn lose_pointer_capture(hwnd: HWND) {
    with_chrome(hwnd, |chrome| {
        if let Some(gesture) = chrome.pointer_capture.take() {
            let _ = chrome.capture_losses.send(gesture);
        }
    });
}

fn begin_sole_tab(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> bool {
    if wparam.0 & MK_RBUTTON.0 as usize != 0 {
        return false;
    }
    let mut start = message_point(lparam);
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(1);
    let scale = 96. / dpi as f32;
    let pointer = point(px(start.x as f32 * scale), px(start.y as f32 * scale));
    let Some(tab) = with_chrome(hwnd, |chrome| {
        chrome.sole_tab.filter(|_| {
            chrome.tab_strip.contains(&pointer)
                && chrome
                    .tabs
                    .first()
                    .is_some_and(|tab| tab.contains(&pointer))
                && !chrome.sole_tab_close.contains(&pointer)
        })
    })
    .flatten() else {
        return false;
    };
    let mut bounds = RECT::default();
    let mut original = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if !unsafe { ClientToScreen(hwnd, &mut start) }.as_bool()
        || unsafe { GetWindowRect(hwnd, &mut bounds) }.is_err()
        || unsafe { GetWindowPlacement(hwnd, &mut original) }.is_err()
    {
        return false;
    }
    unsafe { SetCapture(hwnd) };
    if unsafe { GetCapture() } != hwnd {
        return false;
    }
    let mut origin = POINT::default();
    let has_origin = unsafe { ClientToScreen(hwnd, &mut origin) }.as_bool();
    with_chrome(hwnd, |chrome| {
        let quick_access = (has_origin && chrome.sole_tab_pinnable)
            .then(|| chrome.quick_access.clone())
            .flatten()
            .map(|geometry| {
                Rc::new(OriginalQuickAccess {
                    geometry,
                    origin,
                    scale: 1. / scale,
                })
            });
        chrome.tab_move = Some(TabMove {
            tab,
            down_flags: wparam,
            down_position: lparam,
            start,
            bounds,
            original,
            threshold: drag_threshold(dpi),
            moving: false,
            quick_access,
            guide: HWND::default(),
            marker: HWND::default(),
            marked_drop: None,
        });
    })
    .is_some()
}

fn move_sole_tab(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> bool {
    let Some(mut drag) = with_chrome(hwnd, |chrome| chrome.tab_move.clone()).flatten() else {
        return false;
    };
    if wparam.0 & MK_LBUTTON.0 as usize == 0 {
        cancel_tab_move(hwnd);
        return false;
    }
    let mut pointer = message_point(lparam);
    if !unsafe { ClientToScreen(hwnd, &mut pointer) }.as_bool() {
        return true;
    }
    let started = !drag.moving;
    if started {
        if !crossed_threshold(drag.start, pointer, drag.threshold) {
            return true;
        }
        drag.moving = true;
        restore_drag_origin(hwnd, &mut drag.start, &mut drag.bounds);
        if let Some(region) = &drag.quick_access {
            drag.guide = region.create_guide();
        }
    }
    let target = drag
        .quick_access
        .as_ref()
        .and_then(|region| region.target(pointer));
    if started || drag.marked_drop != target {
        destroy_tab_guide(drag.marker);
        drag.marker = target
            .and_then(|drop| {
                drag.quick_access
                    .as_ref()
                    .map(|region| region.create_marker(drop))
            })
            .unwrap_or_default();
        drag.marked_drop = target;
        let active = with_chrome(hwnd, |chrome| {
            if chrome.tab_move.is_some() {
                chrome.tab_move = Some(drag.clone());
                true
            } else {
                false
            }
        });
        if active != Some(true) {
            destroy_tab_guide(drag.guide);
            destroy_tab_guide(drag.marker);
            return true;
        }
    }
    position_dragged_window(hwnd, drag.start, drag.bounds, pointer);
    true
}

fn take_tab_move(hwnd: HWND) -> Option<TabMove> {
    let drag = with_chrome(hwnd, |chrome| chrome.tab_move.take()).flatten()?;
    destroy_tab_guide(drag.marker);
    destroy_tab_guide(drag.guide);
    Some(drag)
}

fn destroy_tab_guide(guide: HWND) {
    if !guide.is_invalid() {
        let _ = unsafe { DestroyWindow(guide) };
    }
}

fn cancel_tab_move(hwnd: HWND) -> bool {
    let Some(drag) = take_tab_move(hwnd) else {
        return false;
    };
    release_capture(hwnd);
    if drag.moving {
        let _ = unsafe { SetWindowPlacement(hwnd, &drag.original) };
    }
    true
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
    let threshold = drag_threshold(dpi);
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
        if !crossed_threshold(drag.start, pointer, drag.threshold) {
            return true;
        }
        drag.moving = true;
        restore_drag_origin(hwnd, &mut drag.start, &mut drag.window);
        with_chrome(hwnd, |chrome| {
            if chrome.right_drag.is_some() {
                chrome.right_drag = Some(drag);
            }
        });
    }

    position_dragged_window(hwnd, drag.start, drag.window, pointer);
    true
}

fn drag_threshold(dpi: u32) -> POINT {
    POINT {
        x: unsafe { GetSystemMetricsForDpi(SM_CXDRAG, dpi) }.max(1),
        y: unsafe { GetSystemMetricsForDpi(SM_CYDRAG, dpi) }.max(1),
    }
}

fn crossed_threshold(start: POINT, pointer: POINT, threshold: POINT) -> bool {
    start.x.abs_diff(pointer.x) >= threshold.x as u32
        || start.y.abs_diff(pointer.y) >= threshold.y as u32
}

fn restore_drag_origin(hwnd: HWND, start: &mut POINT, bounds: &mut RECT) {
    if !unsafe { IsZoomed(hwnd) }.as_bool() {
        return;
    }
    // Keep the horizontal grab fraction when restoring a maximized window.
    let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
    let mut restored = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut restored) }.is_ok() {
        let width = (bounds.right - bounds.left).max(1);
        let x = (start.x - bounds.left).clamp(0, width);
        let restored_width = (restored.right - restored.left).max(1);
        let y = (start.y - bounds.top).clamp(0, (restored.bottom - restored.top).max(1));
        start.x = restored.left + (x * restored_width / width);
        start.y = restored.top + y;
        *bounds = restored;
    }
}

fn position_dragged_window(hwnd: HWND, start: POINT, bounds: RECT, pointer: POINT) {
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            bounds.left + pointer.x - start.x,
            bounds.top + pointer.y - start.y,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
        )
    };
}

pub(super) fn new_window_bounds(source: &Window, drop: Option<POINT>) -> Option<RECT> {
    let hwnd = HWND(owner_hwnd(source) as *mut _);
    let source_monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let monitor = drop.map_or(source_monitor, |point| unsafe {
        MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST)
    });
    let target = monitor_info(monitor)?;
    let target_dpi =
        monitor_dpi(monitor).unwrap_or_else(|| unsafe { GetDpiForWindow(hwnd) }.max(96));
    let (anchor, offset_dpi) = if let Some(position) = drop {
        (position, target_dpi)
    } else {
        let source = restored_rect(hwnd, monitor_info(source_monitor)?)?;
        (
            POINT {
                x: source.left,
                y: source.top,
            },
            unsafe { GetDpiForWindow(hwnd) }.max(96),
        )
    };
    Some(place_window(
        target.rcWork,
        anchor,
        target_dpi,
        offset_dpi,
        drop.is_some(),
    ))
}

pub(super) fn place_new_window(window: &Window, bounds: RECT) {
    let hwnd = HWND(owner_hwnd(window) as *mut _);
    let move_to_bounds = || unsafe {
        SetWindowPos(
            hwnd,
            None,
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
    };
    let previous_dpi = unsafe { GetDpiForWindow(hwnd) };
    if move_to_bounds().is_ok() && previous_dpi != unsafe { GetDpiForWindow(hwnd) } {
        // GPUI applies the suggested WM_DPICHANGED rectangle during the first move.
        let _ = move_to_bounds();
    }
}

fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info)
}

fn monitor_dpi(monitor: HMONITOR) -> Option<u32> {
    let (mut x, mut y) = (96, 96);
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) }.ok()?;
    Some(x.max(1))
}

fn restored_rect(hwnd: HWND, monitor: MONITORINFO) -> Option<RECT> {
    if !unsafe { IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() } {
        let mut current = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut current) }.ok()?;
        return Some(current);
    }
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(hwnd, &mut placement) }.ok()?;
    // A normal top-level window's WINDOWPLACEMENT coordinates are relative to the workspace.
    let mut rect = placement.rcNormalPosition;
    let x = monitor.rcWork.left - monitor.rcMonitor.left;
    let y = monitor.rcWork.top - monitor.rcMonitor.top;
    rect.left += x;
    rect.right += x;
    rect.top += y;
    rect.bottom += y;
    Some(rect)
}

fn place_window(
    work: RECT,
    anchor: POINT,
    target_dpi: u32,
    offset_dpi: u32,
    dropped: bool,
) -> RECT {
    let width = scaled(1160, target_dpi).min((work.right - work.left).max(1));
    let height = scaled(740, target_dpi).min((work.bottom - work.top).max(1));
    let max_left = (work.right - width).max(work.left);
    let max_top = (work.bottom - height).max(work.top);
    let (left, top) = if dropped {
        // The pointer stays in the new caption until a work-area edge requires clamping.
        (
            (anchor.x - scaled(24, offset_dpi)).clamp(work.left, max_left),
            (anchor.y - scaled(18, offset_dpi)).clamp(work.top, max_top),
        )
    } else {
        let offset = scaled(32, offset_dpi);
        let offset_axis = |position: i32, min, max| {
            let position = position.clamp(min, max);
            if position == max {
                (position - offset).max(min)
            } else {
                (position + offset).min(max)
            }
        };
        (
            offset_axis(anchor.x, work.left, max_left),
            offset_axis(anchor.y, work.top, max_top),
        )
    };
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn scaled(dip: u32, dpi: u32) -> i32 {
    ((dip * dpi + 48) / 96) as i32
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_move_starts_at_either_drag_threshold() {
        let start = POINT { x: -20, y: 40 };
        let threshold = POINT { x: 4, y: 6 };
        assert!(!crossed_threshold(
            start,
            POINT { x: -23, y: 45 },
            threshold
        ));
        assert!(crossed_threshold(start, POINT { x: -24, y: 45 }, threshold));
        assert!(crossed_threshold(start, POINT { x: -23, y: 46 }, threshold));
    }

    #[test]
    fn detached_window_uses_dpi_of_drop_monitor_and_clamps_to_its_work_area() {
        let work = RECT {
            left: -2560,
            top: 0,
            right: 0,
            bottom: 1360,
        };
        let drop = POINT { x: -2400, y: 70 };
        let at_drop = place_window(work, drop, 144, 144, true);
        assert_eq!(
            at_drop,
            RECT {
                left: -2436,
                top: 43,
                right: -696,
                bottom: 1153
            }
        );
        let at_edge = place_window(work, POINT { x: -10, y: 1350 }, 144, 144, true);
        assert_eq!(at_edge.right, work.right);
        assert_eq!(at_edge.bottom, work.bottom);
        let too_small = RECT {
            left: -900,
            top: 30,
            right: -10,
            bottom: 400,
        };
        assert_eq!(place_window(too_small, drop, 144, 144, true), too_small);
    }

    #[test]
    fn missing_drop_position_offsets_the_restored_source_origin() {
        let work = RECT {
            left: 0,
            top: 48,
            right: 1920,
            bottom: 1080,
        };
        let source = POINT { x: 120, y: 80 };
        let next = place_window(work, source, 96, 144, false);
        assert_eq!((next.left, next.top), (168, 128));
        assert_eq!(
            (next.right - next.left, next.bottom - next.top),
            (1160, 740)
        );
    }

    #[test]
    fn new_window_offsets_inward_at_the_display_edge() {
        let work = RECT {
            left: -2560,
            top: 40,
            right: 0,
            bottom: 1400,
        };
        let source = POINT { x: -1740, y: 290 };
        let next = place_window(work, source, 144, 144, false);
        assert_eq!((next.left, next.top), (source.x - 48, source.y - 48));

        let no_room = RECT {
            left: -900,
            top: 40,
            right: 0,
            bottom: 600,
        };
        assert_eq!(place_window(no_room, source, 96, 96, false), no_room);
    }
}
