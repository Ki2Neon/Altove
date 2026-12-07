use std::collections::BTreeSet;

use gpui::{
    Context, Div, MouseButton, Pixels, Point, Render, SharedString, Stateful, TextRun, Window, div,
    font, prelude::*, px,
};
use windows::Win32::{
    Foundation::LPARAM,
    Graphics::Gdi::{
        DEFAULT_CHARSET, EnumFontFamiliesExW, GetDC, LOGFONTW, ReleaseDC, TEXTMETRICW,
    },
};

use crate::{
    prefs::{Appearance, DisplayMode, NarrowMode, PaneWidths},
    theme::{Role, color},
};

use super::{Command, Explorer, icons::Icon};

const PANEL_FLOOR: f32 = 30.;
const LIST_FLOOR: f32 = 48.;
const DETAILS_FLOOR: f32 = 42.;
pub(super) const DIVIDER: f32 = 6.;

pub(super) const TOOLBAR_COMMANDS: &[(Command, &str, &str, Icon)] = &[
    (Command::Back, "back", "戻る", Icon::ArrowLeft),
    (Command::Forward, "forward", "進む", Icon::ArrowRight),
    (Command::Parent, "parent", "上へ", Icon::ArrowUp),
    (Command::Refresh, "refresh", "更新", Icon::Refresh),
    (
        Command::ChooseFolder,
        "choose-folder",
        "参照",
        Icon::FolderOpen,
    ),
    (Command::NewTab, "new-tab", "タブ", Icon::Add),
    (
        Command::MergeWindows,
        "merge-windows",
        "まとめる",
        Icon::TabMove,
    ),
    (
        Command::NewFolder,
        "new-folder",
        "新規フォルダー",
        Icon::FolderAdd,
    ),
    (Command::Cut, "cut", "切り取り", Icon::Cut),
    (Command::Copy, "copy", "コピー", Icon::Copy),
    (Command::Paste, "paste", "貼り付け", Icon::Paste),
    (Command::Rename, "rename", "名前変更", Icon::Edit),
    (Command::Delete, "delete", "削除", Icon::Delete),
    (Command::Restore, "restore", "復元", Icon::Restore),
    (
        Command::EmptyRecycleBin,
        "empty-bin",
        "ごみ箱を空にする",
        Icon::DeleteForever,
    ),
    (
        Command::MapNetworkDrive,
        "map-drive",
        "ドライブの割り当て",
        Icon::AddLink,
    ),
    (
        Command::DisconnectNetworkDrive,
        "unmap-drive",
        "割り当て解除",
        Icon::LinkOff,
    ),
    (
        Command::OpenParent,
        "open-parent",
        "ファイルの場所を開く",
        Icon::FolderOpen,
    ),
    (
        Command::ToggleDetailsPane,
        "details-pane",
        "詳細ペイン",
        Icon::ViewColumn,
    ),
    (
        Command::TogglePreviewPane,
        "preview-pane",
        "プレビューペイン",
        Icon::Preview,
    ),
    (Command::Settings, "settings", "設定", Icon::Settings),
];

pub(super) const NESTED_SEARCH: (&str, &str, Icon) =
    ("recursive-search", "ネスト検索", Icon::AccountTree);

pub(super) const TOOLBAR_EXTRA: &[(&str, &str, Icon)] = &[
    ("edit-address", "パス", Icon::Edit),
    NESTED_SEARCH,
    ("view", "表示", Icon::ViewList),
    ("sort", "並べ替え", Icon::Sort),
    ("group", "グループ", Icon::Workspaces),
];

pub(super) struct LabelTooltip(pub SharedString);

impl Render for LabelTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(color(Role::Panel))
            .border_1()
            .border_color(color(Role::Border))
            .text_color(color(Role::Ink))
            .child(self.0.clone())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Splitter {
    Sidebar,
    Info,
    Details,
}

#[derive(Clone, Copy)]
struct Drag {
    splitter: Splitter,
    before: PaneWidths,
    origin: f32,
    start: f32,
    minimum: f32,
    maximum: f32,
}

#[derive(Clone, Copy)]
pub(super) struct FittedText {
    pub size: f32,
    pub icons_only: bool,
}

impl FittedText {
    pub fn mode(self, preferred: DisplayMode) -> DisplayMode {
        if self.icons_only && preferred != DisplayMode::Hidden {
            DisplayMode::IconOnly
        } else {
            preferred
        }
    }
}

#[derive(Clone, Copy)]
struct TextFit {
    required: f32,
    fixed: f32,
    size: f32,
    minimum: f32,
    narrow: NarrowMode,
}

impl TextFit {
    fn measure(window: &Window, label: &str, fixed: f32, appearance: &Appearance) -> Self {
        let label: SharedString = label.to_owned().into();
        let size = f32::from(appearance.text_size);
        let required = window
            .text_system()
            .shape_line(
                label.clone(),
                px(size),
                &[TextRun {
                    len: label.len(),
                    font: font(font_family(appearance).to_owned()),
                    color: color(Role::Ink).into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                None,
            )
            .width;
        Self {
            required: f32::from(required),
            fixed,
            size,
            minimum: f32::from(appearance.min_text_size),
            narrow: appearance.narrow,
        }
    }

    fn minimum_text_width(self) -> f32 {
        self.fixed + self.required * self.minimum / self.size
    }

    fn threshold(self, width: f32) -> FittedText {
        let ratio = (width - self.fixed) / self.required.max(1.);
        FittedText {
            size: (self.size * ratio).floor().clamp(self.minimum, self.size),
            icons_only: self.narrow == NarrowMode::Icons && width < self.minimum_text_width(),
        }
    }

    fn floor(self, absolute: f32) -> f32 {
        match self.narrow {
            NarrowMode::Stop => self.minimum_text_width().ceil().max(absolute),
            NarrowMode::Free | NarrowMode::Icons => absolute,
        }
    }
}

pub(super) fn font_family(appearance: &Appearance) -> &str {
    appearance.font_family.as_deref().unwrap_or(".SystemUIFont")
}

pub(super) fn installed_font_families() -> Vec<String> {
    unsafe extern "system" fn collect(
        font: *const LOGFONTW,
        _: *const TEXTMETRICW,
        _: u32,
        data: LPARAM,
    ) -> i32 {
        // EnumFontFamiliesExW supplies a LOGFONTW and forwards our collection pointer.
        let face = unsafe { &(*font).lfFaceName };
        let names = unsafe { &mut *(data.0 as *mut BTreeSet<String>) };
        let end = face
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(face.len());
        if end != 0
            && face[0] != u16::from(b'@')
            && let Ok(name) = String::from_utf16(&face[..end])
        {
            names.insert(name);
        }
        1
    }

    let mut names = BTreeSet::<String>::new();
    let filter = LOGFONTW {
        lfCharSet: DEFAULT_CHARSET,
        ..Default::default()
    };
    // Enumeration is synchronous; both the font filter and the names storage
    // stay alive and the device context is released when the callback returns.
    unsafe {
        let dc = GetDC(None);
        if !dc.is_invalid() {
            EnumFontFamiliesExW(
                dc,
                &filter,
                Some(collect),
                LPARAM((&raw mut names) as isize),
                0,
            );
            ReleaseDC(None, dc);
        }
    }
    names.into_iter().collect()
}

pub(super) struct LayoutState {
    widths: PaneWidths,
    drag: Option<Drag>,
    pub sidebar: FittedText,
    pub list: FittedText,
    pub info: FittedText,
    pub toolbar: FittedText,
    sidebar_width: f32,
    list_width: f32,
    info_width: f32,
    details_height: f32,
    sidebar_floor: f32,
    list_floor: f32,
    info_floor: f32,
    details_max: f32,
}

impl LayoutState {
    pub fn new(widths: PaneWidths) -> Self {
        let text = FittedText {
            size: 14.,
            icons_only: false,
        };
        Self {
            widths,
            drag: None,
            sidebar: text,
            list: text,
            info: text,
            toolbar: text,
            sidebar_width: 0.,
            list_width: 0.,
            info_width: 0.,
            details_height: 0.,
            sidebar_floor: PANEL_FLOOR,
            list_floor: LIST_FLOOR,
            info_floor: PANEL_FLOOR,
            details_max: DETAILS_FLOOR,
        }
    }

    pub fn resolve(
        &mut self,
        appearance: &Appearance,
        show_sidebar: bool,
        show_info: bool,
        window: &Window,
    ) {
        let available = window.viewport_size();
        let sidebar = TextFit::measure(window, "クイック アクセス", 50., appearance);
        let list = TextFit::measure(window, "ファイル名", 40., appearance);
        let info = TextFit::measure(window, "プレビュー", 48., appearance);
        let toolbar = TextFit::measure(
            window,
            "新規フォルダー 切り取り コピー 貼り付け 名前変更 削除 表示 並べ替え グループ 詳細ペイン プレビューペイン 設定",
            300.,
            appearance,
        );
        self.sidebar_floor = sidebar.floor(PANEL_FLOOR);
        self.list_floor = list.floor(LIST_FLOOR);
        self.info_floor = info.floor(PANEL_FLOOR);
        let usable = (f32::from(available.width)
            - DIVIDER * (u8::from(show_sidebar) + u8::from(show_info)) as f32)
            .max(0.);
        let panel_budget = (usable - self.list_floor).max(0.);
        (self.sidebar_width, self.info_width) = fit_sides(
            show_sidebar.then_some((self.sidebar_floor, f32::from(self.widths.sidebar))),
            show_info.then_some((self.info_floor, f32::from(self.widths.info))),
            panel_budget,
        );
        self.list_width = usable - self.sidebar_width - self.info_width;
        self.sidebar = sidebar.threshold(self.sidebar_width);
        self.list = list.threshold(self.list_width);
        self.info = info.threshold(self.info_width);
        self.toolbar = toolbar.threshold(f32::from(available.width));
        self.details_max = (f32::from(available.height) - 228.).max(DETAILS_FLOOR);
        self.details_height = f32::from(self.widths.details).clamp(DETAILS_FLOOR, self.details_max);
    }

    pub fn sidebar_width(&self) -> f32 {
        self.sidebar_width
    }

    pub fn sidebar_font(&self) -> f32 {
        self.sidebar.size
    }

    pub fn list_width(&self) -> f32 {
        self.list_width
    }

    pub fn info_width(&self) -> f32 {
        self.info_width
    }

    pub fn details_height(&self) -> f32 {
        self.details_height
    }

    fn start(&mut self, splitter: Splitter, at: Point<Pixels>) {
        let (origin, start, floor, maximum) = match splitter {
            Splitter::Sidebar => (
                f32::from(at.x),
                self.sidebar_width,
                self.sidebar_floor,
                self.sidebar_width + self.list_width - self.list_floor,
            ),
            Splitter::Info => (
                f32::from(at.x),
                self.info_width,
                self.info_floor,
                self.info_width + self.list_width - self.list_floor,
            ),
            Splitter::Details => (
                f32::from(at.y),
                self.details_height,
                DETAILS_FLOOR,
                self.details_max,
            ),
        };
        self.drag = Some(Drag {
            splitter,
            before: self.widths,
            origin,
            start,
            minimum: floor.min(start),
            maximum: maximum.max(start),
        });
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn move_splitter(&mut self, at: Point<Pixels>) -> bool {
        let Some(drag) = self.drag else {
            return false;
        };
        let delta = match drag.splitter {
            Splitter::Sidebar => f32::from(at.x) - drag.origin,
            Splitter::Info => drag.origin - f32::from(at.x),
            Splitter::Details => f32::from(at.y) - drag.origin,
        };
        let width = if delta == 0. {
            match drag.splitter {
                Splitter::Sidebar => drag.before.sidebar,
                Splitter::Info => drag.before.info,
                Splitter::Details => drag.before.details,
            }
        } else {
            (drag.start + delta)
                .clamp(drag.minimum, drag.maximum)
                .round() as u16
        };
        let value = self.size_mut(drag.splitter);
        if *value == width {
            return false;
        }
        *value = width;
        true
    }

    pub fn finish(&mut self, cancel: bool) -> Option<(Splitter, u16)> {
        let drag = self.drag.take()?;
        if cancel {
            self.widths = drag.before;
            return None;
        }
        let value = *self.size_mut(drag.splitter);
        match drag.splitter {
            Splitter::Sidebar if drag.before.sidebar == value => None,
            Splitter::Info if drag.before.info == value => None,
            Splitter::Details if drag.before.details == value => None,
            splitter => Some((splitter, value)),
        }
    }

    fn size_mut(&mut self, splitter: Splitter) -> &mut u16 {
        match splitter {
            Splitter::Sidebar => &mut self.widths.sidebar,
            Splitter::Info => &mut self.widths.info,
            Splitter::Details => &mut self.widths.details,
        }
    }
}

fn fit_sides(left: Option<(f32, f32)>, right: Option<(f32, f32)>, budget: f32) -> (f32, f32) {
    let (left_floor, left_wanted) = left.unwrap_or_default();
    let (right_floor, right_wanted) = right.unwrap_or_default();
    let floors = left_floor + right_floor;
    if floors > budget {
        let fraction = budget / floors;
        return (left_floor * fraction, right_floor * fraction);
    }
    let left_extra = (left_wanted - left_floor).max(0.);
    let right_extra = (right_wanted - right_floor).max(0.);
    let extra = left_extra + right_extra;
    let fraction = if extra > 0. {
        ((budget - floors) / extra).min(1.)
    } else {
        0.
    };
    (
        left_floor + left_extra * fraction,
        right_floor + right_extra * fraction,
    )
}

impl Explorer {
    pub(super) fn toolbar_mode(&self, key: &str) -> DisplayMode {
        self.layout.toolbar.mode(
            self.settings
                .0
                .0
                .borrow()
                .appearance
                .item_mode(&format!("toolbar:{key}")),
        )
    }

    pub(super) fn navigation_mode(&self, key: &str) -> DisplayMode {
        self.layout
            .sidebar
            .mode(self.settings.0.0.borrow().appearance.item_mode(key))
    }

    pub(super) fn pane_divider(&self, splitter: Splitter, cx: &Context<Self>) -> Stateful<Div> {
        let (key, cursor, horizontal) = match splitter {
            Splitter::Sidebar => ("sidebar-divider", gpui::CursorStyle::ResizeColumn, false),
            Splitter::Info => ("info-divider", gpui::CursorStyle::ResizeColumn, false),
            Splitter::Details => ("details-divider", gpui::CursorStyle::ResizeRow, true),
        };
        let active = self
            .layout
            .drag
            .is_some_and(|drag| drag.splitter == splitter);
        div()
            .id(key)
            .relative()
            .flex_shrink_0()
            .cursor(cursor)
            .when(horizontal, |divider| divider.h(px(DIVIDER)).w_full())
            .when(!horizontal, |divider| divider.w(px(DIVIDER)).h_full())
            .bg(color(if active { Role::Accent } else { Role::Panel }))
            .hover(|divider| divider.bg(color(Role::Accent)))
            .child(
                div()
                    .absolute()
                    .bg(color(if active { Role::Accent } else { Role::Border }))
                    .when(horizontal, |line| line.top(px(2.)).h(px(1.)).w_full())
                    .when(!horizontal, |line| line.left(px(2.)).w(px(1.)).h_full()),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    this.layout.start(splitter, event.position);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
    }

    pub(super) fn finish_splitter(&mut self, cancel: bool, cx: &mut Context<Self>) -> bool {
        if !self.layout.dragging() {
            return false;
        }
        if let Some((splitter, value)) = self.layout.finish(cancel) {
            // Persist this window's change as the default for new windows.
            self.settings.change(|prefs| {
                let widths = &mut prefs.appearance.pane_widths;
                match splitter {
                    Splitter::Sidebar => widths.sidebar = value,
                    Splitter::Info => widths.info = value,
                    Splitter::Details => widths.details = value,
                }
            });
        }
        cx.notify();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_sides_preserves_requested_sizes_until_first_overflow() {
        let sides = (Some((40., 100.)), Some((40., 150.)));
        assert_eq!(fit_sides(sides.0, sides.1, 250.), (100., 150.));
        let (left, right) = fit_sides(sides.0, sides.1, 249.);
        assert_eq!((left + right).round(), 249.);
        assert!(left < 100. && right < 150.);
        assert_eq!(fit_sides(sides.0, sides.1, 20.), (10., 10.));
    }

    #[test]
    fn narrow_text_switches_after_first_pixel_below_minimum() {
        let fit = TextFit {
            required: 56.,
            fixed: 32.,
            size: 14.,
            minimum: 10.,
            narrow: NarrowMode::Icons,
        };
        assert_eq!(fit.threshold(88.).size, 14.);
        assert!(!fit.threshold(72.).icons_only);
        assert!(fit.threshold(71.).icons_only);
        assert_eq!(fit.threshold(71.).size, 10.);
        assert_eq!(
            fit.threshold(71.).mode(DisplayMode::Hidden),
            DisplayMode::Hidden
        );
    }
}
