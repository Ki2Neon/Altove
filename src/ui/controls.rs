use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, ClipboardItem, Context, Pixels, Point, ScrollHandle, SharedString, Window,
    anchored, deferred, div, point, prelude::*, px,
};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::ClientToScreen,
};

use crate::{
    browser::RequestKey,
    native_menu::{MenuAction, MenuRequest, MenuResult, MenuTarget, NativeOutcome},
    prefs::{Column, ContextMenuStyle, GroupBy, Layout, Preferences, Startup, StoredPath},
    shell,
    theme::{Role, Theme, color},
};

use super::{
    Command, Explorer, TAB_LIMIT,
    icons::{Icon, icon},
    model::{Item, ItemId, Location},
    owner_hwnd,
};

#[path = "settings.rs"]
mod settings;

pub(super) use settings::SettingsPanel;

#[derive(Clone)]
pub(super) struct MenuFallback {
    at: Point<Pixels>,
    key: RequestKey,
    query: u64,
    selected: std::collections::HashSet<ItemId>,
    confirmed: bool,
}

impl MenuFallback {
    fn accepts(&self, explorer: &Explorer) -> bool {
        let tab = explorer.current();
        tab.accepts_search(self.key, self.query)
            && tab.pending.is_none()
            && self.selected == tab.selected
    }
}

pub(super) struct Popup {
    kind: PopupKind,
    focused: Option<usize>,
    scroll: ScrollHandle,
}

impl Popup {
    fn new(kind: PopupKind) -> Self {
        Self {
            kind,
            focused: None,
            scroll: ScrollHandle::new(),
        }
    }
}

enum PopupKind {
    Context(MenuFallback),
    Options(Options, Point<Pixels>),
    Tab(u64, Point<Pixels>),
    Sidebar(Location, Point<Pixels>),
}

#[derive(Clone, Copy)]
enum Options {
    View,
    Sort,
    Group,
    Columns,
}

#[derive(Clone, Copy)]
enum Toggle {
    SingleClick,
    Checkboxes,
    RightDragWindow,
    Extensions,
    Hidden,
    System,
    Sidebar,
    Details,
    Preview,
    Recents,
}

impl Toggle {
    fn field(self, prefs: &mut Preferences) -> &mut bool {
        match self {
            Self::SingleClick => &mut prefs.single_click,
            Self::Checkboxes => &mut prefs.checkboxes,
            Self::RightDragWindow => &mut prefs.right_drag_window,
            Self::Extensions => &mut prefs.show_extensions,
            Self::Hidden => &mut prefs.show_hidden,
            Self::System => &mut prefs.show_system,
            Self::Sidebar => &mut prefs.sidebar,
            Self::Details => &mut prefs.details,
            Self::Preview => &mut prefs.preview,
            Self::Recents => &mut prefs.show_recents,
        }
    }

    fn checked(self, prefs: &Preferences) -> bool {
        match self {
            Self::SingleClick => prefs.single_click,
            Self::Checkboxes => prefs.checkboxes,
            Self::RightDragWindow => prefs.right_drag_window,
            Self::Extensions => prefs.show_extensions,
            Self::Hidden => prefs.show_hidden,
            Self::System => prefs.show_system,
            Self::Sidebar => prefs.sidebar,
            Self::Details => prefs.details,
            Self::Preview => prefs.preview,
            Self::Recents => prefs.show_recents,
        }
    }
}

#[derive(Clone)]
enum Control {
    Command(Command),
    WindowsMenu,
    ContextMenuStyle(ContextMenuStyle),
    Show(Options, Point<Pixels>),
    Settings(bool),
    Theme(Theme),
    Startup(Startup),
    Toggle(Toggle),
    Layout(Layout),
    Sort(Column),
    Descending(bool),
    Group(GroupBy),
    Compact,
    ColumnVisible(Column),
    ColumnWidth(Column, i16),
    ColumnMove(Column, isize),
    SaveDefault,
    ResetFolder,
    ResetViews,
    ClearRecents,
    OpenParent,
    Reveal(PathBuf),
    OpenTab(Location),
    OpenLocation(Location),
    CopyPath,
    PasteInto(PathBuf),
    Pin(PathBuf),
    Unpin(PathBuf),
    Restore,
    EmptyBin,
    CloseTab(u64),
    DuplicateTab(u64),
    MoveTab(u64),
}

impl Control {
    fn menu_icon(&self) -> Option<Icon> {
        use super::Command as Cmd;

        Some(match self {
            Self::Command(Cmd::Refresh) => Icon::Refresh,
            Self::Command(Cmd::NewFolder) => Icon::FolderAdd,
            Self::Command(Cmd::Properties) => Icon::Info,
            Self::Command(Cmd::Activate) | Self::OpenLocation(_) => Icon::FolderOpen,
            Self::Command(Cmd::Copy) => Icon::Copy,
            Self::Command(Cmd::Cut) => Icon::Cut,
            Self::Command(Cmd::Paste) | Self::PasteInto(_) => Icon::Paste,
            Self::Command(Cmd::Rename) => Icon::Edit,
            Self::Command(Cmd::Delete) => Icon::Delete,
            Self::Command(Cmd::DeletePermanently) | Self::EmptyBin => Icon::DeleteForever,
            Self::WindowsMenu => Icon::Window,
            Self::Show(Options::View, _) => Icon::ViewList,
            Self::Show(Options::Sort, _) => Icon::Sort,
            Self::Show(Options::Group, _) => Icon::Workspaces,
            Self::Show(Options::Columns, _) => Icon::ViewColumn,
            Self::Settings(_) => Icon::Settings,
            Self::Layout(Layout::Details) => Icon::TableRows,
            Self::Layout(Layout::List) => Icon::ViewList,
            Self::Layout(Layout::Content) => Icon::Description,
            Self::Layout(Layout::Tiles) => Icon::ViewModule,
            Self::Layout(_) => Icon::Grid,
            Self::Sort(column) | Self::ColumnVisible(column) => column_icon(*column),
            Self::Descending(false) => Icon::ArrowUp,
            Self::Descending(true) => Icon::ArrowDown,
            Self::Group(GroupBy::None) => Icon::Block,
            Self::Group(GroupBy::Name) => Icon::SortByName,
            Self::Group(GroupBy::Kind) => Icon::Category,
            Self::Group(GroupBy::Modified | GroupBy::Created) => Icon::Calendar,
            Self::Group(GroupBy::Size) => Icon::Usage,
            Self::Compact => Icon::DensitySmall,
            Self::Toggle(Toggle::Sidebar) => Icon::DockLeft,
            Self::Toggle(Toggle::Details) => Icon::ViewColumn,
            Self::Toggle(Toggle::Preview) => Icon::Preview,
            Self::Toggle(Toggle::Extensions) => Icon::Description,
            Self::Toggle(Toggle::Hidden) => Icon::VisibilityOff,
            Self::Toggle(Toggle::Checkboxes) => Icon::Checkbox,
            Self::OpenParent => Icon::ArrowUp,
            Self::Reveal(_) => Icon::OpenNew,
            Self::OpenTab(_) => Icon::Tab,
            Self::CopyPath => Icon::Link,
            Self::Pin(_) => Icon::Pin,
            Self::Unpin(_) => Icon::Unpin,
            Self::Restore => Icon::Restore,
            Self::CloseTab(_) => Icon::Close,
            Self::DuplicateTab(_) => Icon::TabDuplicate,
            Self::MoveTab(_) => Icon::TabMove,
            _ => return None,
        })
    }
}

fn column_icon(column: Column) -> Icon {
    match column {
        Column::Name => Icon::SortByName,
        Column::Kind => Icon::Category,
        Column::Modified | Column::Created => Icon::Calendar,
        Column::Size => Icon::Usage,
    }
}

struct Choice {
    title: SharedString,
    control: Control,
    leading: Option<Icon>,
    swatches: Option<[gpui::Rgba; 3]>,
    marked: bool,
    enabled: bool,
    focused: bool,
}

impl Choice {
    fn new(title: impl Into<SharedString>, control: Control) -> Self {
        Self {
            title: title.into(),
            control,
            leading: None,
            swatches: None,
            marked: false,
            enabled: true,
            focused: false,
        }
    }

    fn marked(mut self, marked: bool) -> Self {
        self.marked = marked;
        self
    }

    fn leading(mut self, glyph: Icon) -> Self {
        self.leading = Some(glyph);
        self
    }

    fn swatches(mut self, colors: [gpui::Rgba; 3]) -> Self {
        self.swatches = Some(colors);
        self
    }

    fn if_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    fn glyphs(&self, menu: bool) -> (Option<Icon>, bool) {
        if menu {
            (
                self.leading.or_else(|| self.control.menu_icon()),
                self.marked,
            )
        } else {
            (self.leading.or(self.marked.then_some(Icon::Check)), false)
        }
    }
}

const LAYOUTS: [Layout; 8] = [
    Layout::Details,
    Layout::List,
    Layout::IconsSmall,
    Layout::IconsMedium,
    Layout::IconsLarge,
    Layout::IconsExtraLarge,
    Layout::Tiles,
    Layout::Content,
];
const COLUMNS: [Column; 5] = [
    Column::Name,
    Column::Kind,
    Column::Modified,
    Column::Created,
    Column::Size,
];
const GROUPS: [(GroupBy, &str); 6] = [
    (GroupBy::None, "なし"),
    (GroupBy::Name, "名前"),
    (GroupBy::Kind, "種類"),
    (GroupBy::Modified, "更新日時"),
    (GroupBy::Created, "作成日時"),
    (GroupBy::Size, "サイズ"),
];

pub(super) fn column_label(column: Column) -> &'static str {
    match column {
        Column::Name => "名前",
        Column::Kind => "種類",
        Column::Modified => "更新日時",
        Column::Created => "作成日時",
        Column::Size => "サイズ",
    }
}

pub(super) fn layout_label(layout: Layout) -> &'static str {
    match layout {
        Layout::Details => "詳細",
        Layout::List => "一覧",
        Layout::IconsSmall => "小アイコン",
        Layout::IconsMedium => "中アイコン",
        Layout::IconsLarge => "大アイコン",
        Layout::IconsExtraLarge => "特大アイコン",
        Layout::Tiles => "並べて表示",
        Layout::Content => "コンテンツ",
    }
}

impl Explorer {
    pub(super) fn native_command_running(&self) -> bool {
        self.active_menu
            .as_ref()
            .is_some_and(|(_, _, menu)| menu.confirmed)
    }

    pub(super) fn dismiss_menu(&mut self) {
        self.native.cancel();
        if !self.native_command_running() {
            self.active_menu = None;
        }
        self.popup = None;
    }

    pub(super) fn context_menu(
        &mut self,
        row: Option<usize>,
        position: Option<Point<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let started = self.perf.then(std::time::Instant::now);
        if self.current().pending.is_some() || self.modal_settings {
            return;
        }
        self.dismiss_menu();
        let row = row.or_else(|| {
            position
                .is_none()
                .then_some(self.current().cursor)
                .flatten()
        });
        let at = position.unwrap_or_else(|| point(px(240.), px(155.)));
        if let Some(row) = row {
            if let Some(item) = self.current().displayed().get(row) {
                if self.current().selected.contains(&item.id()) {
                    self.current_mut().cursor = Some(row);
                } else {
                    self.select_row(row, false, false, cx);
                }
            } else {
                cx.notify();
                return;
            }
        } else {
            self.current_mut().clear_selection();
            self.reset_selection_panes(cx);
        }
        window.focus(&self.list_focus);
        let tab = self.current();
        let fallback = MenuFallback {
            at,
            key: tab.key(),
            query: tab.query_generation,
            selected: tab.selected.clone(),
            confirmed: false,
        };
        let style = self.settings.0.0.borrow().context_menu;
        if (style == crate::prefs::ContextMenuStyle::WindowsClassic
            || position.is_some() && window.modifiers().shift)
            && self.show_windows_context(&fallback, true, window, cx)
        {
            return;
        }
        self.popup = Some(Popup::new(PopupKind::Context(fallback)));
        if let Some(started) = started {
            let selected = self.current().selected.len();
            window.on_next_frame(move |_, _| {
                super::perf_sample("context_menu_frame", started, selected);
            });
        }
        cx.notify();
    }

    fn has_windows_menu_target(&self) -> bool {
        let tab = self.current();
        if tab.pending.is_some() {
            return false;
        }
        match tab.selected.iter().next() {
            None => tab.path().is_some(),
            Some(ItemId::File(first)) => {
                let parent = first.parent();
                tab.selected
                    .iter()
                    .all(|item| matches!(item, ItemId::File(path) if path.parent() == parent))
            }
            Some(ItemId::Shell(_)) => tab
                .selected
                .iter()
                .all(|item| matches!(item, ItemId::Shell(_))),
        }
    }

    fn open_windows_context(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(popup) = self.popup.take() else {
            return;
        };
        if let PopupKind::Context(fallback) = &popup.kind
            && fallback.accepts(self)
            && self.show_windows_context(fallback, false, window, cx)
        {
            return;
        }
        self.popup = Some(popup);
        cx.notify();
    }

    fn show_windows_context(
        &mut self,
        fallback: &MenuFallback,
        include_altove_items: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.operation.is_some()
            || self.native_command_running()
            || !self.has_windows_menu_target()
        {
            return false;
        }
        let owner = owner_hwnd(window);
        if owner == 0 {
            return false;
        }
        let Some(POINT { x, y }) = screen_position(owner, fallback.at, window) else {
            return false;
        };
        let target = match self.current().selected.iter().next() {
            None => {
                let Some(path) = self.current().path() else {
                    return false;
                };
                MenuTarget::Background(path.to_path_buf())
            }
            Some(ItemId::File(_)) => MenuTarget::Paths(self.current().selected_paths()),
            Some(ItemId::Shell(_)) => MenuTarget::Shell(self.selected_shell()),
        };
        let token = self.request_id();
        match self.native.show(MenuRequest {
            token,
            owner,
            x,
            y,
            target,
            include_altove_items,
        }) {
            Ok(()) => {
                self.active_menu = Some((token, fallback.key, fallback.clone()));
                cx.notify();
                true
            }
            Err(error) => {
                self.status = Some(error);
                false
            }
        }
    }

    pub(super) fn menu_event(
        &mut self,
        event: MenuResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((token, key, fallback)) = self.active_menu.as_ref() else {
            return;
        };
        if *token != event.token {
            return;
        }
        let in_scope = *key == self.current().key() && fallback.accepts(self);
        if matches!(event.result, Ok(NativeOutcome::Selected)) {
            if !in_scope || self.operation.is_some() {
                self.dismiss_menu();
                return;
            }
            if self.native.confirm(event.token)
                && let Some((_, _, fallback)) = &mut self.active_menu
            {
                fallback.confirmed = true;
            }
            return;
        }
        let Some((_, _, fallback)) = self.active_menu.take() else {
            return;
        };
        match event.result {
            Ok(NativeOutcome::Dismissed | NativeOutcome::Selected) => {}
            Ok(NativeOutcome::Invoked) => {
                self.status = Some("Windows の操作を実行した".into());
                self.refresh_shell_views(&[], true, cx);
                if in_scope {
                    self.refresh_current(cx);
                }
            }
            Ok(NativeOutcome::AppAction(action)) if in_scope => match action {
                MenuAction::View | MenuAction::Sort | MenuAction::Group => {
                    self.options_menu(action, fallback.at, cx);
                }
                MenuAction::Refresh => self.dispatch(Command::Refresh, window, cx),
                MenuAction::Copy => self.dispatch(Command::Copy, window, cx),
                MenuAction::Cut => self.dispatch(Command::Cut, window, cx),
                MenuAction::Paste if fallback.selected.is_empty() => {
                    self.dispatch(Command::Paste, window, cx);
                }
                MenuAction::Paste => {
                    if let Some(path) = self
                        .current()
                        .selected_entry()
                        .filter(|item| item.directory())
                        .and_then(Item::path)
                        .map(std::path::Path::to_path_buf)
                    {
                        self.paste_into(path, window, cx);
                    }
                }
                MenuAction::Rename => self.dispatch(Command::Rename, window, cx),
                MenuAction::Properties => self.properties(window, cx),
                MenuAction::OpenParent => self.open_selection_parent(window, cx),
                MenuAction::Altove => self.popup = Some(Popup::new(PopupKind::Context(fallback))),
            },
            Ok(NativeOutcome::AppAction(_)) => {
                self.status = Some("表示先が変わったため操作を取り消した".into());
            }
            Err(error) if fallback.confirmed => {
                self.status = Some(format!("Windows の操作が失敗 · {error}"));
                if in_scope {
                    self.refresh_current(cx);
                }
            }
            Err(error) if in_scope => {
                self.status = Some(format!("Windows のメニューを開けません · {error}"));
                self.popup = Some(Popup::new(PopupKind::Context(fallback)));
            }
            Err(_) => {}
        }
        cx.notify();
    }

    pub(super) fn options_menu(
        &mut self,
        action: MenuAction,
        at: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let options = match action {
            MenuAction::View => Options::View,
            MenuAction::Sort => Options::Sort,
            MenuAction::Group => Options::Group,
            _ => return,
        };
        self.dismiss_menu();
        self.popup = Some(Popup::new(PopupKind::Options(options, at)));
        cx.notify();
    }

    pub(super) fn tab_menu(&mut self, id: u64, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.dismiss_menu();
        self.popup = Some(Popup::new(PopupKind::Tab(id, at)));
        cx.notify();
    }

    pub(super) fn sidebar_menu(
        &mut self,
        location: Location,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_menu();
        window.focus(&self.list_focus);
        self.popup = Some(Popup::new(PopupKind::Sidebar(location, at)));
        cx.notify();
    }

    fn pin_choice(&self, path: &Path) -> Choice {
        let path_key = StoredPath::from_path(path);
        if self.settings.0.0.borrow().pins.contains(&path_key) {
            Choice::new("ホームから固定解除", Control::Unpin(path.to_path_buf()))
        } else {
            Choice::new("ホームに固定", Control::Pin(path.to_path_buf()))
        }
    }

    fn context_choices(&self, fallback: &MenuFallback) -> Vec<Choice> {
        use Control::{
            Command as Dispatch, CopyPath, EmptyBin, OpenParent, OpenTab, PasteInto, Restore,
            Reveal, Settings, Show,
        };

        if !fallback.accepts(self) {
            return Vec::new();
        }
        let tab = self.current();
        let recycle_bin = tab.location == Some(Location::RecycleBin);
        let pane = tab.folder_for_operation().is_some();
        let busy = self.operation.is_some();
        let item = tab.selected_entry();
        let mut choices = Vec::new();
        if fallback.selected.is_empty() {
            if recycle_bin {
                choices.push(
                    Choice::new("ごみ箱を空にする", EmptyBin)
                        .if_enabled(!busy && !tab.displayed().is_empty()),
                );
            }
            choices.extend([
                Choice::new("表示", Show(Options::View, fallback.at)),
                Choice::new("並べ替え", Show(Options::Sort, fallback.at)),
                Choice::new("グループ化", Show(Options::Group, fallback.at)),
                Choice::new("更新", Dispatch(Command::Refresh)),
                Choice::new("新しいフォルダー", Dispatch(Command::NewFolder))
                    .if_enabled(pane && !busy),
                Choice::new("貼り付け", Dispatch(Command::Paste)).if_enabled(pane && !busy),
                Choice::new("プロパティ", Dispatch(Command::Properties)).if_enabled(pane && !busy),
                Choice::new("設定", Settings(true)),
            ]);
        } else if recycle_bin {
            choices.extend([
                Choice::new("元に戻す", Restore).if_enabled(!busy),
                Choice::new("完全に削除", Dispatch(Command::DeletePermanently)).if_enabled(!busy),
                Choice::new("プロパティ", Dispatch(Command::Properties))
                    .if_enabled(item.is_some() && !busy),
            ]);
        } else {
            let path_items = fallback
                .selected
                .iter()
                .all(|item| matches!(item, ItemId::File(_)));
            choices.push(
                Choice::new("開く", Dispatch(Command::Activate))
                    .if_enabled(item.is_some() && !busy),
            );
            if let Some(location) = item.and_then(Item::location) {
                choices.push(
                    Choice::new("新しいタブで開く", OpenTab(location))
                        .if_enabled(self.tabs.len() < TAB_LIMIT),
                );
            }
            if let Some(path) = item.and_then(Item::path) {
                if path.parent().is_some() {
                    choices.push(Choice::new("親フォルダーを開く", OpenParent));
                    choices.push(
                        Choice::new("エクスプローラーで表示", Reveal(path.to_path_buf()))
                            .if_enabled(!busy),
                    );
                }
                if item.is_some_and(Item::directory) {
                    choices.push(self.pin_choice(path));
                    choices.push(
                        Choice::new("フォルダーに貼り付け", PasteInto(path.to_path_buf()))
                            .if_enabled(!busy),
                    );
                }
            }
            choices.extend([
                Choice::new("パスをコピー", CopyPath).if_enabled(path_items),
                Choice::new("切り取り", Dispatch(Command::Cut)).if_enabled(path_items && !busy),
                Choice::new("コピー", Dispatch(Command::Copy)).if_enabled(path_items && !busy),
                Choice::new("名前の変更", Dispatch(Command::Rename))
                    .if_enabled(item.and_then(Item::path).is_some() && path_items && !busy),
                Choice::new("削除", Dispatch(Command::Delete)).if_enabled(path_items && !busy),
                Choice::new("プロパティ", Dispatch(Command::Properties))
                    .if_enabled(item.is_some() && !busy),
            ]);
        }
        if self.has_windows_menu_target() {
            choices.push(
                Choice::new("Windows のその他の操作", Control::WindowsMenu)
                    .if_enabled(!busy && !self.native_command_running()),
            );
        }
        choices
    }

    fn option_choices(&self, options: Options, at: Point<Pixels>) -> Vec<Choice> {
        use Control::{ColumnVisible, Compact, Descending, Group, Layout, Show, Sort};

        let view = self.view(self.current());
        let prefs = self.settings.0.0.borrow();
        match options {
            Options::View => LAYOUTS
                .into_iter()
                .map(|layout| {
                    Choice::new(layout_label(layout), Layout(layout)).marked(layout == view.layout)
                })
                .chain([
                    Choice::new("コンパクト表示", Compact).marked(view.compact),
                    Choice::new("列の設定", Show(Options::Columns, at)),
                    Choice::new("ナビゲーション", Control::Toggle(Toggle::Sidebar))
                        .marked(prefs.sidebar),
                    Choice::new("詳細ペイン", Control::Toggle(Toggle::Details))
                        .marked(prefs.details),
                    Choice::new("プレビュー ペイン", Control::Toggle(Toggle::Preview))
                        .marked(prefs.preview),
                    Choice::new("ファイル名拡張子", Control::Toggle(Toggle::Extensions))
                        .marked(prefs.show_extensions),
                    Choice::new("隠しファイル", Control::Toggle(Toggle::Hidden))
                        .marked(prefs.show_hidden),
                    Choice::new(
                        "項目選択のチェック ボックス",
                        Control::Toggle(Toggle::Checkboxes),
                    )
                    .marked(prefs.checkboxes),
                ])
                .collect(),
            Options::Sort => COLUMNS
                .into_iter()
                .map(|column| {
                    Choice::new(column_label(column), Sort(column)).marked(column == view.sort)
                })
                .chain([
                    Choice::new("昇順", Descending(false)).marked(!view.descending),
                    Choice::new("降順", Descending(true)).marked(view.descending),
                ])
                .collect(),
            Options::Group => GROUPS
                .into_iter()
                .map(|(group, text)| Choice::new(text, Group(group)).marked(group == view.group))
                .collect(),
            Options::Columns => view
                .columns
                .iter()
                .map(|column| {
                    Choice::new(column_label(column.column), ColumnVisible(column.column))
                        .marked(column.visible)
                        .if_enabled(column.column != Column::Name)
                })
                .collect(),
        }
    }

    fn popup_choices(&self, popup: &Popup) -> (Point<Pixels>, Vec<Choice>) {
        match &popup.kind {
            PopupKind::Context(fallback) => (fallback.at, self.context_choices(fallback)),
            PopupKind::Options(options, at) => (*at, self.option_choices(*options, *at)),
            PopupKind::Tab(view, at) => (
                *at,
                vec![
                    Choice::new("タブを複製", Control::DuplicateTab(*view))
                        .if_enabled(self.tabs.len() < TAB_LIMIT),
                    Choice::new("別のウィンドウに移動", Control::MoveTab(*view))
                        .if_enabled(self.operation.is_none()),
                    Choice::new("タブを閉じる", Control::CloseTab(*view)),
                ],
            ),
            PopupKind::Sidebar(location, at) => {
                let mut choices = vec![
                    Choice::new("開く", Control::OpenLocation(location.clone())),
                    Choice::new("新しいタブで開く", Control::OpenTab(location.clone()))
                        .if_enabled(self.tabs.len() < TAB_LIMIT),
                ];
                choices.extend(location.path().map(|path| self.pin_choice(path)));
                (*at, choices)
            }
        }
    }

    pub(super) fn handle_popup_command(
        &mut self,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.modal_settings {
            match command {
                Command::ClearSelection => self.revert_settings_search(window, cx),
                Command::FocusSearch => self.focus_settings_search(window, cx),
                _ => {}
            }
            return true;
        }
        let Some(popup) = &self.popup else {
            return false;
        };
        match command {
            Command::ClearSelection => self.dismiss_menu(),
            Command::Activate => {
                let (_, choices) = self.popup_choices(popup);
                let focus = popup.focused.and_then(|index| choices.get(index));
                if let Some(choice) = focus.or_else(|| choices.iter().find(|choice| choice.enabled))
                    && choice.enabled
                {
                    self.use_control(choice.control.clone(), window, cx);
                }
            }
            Command::Up | Command::Down | Command::First | Command::Last => {
                let (_, choices) = self.popup_choices(popup);
                let enabled: Vec<_> = choices
                    .iter()
                    .enumerate()
                    .filter_map(|(index, choice)| choice.enabled.then_some(index))
                    .collect();
                let position = popup
                    .focused
                    .and_then(|index| enabled.iter().position(|row| *row == index));
                let next = match command {
                    Command::First => enabled.first(),
                    Command::Last => enabled.last(),
                    Command::Up => position
                        .and_then(|index| index.checked_sub(1))
                        .and_then(|index| enabled.get(index))
                        .or_else(|| enabled.last()),
                    _ => position
                        .and_then(|index| enabled.get(index + 1))
                        .or_else(|| enabled.first()),
                };
                if let Some(popup) = &mut self.popup {
                    popup.focused = next.copied();
                    if let Some(row) = next {
                        popup.scroll.scroll_to_item(*row);
                    }
                }
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    pub(super) fn render_popup(&self, cx: &Context<Self>) -> AnyElement {
        let Some(popup) = self.popup.as_ref() else {
            return div().absolute().into_any_element();
        };
        let (at, choices) = self.popup_choices(popup);
        if choices.is_empty() {
            return div().absolute().into_any_element();
        }
        deferred(
            div().absolute().top_0().left_0().size_full().child(
                anchored().position(at).child(
                    div()
                        .id("action-menu")
                        .occlude()
                        .w(px(232.))
                        .max_h(px(350.))
                        .overflow_y_scroll()
                        .track_scroll(&popup.scroll)
                        .p_1()
                        .rounded_lg()
                        .shadow_lg()
                        .bg(color(Role::Surface))
                        .text_color(color(Role::Ink))
                        .border_1()
                        .border_color(color(Role::Border))
                        .text_size(px(13.))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.dismiss_menu();
                            cx.notify();
                        }))
                        .children(choices.into_iter().enumerate().map(|(index, mut choice)| {
                            choice.focused = popup.focused == Some(index);
                            self.control_button(("menu-option", index), choice, cx)
                        })),
                ),
            ),
        )
        .into_any_element()
    }

    fn control_button(
        &self,
        id: impl Into<gpui::ElementId>,
        choice: Choice,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let (leading, check_at_end) = choice.glyphs(!self.modal_settings);
        let Choice {
            title,
            control,
            swatches,
            marked,
            enabled,
            focused,
            ..
        } = choice;
        let highlighted = marked || focused;
        let submenu = matches!(control, Control::Show(..));
        let foreground = color(if highlighted {
            Role::SelectionText
        } else if enabled {
            Role::Ink
        } else {
            Role::Muted
        });
        div()
            .id(id)
            .flex()
            .items_center()
            .gap_2()
            .min_h(px(26.))
            .px_2()
            .rounded_md()
            .text_color(foreground)
            .when(highlighted, |row| row.bg(color(Role::Selected)))
            .when(enabled, |row| {
                row.cursor_pointer()
                    .when(self.modal_settings, |row| {
                        row.tab_index(0).focus(|row| {
                            row.bg(color(Role::Selected))
                                .text_color(color(Role::SelectionText))
                        })
                    })
                    .hover(move |row| {
                        row.bg(color(if highlighted {
                            Role::Selected
                        } else {
                            Role::Hover
                        }))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.use_control(control.clone(), window, cx);
                    }))
            })
            .when(leading.is_some() || self.modal_settings, |row| {
                row.child(
                    div()
                        .w(px(16.))
                        .flex_shrink_0()
                        .when_some(leading, |row, glyph| {
                            row.child(icon(glyph, px(16.), foreground))
                        }),
                )
            })
            .child(
                div()
                    .min_w_0()
                    .when(submenu || check_at_end || swatches.is_some(), |label| {
                        label.flex_1()
                    })
                    .child(title),
            )
            .when(check_at_end, |row| {
                row.child(icon(Icon::Check, px(16.), foreground))
            })
            .when(submenu, |row| {
                row.child(icon(Icon::ChevronRight, px(16.), foreground))
            })
            .when_some(swatches, |row, colors| {
                row.child(div().flex().gap_1().children(colors.map(|swatch| {
                    div()
                        .size(px(10.))
                        .rounded_full()
                        .border_1()
                        .border_color(color(Role::Border))
                        .bg(swatch)
                })))
            })
    }

    fn use_control(&mut self, control: Control, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Popup {
            kind: PopupKind::Context(fallback),
            ..
        }) = &self.popup
            && !fallback.accepts(self)
        {
            self.dismiss_menu();
            cx.notify();
            return;
        }
        if !matches!(control, Control::WindowsMenu) {
            self.dismiss_menu();
        }
        match control {
            Control::Command(command) => self.dispatch(command, window, cx),
            Control::WindowsMenu => self.open_windows_context(window, cx),
            Control::ContextMenuStyle(style) => {
                if self.settings.0.0.borrow().context_menu != style {
                    self.change_preferences(|prefs| prefs.context_menu = style, cx);
                }
            }
            Control::Show(options, at) => {
                self.popup = Some(Popup::new(PopupKind::Options(options, at)))
            }
            Control::Settings(show) => self.set_settings(show, window, cx),
            Control::Theme(theme) => {
                if self.settings.0.0.borrow().theme != theme {
                    self.change_preferences(|prefs| prefs.theme = theme, cx);
                }
            }
            Control::Startup(startup) => {
                self.change_preferences(|prefs| prefs.startup = startup, cx)
            }
            Control::Toggle(toggle) => self.change_preferences(
                |prefs| {
                    let value = toggle.field(prefs);
                    *value = !*value;
                },
                cx,
            ),
            Control::Layout(layout) => self.apply_view(|view| view.layout = layout, cx),
            Control::Sort(sort) => self.apply_view(|view| view.sort = sort, cx),
            Control::Descending(descending) => {
                self.apply_view(|view| view.descending = descending, cx)
            }
            Control::Group(group) => self.apply_view(|view| view.group = group, cx),
            Control::Compact => self.apply_view(|view| view.compact = !view.compact, cx),
            Control::ColumnVisible(column) if column != Column::Name => self.apply_view(
                |view| {
                    if let Some(prefs) =
                        view.columns.iter_mut().find(|prefs| prefs.column == column)
                    {
                        prefs.visible = !prefs.visible;
                    }
                },
                cx,
            ),
            Control::ColumnVisible(_) => {}
            Control::ColumnWidth(column, delta) => self.apply_view(
                |view| {
                    if let Some(prefs) =
                        view.columns.iter_mut().find(|prefs| prefs.column == column)
                    {
                        prefs.width = prefs.width.saturating_add_signed(delta).clamp(48, 2048);
                    }
                },
                cx,
            ),
            Control::ColumnMove(column, delta) => self.apply_view(
                |view| {
                    if let Some(before) =
                        view.columns.iter().position(|prefs| prefs.column == column)
                        && let Some(after) = before.checked_add_signed(delta)
                        && after < view.columns.len()
                    {
                        view.columns.swap(before, after);
                    }
                },
                cx,
            ),
            Control::SaveDefault => {
                let current = self.view(self.current());
                self.change_preferences(|prefs| prefs.default_view = current, cx);
            }
            Control::ResetFolder => {
                if let Some(path) = self.current().path().map(std::path::Path::to_path_buf) {
                    self.change_preferences(|prefs| prefs.reset_view(&path), cx);
                }
            }
            Control::ResetViews => self.change_preferences(Preferences::clear_views, cx),
            Control::ClearRecents => self.change_preferences(Preferences::clear_recents, cx),
            Control::OpenParent => self.open_selection_parent(window, cx),
            Control::Reveal(path) => self.submit(shell::Action::Reveal(path), window, cx),
            Control::OpenTab(location) => self.add_tab(location, window, cx),
            Control::OpenLocation(location) => self.visit_location(location, cx),
            Control::CopyPath => {
                let mut paths = self.current().selected_paths();
                paths.sort();
                let text = paths
                    .iter()
                    .map(|path| format!("\"{}\"", path.display()))
                    .collect::<Vec<_>>()
                    .join("\r\n");
                if !text.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            Control::PasteInto(path) => self.paste_into(path, window, cx),
            Control::Pin(path) => self.change_preferences(|prefs| prefs.pin(&path), cx),
            Control::Unpin(path) => self.unpin(path, cx),
            Control::Restore => self.restore(window, cx),
            Control::EmptyBin => self.submit(shell::Action::EmptyRecycleBin, window, cx),
            Control::CloseTab(view) => {
                if let Some(index) = self.find_tab(view) {
                    self.close_tab(index, window, cx);
                }
            }
            Control::DuplicateTab(view) => {
                if let Some(index) = self.find_tab(view) {
                    self.duplicate_tab(index, window, cx);
                }
            }
            Control::MoveTab(view) => {
                if let Some(index) = self.find_tab(view) {
                    self.move_tab_to_window(index, window, cx);
                }
            }
        }
        cx.notify();
    }

    fn paste_into(&mut self, destination: PathBuf, window: &Window, cx: &mut Context<Self>) {
        self.submit(
            shell::Action::Paste {
                destination,
                sequence: shell::clipboard_sequence(),
            },
            window,
            cx,
        );
    }
}

fn screen_position(owner: isize, at: Point<Pixels>, window: &Window) -> Option<POINT> {
    let scale = window.scale_factor();
    let mut position = POINT {
        x: (f32::from(at.x) * scale).round() as i32,
        y: (f32::from(at.y) * scale).round() as i32,
    };
    // The window handle is borrowed from GPUI and position is writable for the call.
    unsafe { ClientToScreen(HWND(owner as *mut _), &mut position) }
        .as_bool()
        .then_some(position)
}

#[cfg(test)]
mod tests {
    use super::{Choice, Column, Command, Control, Icon};

    #[test]
    fn context_menu_rows_use_action_icons_without_hiding_the_checked_state() {
        let windows = Choice::new("Windows メニュー", Control::WindowsMenu);
        let copy = Choice::new("コピー", Control::Command(Command::Copy));
        let checked = Choice::new("サイズ", Control::Sort(Column::Size)).marked(true);
        assert_eq!(windows.glyphs(true), (Some(Icon::Window), false));
        assert_eq!(copy.glyphs(true), (Some(Icon::Copy), false));
        assert_eq!(checked.glyphs(true), (Some(Icon::Usage), true));
        assert_eq!(checked.glyphs(false), (Some(Icon::Check), false));
        assert_eq!(copy.glyphs(false), (None, false));
    }
}
