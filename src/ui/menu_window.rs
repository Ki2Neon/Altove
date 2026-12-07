use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, Context, Element, ElementId, FontWeight,
    GlobalElementId, HighlightStyle, InspectorElementId, LayoutId, ObjectFit, Pixels, Point,
    Position, Render, RenderImage, Rgba, SharedString, Size, Style, StyledText, UnderlineStyle,
    Window, WindowBounds, WindowKind, WindowOptions, canvas, div, fill, img, point, prelude::*, px,
    size,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GWLP_HWNDPARENT, GetWindowLongPtrW, HWND_TOP, MA_NOACTIVATE, PostMessageW,
            SW_HIDE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowLongPtrW,
            SetWindowPos, ShowWindow, WM_CLOSE, WM_MOUSEACTIVATE, WM_NCCALCSIZE, WM_NCDESTROY,
            WS_EX_NOACTIVATE,
        },
    },
};

use crate::theme::{self, Role, color};

use super::{Control, Explorer, icon, owner_hwnd, screen_position};
use crate::ui::{
    action_style,
    icons::{Icon, action_icon},
};

const COLUMN_WIDTH: f32 = 248.;
const PADDING: f32 = 4.;
const COLUMN_GAP: f32 = 4.;
const SEPARATOR_HEIGHT: f32 = 9.;

#[derive(Clone, Copy)]
pub(super) enum Anchor {
    Root(POINT),
    Dropdown(RECT),
    Cascade(RECT),
}

pub(super) struct ShowOptions {
    pub family: SharedString,
    pub font: f32,
    pub page: usize,
    pub focused: Option<usize>,
    pub timing: Option<(Instant, Option<WindowsPaint>)>,
}

#[derive(Clone, Copy)]
pub(super) enum WindowsPaint {
    Preview,
    Live,
}

#[derive(Default)]
struct Painted {
    first: Cell<bool>,
    preview: Cell<bool>,
    windows: Cell<bool>,
}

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
    pub mnemonic: Option<usize>,
    pub trailing: Option<Icon>,
    pub bold: bool,
    pub enabled: bool,
    pub focused: bool,
    pub red: bool,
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
    action_highlight: (Rgba, Rgba),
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
            action_highlight: theme::action_highlight(),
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
    timing: Option<(Instant, Option<WindowsPaint>, Rc<Painted>)>,
}

struct Geometry {
    fit: Fit,
    width: f32,
    row_height: f32,
    bounds: RECT,
    scale: f32,
}

impl Model {
    fn position(
        owner: &Window,
        anchor: Anchor,
        entries: &[Entry],
        font: f32,
        page: usize,
        focused: Option<usize>,
    ) -> Option<Geometry> {
        let at = match anchor {
            Anchor::Root(point) => point,
            Anchor::Dropdown(row) | Anchor::Cascade(row) => POINT {
                x: row.left + (row.right - row.left) / 2,
                y: row.top + (row.bottom - row.top) / 2,
            },
        };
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
        Some(Geometry {
            fit,
            width: column_width,
            row_height,
            bounds: popup_bounds(work, anchor, width, height, scale),
            scale,
        })
    }
}

fn popup_bounds(work: RECT, anchor: Anchor, width: i32, height: i32, scale: f32) -> RECT {
    let (x, y) = match anchor {
        Anchor::Root(at) => (
            if at.x + width <= work.right {
                at.x
            } else {
                at.x - width
            },
            if at.y + height <= work.bottom {
                at.y
            } else {
                at.y - height
            },
        ),
        Anchor::Dropdown(button) => {
            let origin = dropdown_origin(
                rect_bounds(work),
                rect_bounds(button),
                size(px(width as f32), px(height as f32)),
            );
            (f32::from(origin.x) as i32, f32::from(origin.y) as i32)
        }
        Anchor::Cascade(row) => {
            let right = work.right - row.right;
            let left = row.left - work.left;
            let overlap = (scale * 2.).round() as i32;
            let x = if right >= width || (left < width && right >= left) {
                row.right - overlap
            } else {
                row.left - width + overlap
            };
            (x, row.top - ((PADDING + 1.) * scale).round() as i32)
        }
    };
    let left = x.clamp(work.left, work.right - width);
    let top = y.clamp(work.top, work.bottom - height);
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn rect_bounds(rect: RECT) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(rect.left as f32), px(rect.top as f32)),
        size: size(
            px((rect.right - rect.left) as f32),
            px((rect.bottom - rect.top) as f32),
        ),
    }
}

fn dropdown_origin(
    work: Bounds<Pixels>,
    button: Bounds<Pixels>,
    menu: Size<Pixels>,
) -> Point<Pixels> {
    let below = work.bottom() - button.bottom();
    let above = button.top() - work.top();
    let top = if menu.height <= below || (menu.height > above && below >= above) {
        button.bottom()
    } else {
        button.top() - menu.height
    };
    point(
        button.left().clamp(
            work.left(),
            work.left() + (work.size.width - menu.width).max(px(0.)),
        ),
        top.clamp(
            work.top(),
            work.top() + (work.size.height - menu.height).max(px(0.)),
        ),
    )
}

/// In-window fallback laid out against the button after the menu has been measured.
pub(super) struct DropdownOverlay {
    pub button: Bounds<Pixels>,
    pub menu: AnyElement,
}

impl IntoElement for DropdownOverlay {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for DropdownOverlay {
    type RequestLayoutState = LayoutId;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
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
        cx: &mut App,
    ) -> (LayoutId, LayoutId) {
        let menu = self.menu.request_layout(window, cx);
        let style = Style {
            position: Position::Absolute,
            ..Style::default()
        };
        (window.request_layout(style, [menu], cx), menu)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        layout: &mut LayoutId,
        window: &mut Window,
        cx: &mut App,
    ) {
        let menu = window.layout_bounds(*layout);
        let viewport = Bounds {
            origin: Point::default(),
            size: window.viewport_size(),
        };
        let offset = dropdown_origin(viewport, self.button, menu.size) - menu.origin;
        window.with_element_offset(offset, |window| self.menu.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut LayoutId,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.menu.paint(window, cx);
    }
}

struct State {
    window: Cell<Option<gpui::WindowHandle<MenuWindow>>>,
    hwnd: Cell<isize>,
    unavailable: Cell<bool>,
    bounds: Cell<RECT>,
    rows: RefCell<Vec<(usize, RECT)>>,
    painted: Rc<Painted>,
}

impl Drop for State {
    fn drop(&mut self) {
        let hwnd = self.hwnd.get();
        if hwnd != 0 {
            let hwnd = HWND(hwnd as *mut _);
            // Shell dialogs can be shown as soon as the action is confirmed.
            let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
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
            bounds: Cell::new(RECT::default()),
            rows: RefCell::new(Vec::new()),
            painted: Rc::new(Painted::default()),
        }))
    }

    pub(super) fn row_bounds(&self, index: usize) -> Option<RECT> {
        self.0
            .rows
            .borrow()
            .iter()
            .find_map(|(row, bounds)| (*row == index).then_some(*bounds))
    }

    pub(super) fn row_on_page(&self, index: usize) -> bool {
        self.0.unavailable.get() || self.row_bounds(index).is_some()
    }

    pub(super) fn bounds(&self) -> RECT {
        self.0.bounds.get()
    }

    pub(super) fn show(
        &self,
        id: u64,
        owner: &Window,
        anchor: Anchor,
        entries: Vec<Entry>,
        options: ShowOptions,
        cx: &mut Context<Explorer>,
    ) -> bool {
        if self.0.unavailable.get() {
            return false;
        }
        let ShowOptions {
            family,
            font,
            page,
            focused,
            timing,
        } = options;
        let Some(Geometry {
            fit,
            width,
            row_height,
            bounds,
            scale,
        }) = Model::position(owner, anchor, &entries, font, page, focused)
        else {
            return false;
        };
        self.0.bounds.set(bounds);
        let mut rows = self.0.rows.borrow_mut();
        rows.clear();
        for (column, entries) in entries[fit.start..fit.end].chunks(fit.rows).enumerate() {
            let mut y = PADDING + 1.;
            let x = PADDING + 1. + (width + COLUMN_GAP) * column as f32;
            for (index, entry) in entries.iter().enumerate() {
                let bottom = y + entry.height(row_height);
                rows.push((
                    fit.start + column * fit.rows + index,
                    RECT {
                        left: bounds.left + (x * scale).round() as i32,
                        top: bounds.top + (y * scale).round() as i32,
                        right: bounds.left + ((x + width) * scale).round() as i32,
                        bottom: bounds.top + (bottom * scale).round() as i32,
                    },
                ));
                y = bottom;
            }
        }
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
            timing: timing.map(|(started, windows)| (started, windows, Rc::clone(&self.0.painted))),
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

fn owner_action(
    owner: AnyWindowHandle,
    id: u64,
    row: Option<usize>,
    control: Control,
    app: &mut App,
) {
    app.defer(move |app| {
        if let Some(owner) = owner.downcast::<Explorer>() {
            let _ = owner.update(app, |view, window, cx| {
                view.popup_window_action(id, row, control, window, cx)
            });
        }
    });
}

fn row(entry: &Entry, index: usize, m: &Model) -> AnyElement {
    let owner = m.owner;
    let id = m.id;
    let row = div()
        .id(("outside-menu-row", index))
        .h(px(entry.height(m.row_height)))
        .flex()
        .flex_shrink_0()
        .items_center()
        .px_2()
        .on_mouse_move(move |event, window, app| {
            if let Some(position) = screen_position(owner_hwnd(window), event.position, window) {
                app.defer(move |app| {
                    if let Some(owner) = owner.downcast::<Explorer>() {
                        let _ = owner.update(app, |view, window, cx| {
                            view.popup_window_hover(id, index, position, window, cx);
                        });
                    }
                });
            }
        });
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
    let (focused_bg, focused_fg) = if item.red {
        m.colors.action_highlight
    } else {
        (m.colors.selected, m.colors.selection_text)
    };
    let fg = if item.focused {
        focused_fg
    } else if item.enabled {
        m.colors.ink
    } else {
        m.colors.muted
    };
    let bg = m.colors.hover;
    let mut row = row
        .rounded_md()
        .gap_2()
        .text_color(fg)
        .when(item.focused, |row| row.bg(focused_bg));
    if item.enabled {
        let control = item.control.clone();
        row = row
            .cursor_pointer()
            .when(item.red, |row| {
                action_style::highlight_with(row, m.colors.action_highlight)
            })
            .when(!item.red && !item.focused, |row| {
                row.hover(move |row| row.bg(bg))
            })
            .on_click(move |_, _, app| owner_action(owner, id, Some(index), control.clone(), app));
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
                    if item.red {
                        slot.child(action_icon(glyph, px(16.)))
                    } else {
                        slot.child(icon(glyph, px(16.), fg))
                    }
                }),
        );
    }
    row.child(
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .when(item.bold, |label| label.font_weight(FontWeight::SEMIBOLD))
            .when(item.show_title, |label| {
                label.child(menu_caption(entry.title.clone(), item.mnemonic))
            }),
    )
    .when_some(item.shortcut.clone(), |row, shortcut| {
        row.child(
            div()
                .flex_shrink_0()
                .when(!item.red, |text| text.text_color(m.colors.muted))
                .child(shortcut),
        )
    })
    .when(item.check, |row| row.child(icon(Icon::Check, px(16.), fg)))
    .when_some(item.trailing, |row, glyph| {
        row.child(icon(glyph, px(16.), fg))
    })
    .into_any_element()
}

pub(super) fn menu_caption(title: SharedString, mnemonic: Option<usize>) -> StyledText {
    let highlight = mnemonic.and_then(|start| {
        let key = title.get(start..)?.chars().next()?;
        Some((
            start..start + key.len_utf8(),
            HighlightStyle {
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: None,
                    wavy: false,
                }),
                ..Default::default()
            },
        ))
    });
    StyledText::new(title).with_highlights(highlight)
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
        let border = m.colors.border;
        let surface = m.colors.surface;
        let width = (m.bounds.right - m.bounds.left) as f32;
        let height = (m.bounds.bottom - m.bounds.top) as f32;
        div()
            .when_some(m.timing.clone(), |menu, (started, windows, painted)| {
                let rows = m.entries.len();
                menu.on_children_prepainted(move |_, _, _| {
                    if !painted.first.replace(true) {
                        super::super::perf_sample("menu_popup_paint", started, rows);
                    }
                    match windows {
                        Some(WindowsPaint::Preview) if !painted.preview.replace(true) => {
                            super::super::perf_sample("menu_windows_preview_paint", started, rows);
                        }
                        Some(WindowsPaint::Live) if !painted.windows.replace(true) => {
                            super::super::perf_sample("menu_windows_paint", started, rows);
                        }
                        _ => {}
                    }
                })
            })
            .size_full()
            .relative()
            .p(px(PADDING + 1.))
            .font_family(m.family.clone())
            .text_size(px(m.font))
            .text_color(m.colors.ink)
            .flex()
            .flex_col()
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, (), window, _| {
                        let scale = window.scale_factor();
                        let rim = px(1. / scale);
                        // The first frame is drawn while the hidden HWND still has its
                        // creation size. Paint to the client size used by SetWindowPos.
                        let viewport = size(px(width / scale), px(height / scale));
                        let outer = Bounds::new(point(px(0.), px(0.)), viewport);
                        let radius = px(6.).min(viewport.width / 2.).min(viewport.height / 2.);
                        window.paint_quad(fill(outer, border).corner_radii(radius));
                        if viewport.width > rim * 2. && viewport.height > rim * 2. {
                            window.paint_quad(
                                fill(outer.inset(rim), surface)
                                    .corner_radii((radius - rim).max(px(0.))),
                            );
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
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
                                            None,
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
                                            None,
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
    use super::{Anchor, Fit, RECT, popup_bounds};

    #[test]
    fn dropdown_fits_below_at_exact_height_and_flips_after_one_pixel() {
        let work = RECT {
            left: -600,
            top: 20,
            right: 0,
            bottom: 500,
        };
        let button = Anchor::Dropdown(RECT {
            left: -450,
            right: -390,
            top: 270,
            bottom: 300,
        });
        let exact = popup_bounds(work, button, 240, 200, 1.25);
        assert_eq!((exact.left, exact.top, exact.bottom), (-450, 300, 500));
        let above = popup_bounds(work, button, 240, 201, 1.25);
        assert_eq!((above.left, above.top, above.bottom), (-450, 69, 270));
    }

    #[test]
    fn dropdown_clamps_horizontal_overflow_and_uses_the_larger_side() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 500,
            bottom: 300,
        };
        let button = Anchor::Dropdown(RECT {
            left: 300,
            right: 360,
            top: 130,
            bottom: 160,
        });
        let exact = popup_bounds(work, button, 200, 140, 1.);
        assert_eq!((exact.left, exact.right, exact.top), (300, 500, 160));
        let clamped = popup_bounds(work, button, 201, 160, 1.);
        assert_eq!((clamped.left, clamped.right, clamped.top), (299, 500, 140));
    }

    #[test]
    fn cascade_flips_at_the_work_area_edge_and_clamps_vertically() {
        let work = RECT {
            left: -960,
            top: 20,
            right: 0,
            bottom: 520,
        };
        let row = RECT {
            left: -215,
            top: 480,
            right: -3,
            bottom: 506,
        };
        let left = popup_bounds(work, Anchor::Cascade(row), 250, 200, 1.25);
        assert_eq!(left.right, -212);
        assert_eq!(left.bottom, 520);
        let row = RECT {
            left: -955,
            top: 21,
            right: -705,
            bottom: 44,
        };
        let right = popup_bounds(work, Anchor::Cascade(row), 250, 200, 1.25);
        assert_eq!(right.left, -708);
        assert_eq!(right.top, 20);
    }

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
