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
    prefs::{Appearance, DisplayMode, Layout, NarrowMode, PaneWidths, Preferences},
    theme::{Role, color},
};

use super::{
    Command, Explorer,
    columns::{CELL_PADDING, ITEM_GAP},
    icons::Icon,
    views::DETAILS_GUTTER,
};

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
        Command::ToggleNavigationPane,
        "navigation-pane",
        "ナビゲーション ペイン",
        Icon::DockLeft,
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
    spacing: f32,
}

impl FittedText {
    pub fn normal(size: f32) -> Self {
        Self {
            size,
            icons_only: false,
            spacing: 1.,
        }
    }

    pub fn mode(self, preferred: DisplayMode) -> DisplayMode {
        if self.icons_only && preferred != DisplayMode::Hidden {
            DisplayMode::IconOnly
        } else {
            preferred
        }
    }

    pub fn space(self, normal: f32, minimum: f32) -> Pixels {
        px(minimum + (normal - minimum) * self.spacing)
    }
}

#[derive(Clone, Copy)]
pub(super) struct TextFit {
    pub text: f32,
    pub fixed: f32,
    pub spacing: (f32, f32),
}

impl TextFit {
    fn minimum_text_width(self, appearance: &Appearance) -> f32 {
        self.fixed
            + self.spacing.1
            + self.text * f32::from(appearance.min_text_size) / f32::from(appearance.text_size)
    }

    pub fn fit(self, width: f32, appearance: &Appearance) -> FittedText {
        let base = f32::from(appearance.text_size);
        let minimum = f32::from(appearance.min_text_size);
        let text_space = width - self.fixed - self.spacing.1;
        let reducible = self.spacing.0 - self.spacing.1;
        let spacing = if reducible > 0. {
            ((text_space - self.text) / reducible).clamp(0., 1.)
        } else {
            1.
        };
        let size = if self.text > 0. && text_space < self.text {
            (base * text_space / self.text).floor().clamp(minimum, base)
        } else {
            base
        };
        FittedText {
            size,
            icons_only: self.text > 0.
                && appearance.narrow == NarrowMode::Icons
                && width < self.minimum_text_width(appearance),
            spacing,
        }
    }

    fn floor(self, absolute: f32, appearance: &Appearance) -> f32 {
        match appearance.narrow {
            NarrowMode::Stop => self.minimum_text_width(appearance).ceil().max(absolute),
            NarrowMode::Free | NarrowMode::Icons => absolute,
        }
    }
}

pub(super) fn measure_text(window: &Window, label: &str, appearance: &Appearance) -> f32 {
    if label.is_empty() {
        return 0.;
    }
    let label: SharedString = label.to_owned().into();
    window
        .text_system()
        .shape_line(
            label.clone(),
            px(appearance.text_size.into()),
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
        .width
        .into()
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
    pub address: FittedText,
    sidebar_width: f32,
    list_width: f32,
    info_width: f32,
    info_label_width: Pixels,
    details_height: f32,
    sidebar_floor: f32,
    list_floor: f32,
    info_floor: f32,
    details_max: f32,
}

impl LayoutState {
    pub fn new(widths: PaneWidths) -> Self {
        let text = FittedText::normal(14.);
        Self {
            widths,
            drag: None,
            sidebar: text,
            list: text,
            info: text,
            toolbar: text,
            address: text,
            sidebar_width: 0.,
            list_width: 0.,
            info_width: 0.,
            info_label_width: px(70.),
            details_height: 0.,
            sidebar_floor: PANEL_FLOOR,
            list_floor: LIST_FLOOR,
            info_floor: PANEL_FLOOR,
            details_max: DETAILS_FLOOR,
        }
    }

    pub fn resolve(&mut self, prefs: &Preferences, list_layout: Layout, window: &Window) {
        let appearance = &prefs.appearance;
        let show_sidebar = prefs.sidebar;
        let show_info = prefs.details || prefs.preview;
        let available = window.viewport_size();
        let sidebar = TextFit {
            text: measure_text(window, "クイックアクセス", appearance),
            fixed: 32.,
            spacing: (24., 6.),
        };
        let (fixed, spacing) = list_spacing(list_layout, prefs.checkboxes);
        let list = TextFit {
            text: measure_text(window, "ファイル名", appearance),
            fixed,
            spacing,
        };
        let base = f32::from(appearance.text_size);
        let info_label = if prefs.details {
            measure_text(window, "更新日時", appearance)
        } else {
            0.
        };
        let label_at_base = info_label * (base - 2.) / base;
        let label_spacing = if prefs.details {
            (70. - label_at_base).max(0.)
        } else {
            0.
        };
        let info = TextFit {
            text: measure_text(window, "プレビュー", appearance) + label_at_base,
            fixed: 1.,
            spacing: if prefs.details {
                (24. + label_spacing, 6.)
            } else {
                (16., 4.)
            },
        };
        self.sidebar_floor = sidebar.floor(PANEL_FLOOR, appearance);
        self.list_floor = list.floor(LIST_FLOOR, appearance);
        self.info_floor = info.floor(PANEL_FLOOR, appearance);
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
        self.sidebar = sidebar.fit(self.sidebar_width, appearance);
        self.list = list.fit(self.list_width, appearance);
        self.info = info.fit(self.info_width, appearance);
        let label_width = info_label * ((self.info.size - 2.).max(8.)) / base;
        self.info_label_width = px(label_width.ceil()) + self.info.space(label_spacing, 0.);
        self.details_max = (f32::from(available.height) - 228.).max(DETAILS_FLOOR);
        self.details_height = f32::from(self.widths.details).clamp(DETAILS_FLOOR, self.details_max);
    }

    pub fn sidebar_width(&self) -> f32 {
        self.sidebar_width
    }

    pub fn list_width(&self) -> f32 {
        self.list_width
    }

    pub fn info_width(&self) -> f32 {
        self.info_width
    }

    pub fn info_label_width(&self) -> Pixels {
        self.info_label_width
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

fn list_spacing(layout: Layout, checkboxes: bool) -> (f32, (f32, f32)) {
    let fixed = if checkboxes { 16. } else { 0. };
    let gaps = if checkboxes { 2. } else { 1. };
    match layout {
        Layout::Details => (
            fixed + 18.,
            (
                2. * CELL_PADDING + DETAILS_GUTTER + ITEM_GAP * gaps,
                4. + 2. * gaps,
            ),
        ),
        Layout::List => (fixed + 18., (16. + 8. * gaps, 4. + 2. * gaps)),
        Layout::Tiles => (fixed + 42., (16. + 12. * gaps, 4. + 3. * gaps)),
        Layout::Content => (fixed + 40., (16. + 12. * gaps, 4. + 3. * gaps)),
        _ => (0., (4., 2.)),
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
            text: 56.,
            fixed: 28.,
            spacing: (12., 4.),
        };
        let appearance = Appearance {
            narrow: NarrowMode::Icons,
            ..Default::default()
        };
        assert!(!fit.fit(72., &appearance).icons_only);
        assert!(fit.fit(71., &appearance).icons_only);
        assert_eq!(fit.fit(71., &appearance).size, 10.);
        assert_eq!(
            fit.fit(71., &appearance).mode(DisplayMode::Hidden),
            DisplayMode::Hidden
        );
        assert_eq!(fit.floor(30., &appearance), 30.);
        assert_eq!(fit.floor(30., &Appearance::default()), 72.);
    }

    #[test]
    fn spacing_reaches_its_minimum_before_the_font_shrinks() {
        let fit = TextFit {
            text: 56.,
            fixed: 28.,
            spacing: (12., 4.),
        };
        let appearance = Appearance::default();
        assert_eq!(fit.fit(96., &appearance).space(12., 4.), px(12.));
        assert_eq!(fit.fit(95., &appearance).space(12., 4.), px(11.));
        assert_eq!(fit.fit(95., &appearance).size, 14.);
        assert_eq!(fit.fit(88., &appearance).space(12., 4.), px(4.));
        assert_eq!(fit.fit(88., &appearance).size, 14.);
        assert_eq!(fit.fit(87., &appearance).space(12., 4.), px(4.));
        assert_eq!(fit.fit(87., &appearance).size, 13.);
    }

    #[test]
    fn controls_without_labels_keep_the_base_font() {
        let fit = TextFit {
            text: 0.,
            fixed: 28.,
            spacing: (12., 4.),
        };
        let appearance = Appearance {
            narrow: NarrowMode::Icons,
            ..Default::default()
        };
        let fitted = fit.fit(28., &appearance);
        assert_eq!(fitted.space(12., 4.), px(4.));
        assert_eq!(fitted.size, 14.);
        assert!(!fitted.icons_only);
    }
}
