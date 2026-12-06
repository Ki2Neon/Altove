use std::{cell::RefCell, collections::HashMap};

use flume::Sender;
use gpui::{EntityId, Pixels, Point, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    UI::{
        Input::{
            Ime::{
                CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT, COMPOSITIONFORM, CPS_CANCEL,
                GCS_COMPSTR, GCS_CURSORPOS, GCS_RESULTSTR, HIMC, IACE_DEFAULT,
                IME_COMPOSITION_STRING, ISC_SHOWUICOMPOSITIONWINDOW, ImmAssociateContextEx,
                ImmGetCompositionStringW, ImmGetContext, ImmNotifyIME, ImmReleaseContext,
                ImmSetCandidateWindow, ImmSetCompositionWindow, NI_COMPOSITIONSTR,
            },
            KeyboardAndMouse::VK_PROCESSKEY,
        },
        Shell::DefSubclassProc,
        WindowsAndMessaging::{
            MSG, TranslateMessage, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_SETCONTEXT,
            WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KILLFOCUS, WM_NCDESTROY,
        },
    },
};

pub(super) enum Event {
    Start,
    Composition {
        result: Option<String>,
        text: Option<String>,
        cursor: Option<usize>,
    },
    Cancel,
}

pub(super) struct Update {
    pub session: u64,
    pub event: Event,
}

#[derive(Clone)]
struct Target {
    id: EntityId,
    session: u64,
    sender: Sender<Update>,
    caret: POINT,
    composing: bool,
}

#[derive(Default)]
struct Windows {
    session: u64,
    targets: HashMap<isize, Target>,
}

thread_local! {
    static WINDOWS: RefCell<Windows> = RefCell::default();
}

pub(super) fn hwnd(window: &Window) -> HWND {
    match HasWindowHandle::window_handle(window)
        .ok()
        .map(|handle| handle.as_raw())
    {
        Some(RawWindowHandle::Win32(handle)) => HWND(handle.hwnd.get() as *mut _),
        _ => HWND::default(),
    }
}

pub(super) fn focus(window: &Window, id: EntityId, sender: &Sender<Update>, caret: Point<Pixels>) {
    let hwnd = hwnd(window);
    if hwnd.0.is_null() {
        return;
    }
    let scale = window.scale_factor();
    let caret = POINT {
        x: (f32::from(caret.x) * scale).round() as i32,
        y: (f32::from(caret.y) * scale).round() as i32,
    };
    let old = WINDOWS.with_borrow(|windows| windows.targets.get(&(hwnd.0 as isize)).cloned());
    if let Some(old) = old.filter(|target| target.id != id && target.composing) {
        blur(hwnd, old.id);
    }
    let (changed, reposition) = WINDOWS.with_borrow_mut(|windows| {
        if let Some(target) = windows.targets.get_mut(&(hwnd.0 as isize))
            && target.id == id
        {
            let reposition = target.composing && target.caret != caret;
            target.caret = caret;
            return (false, reposition);
        }
        windows.session += 1;
        windows.targets.insert(
            hwnd.0 as isize,
            Target {
                id,
                session: windows.session,
                sender: sender.clone(),
                caret,
                composing: false,
            },
        );
        (true, false)
    });
    if changed && with_context(hwnd, |_| ()).is_none() {
        // Restore the thread's default input context without changing the selected IME or its mode.
        let _ = unsafe { ImmAssociateContextEx(hwnd, HIMC::default(), IACE_DEFAULT) };
    } else if reposition {
        position_candidate(hwnd, caret);
    }
}

pub(super) fn current(hwnd: HWND, id: EntityId, session: u64) -> bool {
    WINDOWS.with_borrow(|windows| {
        windows
            .targets
            .get(&(hwnd.0 as isize))
            .is_some_and(|target| target.id == id && target.session == session)
    })
}

pub(super) fn blur(hwnd: HWND, id: EntityId) {
    let key = hwnd.0 as isize;
    let composing = WINDOWS.with_borrow(|windows| {
        windows
            .targets
            .get(&key)
            .is_some_and(|target| target.id == id && target.composing)
    });
    if composing {
        with_context(hwnd, |context| unsafe {
            ImmNotifyIME(context, NI_COMPOSITIONSTR, CPS_CANCEL, 0)
        });
    }
    WINDOWS.with_borrow_mut(|windows| {
        if windows
            .targets
            .get(&key)
            .is_some_and(|target| target.id == id)
        {
            windows.targets.remove(&key);
        }
    });
}

pub(crate) fn message(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    if message == WM_NCDESTROY {
        WINDOWS.with_borrow_mut(|windows| windows.targets.remove(&(hwnd.0 as isize)));
        return None;
    }
    if !matches!(
        message,
        WM_IME_STARTCOMPOSITION
            | WM_IME_COMPOSITION
            | WM_IME_ENDCOMPOSITION
            | WM_KILLFOCUS
            | WM_IME_SETCONTEXT
            | WM_KEYDOWN
    ) {
        return None;
    }
    let target = WINDOWS.with_borrow(|windows| windows.targets.get(&(hwnd.0 as isize)).cloned())?;
    let emit = |event| {
        // Win32 can deliver IMM messages reentrantly. The GPUI entity is updated on its event loop.
        let _ = target.sender.send(Update {
            session: target.session,
            event,
        });
    };
    match message {
        WM_IME_STARTCOMPOSITION => {
            composing(hwnd, &target, true);
            emit(Event::Start);
            position_candidate(hwnd, target.caret);
        }
        WM_IME_COMPOSITION => {
            let flags = lparam.0 as u32;
            if flags == 0 {
                composing(hwnd, &target, false);
                emit(Event::Cancel);
            } else {
                let (result, text, cursor) = with_context(hwnd, |context| {
                    let text = |flag: IME_COMPOSITION_STRING| {
                        (flags & flag.0 != 0)
                            .then(|| composition_string(context, flag))
                            .flatten()
                    };
                    let cursor = (flags & GCS_CURSORPOS.0 != 0)
                        .then(|| unsafe {
                            ImmGetCompositionStringW(context, GCS_CURSORPOS, None, 0)
                        })
                        .and_then(|cursor| usize::try_from(cursor).ok());
                    (text(GCS_RESULTSTR), text(GCS_COMPSTR), cursor)
                })?;
                if result.is_none() && text.is_none() && cursor.is_none() {
                    return None;
                }
                if result.is_some() || text.is_some() {
                    composing(
                        hwnd,
                        &target,
                        text.as_ref().is_some_and(|text| !text.is_empty()),
                    );
                }
                emit(Event::Composition {
                    result,
                    text,
                    cursor,
                });
            }
        }
        WM_IME_ENDCOMPOSITION => {
            composing(hwnd, &target, false);
            emit(Event::Cancel);
        }
        WM_KILLFOCUS => {
            composing(hwnd, &target, false);
            emit(Event::Cancel);
            return None;
        }
        WM_IME_SETCONTEXT if wparam.0 != 0 => {
            let flags = LPARAM(lparam.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize));
            return Some(unsafe { DefSubclassProc(hwnd, message, wparam, flags) });
        }
        WM_KEYDOWN if wparam.0 == usize::from(VK_PROCESSKEY.0) || target.composing => {
            // GPUI's key parser can discard VK_PROCESSKEY before translating it for IMM.
            let _ = unsafe {
                TranslateMessage(&MSG {
                    hwnd,
                    message,
                    wParam: wparam,
                    lParam: lparam,
                    ..Default::default()
                })
            };
        }
        _ => return None,
    }
    Some(LRESULT(0))
}

fn composing(hwnd: HWND, target: &Target, active: bool) {
    WINDOWS.with_borrow_mut(|windows| {
        if let Some(current) = windows.targets.get_mut(&(hwnd.0 as isize))
            && current.session == target.session
        {
            current.composing = active;
        }
    });
}

fn with_context<T>(hwnd: HWND, read: impl FnOnce(HIMC) -> T) -> Option<T> {
    let context = unsafe { ImmGetContext(hwnd) };
    if context.0.is_null() {
        return None;
    }
    let result = read(context);
    let _ = unsafe { ImmReleaseContext(hwnd, context) };
    Some(result)
}

fn position_candidate(hwnd: HWND, caret: POINT) {
    with_context(hwnd, |context| unsafe {
        let _ = ImmSetCompositionWindow(
            context,
            &COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: caret,
                ..Default::default()
            },
        );
        let _ = ImmSetCandidateWindow(
            context,
            &CANDIDATEFORM {
                dwStyle: CFS_CANDIDATEPOS,
                ptCurrentPos: caret,
                ..Default::default()
            },
        );
    });
}

fn composition_string(context: HIMC, flag: IME_COMPOSITION_STRING) -> Option<String> {
    let bytes = unsafe { ImmGetCompositionStringW(context, flag, None, 0) };
    let bytes = u32::try_from(bytes).ok()?;
    if bytes == 0 {
        return Some(String::new());
    }
    let mut text = vec![0_u16; bytes.div_ceil(2) as usize];
    let written =
        unsafe { ImmGetCompositionStringW(context, flag, Some(text.as_mut_ptr().cast()), bytes) };
    let written = usize::try_from(written).ok()?;
    Some(String::from_utf16_lossy(text.get(..written / 2)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_composition_is_bound_to_the_current_focus_session() {
        let window = HWND(std::ptr::dangling_mut());
        let first = EntityId::from(1);
        let second = EntityId::from(2);
        let (sender, receiver) = flume::unbounded();
        let register = |id, session| {
            WINDOWS.with_borrow_mut(|windows| {
                windows.targets.insert(
                    window.0 as isize,
                    Target {
                        id,
                        session,
                        sender: sender.clone(),
                        caret: POINT::default(),
                        composing: false,
                    },
                );
            });
        };
        register(first, 1);
        assert!(message(window, WM_IME_COMPOSITION, WPARAM(0), LPARAM(0)).is_some());
        let update = receiver.try_recv().unwrap();
        assert!(matches!(update.event, Event::Cancel));
        assert!(current(window, first, update.session));
        register(second, 2);
        blur(window, first);
        assert!(!current(window, first, update.session));
        assert!(current(window, second, 2));
        register(first, 3);
        assert!(!current(window, first, update.session));
        assert!(current(window, first, 3));
        message(window, WM_NCDESTROY, WPARAM(0), LPARAM(0));
        assert!(!current(window, first, 3));
    }
}
