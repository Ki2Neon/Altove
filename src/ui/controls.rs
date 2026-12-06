use std::path::PathBuf;

use gpui::{
    AnyElement, ClipboardItem, Context, Pixels, Point, ScrollHandle, SharedString, Window,
    anchored, deferred, div, point, prelude::*, px, rgba,
};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::ClientToScreen,
};

use crate::{
    browser::RequestKey,
    native_menu::{MenuAction, MenuRequest, MenuResult, MenuTarget, NativeOutcome},
    prefs::{Column, GroupBy, Layout, Preferences, Startup},
    shell,
    theme::{Role, color},
};

use super::{
    Command, Explorer, TAB_LIMIT,
    model::{Item, ItemId, Location},
    owner_hwnd,
};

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
    Pin(PathBuf, Point<Pixels>),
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
    Show(Options, Point<Pixels>),
    Settings(bool),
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
    OpenPath(PathBuf),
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

struct Choice {
    title: SharedString,
    control: Control,
    marked: bool,
    enabled: bool,
    focused: bool,
}

impl Choice {
    fn new(title: impl Into<SharedString>, control: Control) -> Self {
        Self {
            title: title.into(),
            control,
            marked: false,
            enabled: true,
            focused: false,
        }
    }

    fn marked(mut self, marked: bool) -> Self {
        self.marked = marked;
        self
    }

    fn if_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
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
        let target = if fallback.selected.is_empty() {
            tab.path()
                .map(|path| MenuTarget::Background(path.to_path_buf()))
        } else {
            let paths = tab.selected_paths();
            if paths.len() == fallback.selected.len() {
                Some(MenuTarget::Paths(paths))
            } else {
                let pidls = self.selected_shell();
                (pidls.len() == fallback.selected.len()).then_some(MenuTarget::Shell(pidls))
            }
        };
        let owner = owner_hwnd(window);
        if let Some(target) = target
            && self.operation.is_none()
            && !self.native_command_running()
            && owner != 0
            && let Some(POINT { x, y }) = screen_position(owner, at, window)
        {
            let token = self.request_id();
            if self
                .native
                .show(MenuRequest {
                    token,
                    owner,
                    x,
                    y,
                    target,
                })
                .is_ok()
            {
                self.active_menu = Some((token, fallback.key, fallback));
                cx.notify();
                return;
            }
        }
        self.popup = Some(Popup::new(PopupKind::Context(fallback)));
        cx.notify();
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

    pub(super) fn pin_menu(&mut self, path: PathBuf, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.dismiss_menu();
        self.popup = Some(Popup::new(PopupKind::Pin(path, at)));
        cx.notify();
    }

    fn context_choices(&self, fallback: &MenuFallback) -> Vec<Choice> {
        use Control::{
            Command as Dispatch, CopyPath, EmptyBin, OpenParent, OpenTab, PasteInto, Pin, Restore,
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
                Choice::new("表示  ›", Show(Options::View, fallback.at)),
                Choice::new("並べ替え  ›", Show(Options::Sort, fallback.at)),
                Choice::new("グループ化  ›", Show(Options::Group, fallback.at)),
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
                if item.is_some_and(Item::directory) && tab.location != Some(Location::Home) {
                    choices.push(Choice::new("ホームに固定", Pin(path.to_path_buf())));
                }
                if item.is_some_and(Item::directory) {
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
                    Choice::new("列の設定  ›", Show(Options::Columns, at)),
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
            PopupKind::Pin(path, at) => (
                *at,
                vec![
                    Choice::new("開く", Control::OpenPath(path.clone())),
                    Choice::new(
                        "新しいタブで開く",
                        Control::OpenTab(Location::Folder(path.clone())),
                    )
                    .if_enabled(self.tabs.len() < TAB_LIMIT),
                    Choice::new("ホームから固定解除", Control::Unpin(path.clone())),
                ],
            ),
        }
    }

    pub(super) fn handle_popup_command(
        &mut self,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.modal_settings {
            if command == Command::ClearSelection {
                self.set_settings(false, window, cx);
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

    pub(super) fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_settings(!self.modal_settings, window, cx);
    }

    fn set_settings(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_menu();
        self.modal_settings = show;
        window.focus(if show {
            &self.settings_focus
        } else {
            &self.list_focus
        });
        cx.notify();
    }

    pub(super) fn settings_panel(&self, cx: &Context<Self>) -> AnyElement {
        if !self.modal_settings {
            return div().absolute().into_any_element();
        }
        let prefs = self.settings.0.0.borrow();
        let view = self.view(self.current());
        let startups = [
            (Startup::Home, "ホーム"),
            (Startup::ThisPc, "PC"),
            (Startup::Last, "最後のフォルダー"),
        ];
        let switches = [
            (Toggle::SingleClick, "シングルクリックで開く"),
            (Toggle::Checkboxes, "項目選択のチェック ボックスを表示"),
            (Toggle::Extensions, "ファイル名拡張子を表示"),
            (Toggle::Hidden, "隠しファイルを表示"),
            (Toggle::System, "保護されたシステムファイルを表示"),
            (Toggle::Sidebar, "ナビゲーション ペインを表示"),
            (Toggle::Details, "詳細ペインを表示"),
            (Toggle::Preview, "プレビュー ペインを表示"),
            (Toggle::Recents, "最近使った項目を表示"),
        ];
        let content = div()
            .id("settings-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_4()
            .child(section("起動時の場所"))
            .children(
                startups
                    .into_iter()
                    .enumerate()
                    .map(|(i, (startup, label))| {
                        self.control_button(
                            ("startup-choice", i),
                            Choice::new(label, Control::Startup(startup))
                                .marked(prefs.startup == startup),
                            cx,
                        )
                    }),
            )
            .child(section("表示と操作"))
            .children(
                switches
                    .into_iter()
                    .enumerate()
                    .map(|(i, (toggle, label))| {
                        self.control_button(
                            ("setting-toggle", i),
                            Choice::new(label, Control::Toggle(toggle))
                                .marked(toggle.checked(&prefs)),
                            cx,
                        )
                    }),
            )
            .child(section("列の表示・幅・順序"))
            .children(view.columns.iter().enumerate().map(|(i, settings)| {
                let column = settings.column;
                let width = settings.width;
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div().flex_1().child(
                            self.control_button(
                                ("visible-column", i),
                                Choice::new(column_label(column), Control::ColumnVisible(column))
                                    .marked(settings.visible)
                                    .if_enabled(column != Column::Name),
                                cx,
                            ),
                        ),
                    )
                    .child(
                        div()
                            .w(px(58.))
                            .text_color(color(Role::Muted))
                            .child(format!("{width} px")),
                    )
                    .children([
                        self.control_button(
                            ("narrow-column", i),
                            Choice::new("− 幅", Control::ColumnWidth(column, -24))
                                .if_enabled(width > 48),
                            cx,
                        ),
                        self.control_button(
                            ("widen-column", i),
                            Choice::new("＋ 幅", Control::ColumnWidth(column, 24))
                                .if_enabled(width < 2048),
                            cx,
                        ),
                        self.control_button(
                            ("raise-column", i),
                            Choice::new("↑ 上へ", Control::ColumnMove(column, -1))
                                .if_enabled(i > 0),
                            cx,
                        ),
                        self.control_button(
                            ("lower-column", i),
                            Choice::new("↓ 下へ", Control::ColumnMove(column, 1))
                                .if_enabled(i + 1 < view.columns.len()),
                            cx,
                        ),
                    ])
            }))
            .child(section("既定値と履歴"))
            .children([
                self.control_button(
                    "save-view-default",
                    Choice::new("現在の表示を既定にする", Control::SaveDefault),
                    cx,
                ),
                self.control_button(
                    "reset-current-view",
                    Choice::new("このフォルダーを既定の表示に戻す", Control::ResetFolder)
                        .if_enabled(self.current().path().is_some()),
                    cx,
                ),
                self.control_button(
                    "reset-folder-views",
                    Choice::new("全フォルダーを既定の表示に戻す", Control::ResetViews),
                    cx,
                ),
                self.control_button(
                    "clear-recents",
                    Choice::new("最近使った項目を消去", Control::ClearRecents)
                        .if_enabled(!prefs.recents.is_empty()),
                    cx,
                ),
            ]);
        deferred(
            div()
                .id("settings-backdrop")
                .track_focus(&self.settings_focus)
                .tab_group()
                .tab_index(0)
                .tab_stop(false)
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => this.set_settings(false, window, cx),
                        "tab" if event.keystroke.modifiers.shift => window.focus_prev(),
                        "tab" => window.focus_next(),
                        _ => return,
                    }
                    cx.stop_propagation();
                    window.prevent_default();
                }))
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .occlude()
                .bg(rgba(0x15323552))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w(px(580.))
                        .max_w_full()
                        .h_full()
                        .max_h(px(620.))
                        .border_1()
                        .border_color(color(Role::Border))
                        .bg(color(Role::Surface))
                        .rounded_lg()
                        .shadow_lg()
                        .text_color(color(Role::Ink))
                        .text_size(px(13.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .px_4()
                                .py_2()
                                .bg(color(Role::Panel))
                                .border_b_1()
                                .border_color(color(Role::Border))
                                .child(
                                    div()
                                        .text_size(px(18.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("設定"),
                                )
                                .child(self.control_button(
                                    "close-settings",
                                    Choice::new("閉じる", Control::Settings(false)),
                                    cx,
                                )),
                        )
                        .child(content),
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
        let Choice {
            title,
            control,
            marked,
            enabled,
            focused,
        } = choice;
        let highlighted = marked || focused;
        div()
            .id(id)
            .flex()
            .items_center()
            .gap_2()
            .min_h(px(26.))
            .px_2()
            .rounded_md()
            .text_color(color(if highlighted {
                Role::SelectionText
            } else if enabled {
                Role::Ink
            } else {
                Role::Muted
            }))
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
            .child(
                div()
                    .w(px(12.))
                    .text_color(color(Role::SelectionText))
                    .child(if marked { "✓" } else { "" }),
            )
            .child(title)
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
        self.dismiss_menu();
        match control {
            Control::Command(command) => self.dispatch(command, window, cx),
            Control::Show(options, at) => {
                self.popup = Some(Popup::new(PopupKind::Options(options, at)))
            }
            Control::Settings(show) => self.set_settings(show, window, cx),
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
            Control::OpenPath(path) => self.visit(path, cx),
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

fn section(title: &'static str) -> impl IntoElement {
    div()
        .mt_3()
        .mb_1()
        .px_2()
        .text_color(color(Role::Muted))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(title)
}
