use std::{cell::Cell, rc::Rc, sync::Arc};

use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, Context, FontWeight, ObjectFit, Render, RenderImage,
    Rgba, SharedString, Window, WindowBounds, WindowKind, WindowOptions, div, img, point,
    prelude::*, px, size,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GWLP_HWNDPARENT, GetWindowLongPtrW, HWND_TOP, MA_NOACTIVATE, PostMessageW,
            SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowLongPtrW, SetWindowPos,
            WM_CLOSE, WM_MOUSEACTIVATE, WM_NCCALCSIZE, WM_NCDESTROY, WS_EX_NOACTIVATE,
        },
    },
};

use crate::theme::{Role, color};

use super::{Control, Explorer, icon, owner_hwnd};
use crate::ui::icons::Icon;

const COLUMN_WIDTH: f32 = 248.;
const PADDING: f32 = 4.;
const COLUMN_GAP: f32 = 4.;
const SEPARATOR_HEIGHT: f32 = 9.;

pub(super) enum EntryKind {
    Separator,
    Label,
    Action(Box<ActionItem>),
}

pub(super) struct ActionItem {
    pub control: Control,
    pub icon: Option<Icon>,
    pub bitmap: Option<Arc<RenderImage>>,
    pub reserve_icon: bool,
    pub show_title: bool,
    pub check: bool,
    pub shortcut: Option<SharedString>,
    pub trailing: Option<Icon>,
    pub bold: bool,
    pub enabled: bool,
    pub focused: bool,
}

pub(super) struct Entry {
    pub title: SharedString,
    pub kind: EntryKind,
}

impl Entry {
    fn height(&self, row_height: f32) -> f32 {
        if matches!(self.kind, EntryKind::Separator) {
            SEPARATOR_HEIGHT
        } else {
            row_height
        }
    }
}

struct Palette {
    surface: Rgba,
    border: Rgba,
    ink: Rgba,
    muted: Rgba,
    hover: Rgba,
    selected: Rgba,
    selection_text: Rgba,
}

impl Palette {
    fn current() -> Self {
        Self {
            surface: color(Role::Surface),
            border: color(Role::Border),
            ink: color(Role::Ink),
            muted: color(Role::Muted),
            hover: color(Role::Hover),
            selected: color(Role::Selected),
            selection_text: color(Role::SelectionText),
        }
    }
}

#[derive(Clone, Copy)]
struct Fit {
    page: usize,
    pages: usize,
    rows: usize,
    start: usize,
    end: usize,
    columns: usize,
}

impl Fit {
    fn new(count: usize, rows: usize, columns: usize, page: usize, focused: Option<usize>) -> Self {
        let mut rows = rows.max(1);
        let columns = columns.max(1);
        if count > rows * columns {
            rows = rows.saturating_sub(1).max(1);
        }
        let capacity = rows * columns;
        let pages = count.div_ceil(capacity).max(1);
        let page = focused
            .map_or(page, |index| index / capacity)
            .min(pages - 1);
        let start = page * capacity;
        let end = (start + capacity).min(count);
        let columns = (end - start).div_ceil(rows).max(1);
        Self {
            page,
            pages,
            rows,
            start,
            end,
            columns,
        }
    }
}

struct Model {
    owner: AnyWindowHandle,
    owner_hwnd: isize,
    id: u64,
    entries: Vec<Entry>,
    fit: Fit,
    family: SharedString,
    font: f32,
    row_height: f32,
    width: f32,
    bounds: RECT,
    colors: Palette,
}

impl Model {
    fn position(
        owner: &Window,
        at: POINT,
        entries: &[Entry],
        font: f32,
        page: usize,
        focused: Option<usize>,
    ) -> Option<(Fit, f32, f32, RECT)> {
        // SAFETY: POINT is a physical screen coordinate and info lives for the call.
        let monitor = unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            return None;
        }
        let work = info.rcWork;
        let mut dpi_x = 0;
        let mut dpi_y = 0;
        let scale =
            if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
                .is_ok()
                && dpi_x > 0
            {
                dpi_x as f32 / 96.
            } else {
                owner.scale_factor()
            };
        let work_width = (work.right - work.left) as f32 / scale;
        let work_height = (work.bottom - work.top) as f32 / scale;
        let column_width = COLUMN_WIDTH.min((work_width - 2. * PADDING - 2.).max(1.));
        let row_height = (font * 1.55).ceil().max(26.);
        let max_rows = ((work_height - 2. * PADDING - 2.) / row_height).floor() as usize;
        let max_columns = ((work_width - 2. * PADDING - 2. + COLUMN_GAP)
            / (column_width + COLUMN_GAP))
            .floor() as usize;
        let fit = Fit::new(entries.len(), max_rows, max_columns, page, focused);
        let width = (fit.columns as f32 * column_width
            + fit.columns.saturating_sub(1) as f32 * COLUMN_GAP
            + 2. * PADDING
            + 2.)
            * scale;
        let items_height = entries[fit.start..fit.end]
            .chunks(fit.rows)
            .map(|column| {
                column
                    .iter()
                    .map(|entry| entry.height(row_height))
                    .sum::<f32>()
            })
            .fold(0., f32::max);
        let page_height = if fit.pages > 1 { row_height } else { 0. };
        let height = (items_height + page_height + 2. * PADDING + 2.) * scale;
        let width = (width.ceil() as i32).min(work.right - work.left);
        let height = (height.ceil() as i32).min(work.bottom - work.top);
        let x = if at.x + width <= work.right {
            at.x
        } else {
            at.x - width
        }
        .clamp(work.left, work.right - width);
        let y = if at.y + height <= work.bottom {
            at.y
        } else {
            at.y - height
        }
        .clamp(work.top, work.bottom - height);
        Some((
            fit,
            column_width,
            row_height,
            RECT {
                left: x,
                top: y,
                right: x + width,
                bottom: y + height,
            },
        ))
    }
}

struct State {
    window: Cell<Option<gpui::WindowHandle<MenuWindow>>>,
    hwnd: Cell<isize>,
    unavailable: Cell<bool>,
}

impl Drop for State {
    fn drop(&mut self) {
        let hwnd = self.hwnd.get();
        if hwnd != 0 {
            let _ =
                unsafe { PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
    }
}

pub(super) struct Host(Rc<State>);

impl Host {
    pub(super) fn new() -> Self {
        Self(Rc::new(State {
            window: Cell::new(None),
            hwnd: Cell::new(0),
            unavailable: Cell::new(false),
        }))
    }

    pub(super) fn show(
        &self,
        id: u64,
        owner: &Window,
        position: POINT,
        entries: Vec<Entry>,
        options: (SharedString, f32, usize, Option<usize>),
        cx: &mut Context<Explorer>,
    ) -> bool {
        if self.0.unavailable.get() {
            return false;
        }
        let (family, font, page, focused) = options;
        let Some((fit, width, row_height, bounds)) =
            Model::position(owner, position, &entries, font, page, focused)
        else {
            return false;
        };
        let model = Model {
            owner: owner.window_handle(),
            owner_hwnd: owner_hwnd(owner),
            id,
            entries,
            family,
            font,
            fit,
            width,
            row_height,
            bounds,
            colors: Palette::current(),
        };
        let state = Rc::downgrade(&self.0);
        let owner_handle = model.owner;
        owner.defer(cx, move |_, app| {
            let Some(state) = state.upgrade() else { return };
            if let Some(popup) = state.window.get() {
                let _ = popup.update(app, |view, window, cx| {
                    let reposition = view.model.bounds != model.bounds;
                    view.model = model;
                    if reposition {
                        view.place(window, false);
                    }
                    cx.notify();
                });
                return;
            }
            // The currently owned window must still be valid. Its popup opens without activation,
            // so the Explorer's existing keyboard bindings continue to drive the menu.
            let Ok(popup) = app.open_window(
                WindowOptions {
                    kind: WindowKind::PopUp,
                    titlebar: None,
                    focus: false,
                    show: false,
                    is_movable: false,
                    is_resizable: false,
                    is_minimizable: false,
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: point(px(0.), px(0.)),
                        size: size(px(260.), px(60.)),
                    })),
                    ..WindowOptions::default()
                },
                |_, app| app.new(|_| MenuWindow { model }),
            ) else {
                state.unavailable.set(true);
                if let Some(owner) = owner_handle.downcast::<Explorer>() {
                    let _ = owner.update(app, |_, _, cx| cx.notify());
                }
                return;
            };
            state.window.set(Some(popup));
            let _ = popup.update(app, |view, window, _| {
                let hwnd = owner_hwnd(window);
                state.hwnd.set(hwnd);
                view.place(window, true);
            });
        });
        true
    }
}

struct MenuWindow {
    model: Model,
}

impl MenuWindow {
    fn place(&self, window: &Window, first_show: bool) {
        let hwnd = HWND(owner_hwnd(window) as *mut _);
        let m = &self.model;
        // SAFETY: both HWNDs are live top-level windows belonging to this UI thread.
        // GPUI creates PopUp as WS_EX_TOOLWINDOW, but does not assign a Win32 owner.
        unsafe {
            let mut flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
            if first_show {
                SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, m.owner_hwnd);
                let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_NOACTIVATE.0 as isize);
                if SetWindowSubclass(hwnd, Some(popup_frame), 1, 0).as_bool() {
                    flags |= SWP_FRAMECHANGED;
                }
            }
            let b = m.bounds;
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                b.left,
                b.top,
                b.right - b.left,
                b.bottom - b.top,
                flags,
            );
        }
    }
}

unsafe extern "system" fn popup_frame(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    match message {
        // The styleless popup uses its entire HWND for GPUI content. Preserve the
        // rect supplied by Windows in both forms of WM_NCCALCSIZE.
        WM_NCCALCSIZE => return LRESULT(0),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCDESTROY => {
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(popup_frame), id) };
        }
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn owner_action(owner: AnyWindowHandle, id: u64, control: Control, app: &mut App) {
    app.defer(move |app| {
        if let Some(owner) = owner.downcast::<Explorer>() {
            let _ = owner.update(app, |view, window, cx| {
                view.popup_window_action(id, control, window, cx)
            });
        }
    });
}

fn row(entry: &Entry, index: usize, m: &Model) -> AnyElement {
    let row = div()
        .h(px(entry.height(m.row_height)))
        .flex()
        .flex_shrink_0()
        .items_center()
        .px_2();
    let item = match &entry.kind {
        EntryKind::Separator => {
            return row
                .child(div().w_full().h(px(1.)).bg(m.colors.border))
                .into_any_element();
        }
        EntryKind::Label => {
            return row
                .text_color(m.colors.muted)
                .child(div().min_w_0().truncate().child(entry.title.clone()))
                .into_any_element();
        }
        EntryKind::Action(item) => item,
    };
    let fg = if item.focused {
        m.colors.selection_text
    } else if item.enabled {
        m.colors.ink
    } else {
        m.colors.muted
    };
    let bg = m.colors.hover;
    let mut row = row
        .id(("outside-menu-row", index))
        .rounded_md()
        .gap_2()
        .text_color(fg)
        .when(item.focused, |row| row.bg(m.colors.selected));
    if item.enabled {
        let owner = m.owner;
        let id = m.id;
        let control = item.control.clone();
        row = row
            .cursor_pointer()
            .when(!item.focused, |row| row.hover(move |row| row.bg(bg)))
            .on_click(move |_, _, app| owner_action(owner, id, control.clone(), app));
    }
    if item.reserve_icon || item.bitmap.is_some() || item.icon.is_some() {
        row = row.child(
            div()
                .flex_shrink_0()
                .size(px(16.))
                .when_some(item.bitmap.clone(), |slot, image| {
                    slot.child(img(image).size(px(16.)).object_fit(ObjectFit::Contain))
                })
                .when_some(item.icon, |slot, glyph| {
                    slot.child(icon(glyph, px(16.), fg))
                }),
        );
    }
    row.child(
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .when(item.bold, |label| label.font_weight(FontWeight::SEMIBOLD))
            .when(item.show_title, |label| label.child(entry.title.clone())),
    )
    .when_some(item.shortcut.clone(), |row, shortcut| {
        row.child(
            div()
                .flex_shrink_0()
                .text_color(m.colors.muted)
                .child(shortcut),
        )
    })
    .when(item.check, |row| row.child(icon(Icon::Check, px(16.), fg)))
    .when_some(item.trailing, |row, glyph| {
        row.child(icon(glyph, px(16.), fg))
    })
    .into_any_element()
}

impl Render for MenuWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let m = &self.model;
        let fit = m.fit;
        let columns = m.entries[fit.start..fit.end]
            .chunks(fit.rows)
            .enumerate()
            .map(|(column, chunk)| {
                div()
                    .flex()
                    .flex_col()
                    .w(px(m.width))
                    .children(chunk.iter().enumerate().map(move |(index, entry)| {
                        row(entry, fit.start + column * fit.rows + index, m)
                    }))
            });
        div()
            .size_full()
            .border_1()
            .border_color(m.colors.border)
            .rounded_lg()
            .bg(m.colors.surface)
            .p(px(PADDING))
            .font_family(m.family.clone())
            .text_size(px(m.font))
            .text_color(m.colors.ink)
            .flex()
            .flex_col()
            .child(div().flex().gap(px(COLUMN_GAP)).children(columns))
            .when(fit.pages > 1, |menu| {
                let owner = m.owner;
                let id = m.id;
                let hover = m.colors.hover;
                menu.child(
                    div()
                        .h(px(m.row_height))
                        .flex()
                        .items_center()
                        .gap_3()
                        .when(fit.page > 0, |footer| {
                            footer.child(
                                div()
                                    .id("menu-prev-page")
                                    .px_2()
                                    .cursor_pointer()
                                    .hover(move |row| row.bg(hover))
                                    .child("前へ")
                                    .on_click(move |_, _, app| {
                                        owner_action(
                                            owner,
                                            id,
                                            Control::MenuPage(fit.page - 1),
                                            app,
                                        )
                                    }),
                            )
                        })
                        .when(fit.page + 1 < fit.pages, |footer| {
                            footer.child(
                                div()
                                    .id("menu-next-page")
                                    .px_2()
                                    .cursor_pointer()
                                    .hover(move |row| row.bg(hover))
                                    .child("続き")
                                    .on_click(move |_, _, app| {
                                        owner_action(
                                            owner,
                                            id,
                                            Control::MenuPage(fit.page + 1),
                                            app,
                                        )
                                    }),
                            )
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::Fit;

    #[test]
    fn long_menus_use_columns_then_pages_without_losing_entries() {
        let fits = (0..3)
            .map(|page| Fit::new(19, 5, 2, page, None))
            .collect::<Vec<_>>();
        assert_eq!(fits[0].pages, 3);
        assert_eq!((fits[0].start, fits[0].end, fits[0].columns), (0, 8, 2));
        assert_eq!((fits[1].start, fits[1].end), (8, 16));
        assert_eq!((fits[2].start, fits[2].end, fits[2].columns), (16, 19, 1));
        assert_eq!(Fit::new(19, 5, 2, 0, Some(17)).page, 2);
        assert_eq!(Fit::new(10, 5, 2, 0, None).pages, 1);
    }
}
