use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use gpui::{
    AnyElement, Bounds, ClickEvent, ClipboardItem, Context, FontWeight, MouseButton,
    MouseDownEvent, Pixels, Point, RenderImage, SharedString, Window, anchored, deferred, div, img,
    point, prelude::*, px,
};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ClientToScreen,
};

use crate::{
    browser::RequestKey,
    explorer_integration,
    native_menu::{
        MenuAction, MenuPresentation, MenuRequest, MenuResult, MenuTarget, NativeOutcome,
        ThemedAction, ThemedContent, ThemedRowKind,
    },
    prefs::{
        AddressClick, Column, ContextMenuStyle, DisplayMode, GroupBy, Layout, NarrowMode,
        OpenClick, Preferences, Startup, context_layouts::MenuSurface,
    },
    shell,
    startup::Target,
    theme::{self, Role, ThemeChoice, color},
};

use super::{
    Command, Explorer, action_style,
    icons::{Icon, action_icon, icon},
    layout::{LabelTooltip, font_family},
    model::{Item, ItemId, Location},
    owner_hwnd, window_chrome,
};

#[path = "appearance.rs"]
mod appearance;
#[path = "cascade.rs"]
mod cascade;
#[path = "context_layout.rs"]
mod context_layout;
#[path = "menu_editor.rs"]
mod menu_editor;
#[path = "menu_shortcuts.rs"]
mod menu_shortcuts;
#[path = "menu_window.rs"]
mod menu_window;
#[path = "settings.rs"]
mod settings;

pub(super) use menu_editor::MenuEditor;
use settings::AppIconAction;
pub(super) use settings::SettingsPanel;

fn uses_altove_to_reveal() -> bool {
    matches!(
        explorer_integration::status(),
        Ok(explorer_integration::Status::Enabled)
    )
}

fn sidebar_menu_target(location: &Location) -> MenuTarget {
    match location {
        Location::Folder(path) => MenuTarget::Paths(vec![path.clone()]),
        Location::Shell { pidl, .. } => MenuTarget::Shell(vec![pidl.clone()]),
        Location::Home => MenuTarget::Root(shell::ShellRoot::Home),
        Location::ThisPc => MenuTarget::Root(shell::ShellRoot::ThisPc),
        Location::Network => MenuTarget::Root(shell::ShellRoot::Network),
        Location::RecycleBin => MenuTarget::Root(shell::ShellRoot::RecycleBin),
    }
}

#[derive(Clone)]
pub(super) struct MenuFallback {
    at: Point<Pixels>,
    key: RequestKey,
    query: u64,
    selected: std::collections::HashSet<ItemId>,
    confirmed: bool,
    themed: bool,
    extended: bool,
    windows_only: bool,
    surface: MenuSurface,
    sidebar: Option<Location>,
}

impl MenuFallback {
    fn accepts(&self, explorer: &Explorer) -> bool {
        let tab = explorer.current();
        if self.sidebar.is_some() {
            return tab.accepts(self.key);
        }
        tab.accepts_search(self.key, self.query)
            && tab.pending.is_none()
            && self.selected == tab.selected
    }
}

pub(super) struct Popup {
    kind: PopupKind,
    cascade: cascade::Cascade,
    windows: Option<ShellPopup>,
    started: Option<Instant>,
}

impl Popup {
    fn new(kind: PopupKind) -> Self {
        Self {
            kind,
            cascade: cascade::Cascade::new(),
            windows: None,
            started: None,
        }
    }
}

struct ShellPopup {
    token: u64,
    pending: bool,
    failed: bool,
    content: Option<ShellContent>,
    preview: Option<ShellContent>,
    navigation: cascade::ShellNavigation,
}

impl ShellPopup {
    fn new(token: Option<u64>) -> Self {
        Self {
            token: token.unwrap_or_default(),
            pending: token.is_some(),
            failed: token.is_none(),
            content: None,
            preview: None,
            navigation: cascade::ShellNavigation::default(),
        }
    }

    fn take_images(&mut self) -> impl Iterator<Item = Arc<RenderImage>> {
        self.content
            .take()
            .into_iter()
            .flat_map(|content| content.rows.into_iter().filter_map(|row| row.image))
    }
}

pub(super) struct ShellPreview {
    target: MenuFallback,
    captured_at: Instant,
    content: ShellContent,
}

impl ShellPreview {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(10);

    fn matches(&self, target: &MenuFallback, now: Instant) -> bool {
        now.saturating_duration_since(self.captured_at) < Self::MAX_AGE
            && self.target.key == target.key
            && self.target.query == target.query
            && self.target.selected == target.selected
            && self.target.windows_only == target.windows_only
            && self.target.extended == target.extended
            && self.target.surface == target.surface
    }
}

#[derive(Clone)]
struct ShellContent {
    branch: u64,
    request: u64,
    title: Option<String>,
    rows: Vec<ShellRow>,
    omitted: bool,
}

impl ShellContent {
    fn preview(&self) -> Self {
        let mut content = self.clone();
        content.branch = 0;
        content.request = 0;
        for row in &mut content.rows {
            row.enabled = false;
            row.image = None;
        }
        content
    }
}

#[derive(Clone)]
struct ShellRow {
    title: String,
    shortcut: Option<SharedString>,
    mnemonic: Option<usize>,
    kind: ThemedRowKind,
    enabled: bool,
    checked: bool,
    default_item: bool,
    equivalent: Option<MenuAction>,
    canonical: Option<String>,
    image: Option<Arc<RenderImage>>,
}

impl From<ThemedContent> for ShellContent {
    fn from(content: ThemedContent) -> Self {
        Self {
            branch: content.branch,
            request: content.request,
            title: content.title,
            omitted: content.omitted,
            rows: content
                .rows
                .into_iter()
                .map(|row| ShellRow {
                    title: row.title,
                    shortcut: row.shortcut.map(SharedString::from),
                    mnemonic: row.mnemonic,
                    kind: row.kind,
                    enabled: row.enabled,
                    checked: row.checked,
                    default_item: row.default_item,
                    equivalent: row.equivalent,
                    canonical: row.canonical,
                    image: row.bitmap.and_then(|bitmap| {
                        let pixels =
                            image::RgbaImage::from_raw(bitmap.width, bitmap.height, bitmap.bgra)?;
                        Some(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
                    }),
                })
                .collect(),
        }
    }
}

#[derive(Clone)]
enum ShellChoice {
    Label,
    Divider,
    Action {
        token: u64,
        action: ThemedAction,
        request: u64,
        image: Option<Arc<RenderImage>>,
        shortcut: Option<SharedString>,
        mnemonic: Option<usize>,
        default_item: bool,
    },
}

enum PopupKind {
    Context(MenuFallback),
    Options(Options, MenuAnchor),
    Tab(u64, Point<Pixels>),
}

impl PopupKind {
    fn anchor(&self) -> MenuAnchor {
        match self {
            Self::Context(fallback) => MenuAnchor::Pointer(fallback.at),
            Self::Options(_, anchor) => *anchor,
            Self::Tab(_, at) => MenuAnchor::Pointer(*at),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum MenuAnchor {
    Pointer(Point<Pixels>),
    Dropdown(Bounds<Pixels>),
}

impl MenuAnchor {
    fn on_screen(self, owner: isize, window: &Window) -> Option<menu_window::Anchor> {
        match self {
            Self::Pointer(at) => screen_position(owner, at, window).map(menu_window::Anchor::Root),
            Self::Dropdown(button) => {
                let start = screen_position(owner, button.origin, window)?;
                let end = screen_position(owner, button.bottom_right(), window)?;
                Some(menu_window::Anchor::Dropdown(RECT {
                    left: start.x,
                    top: start.y,
                    right: end.x,
                    bottom: end.y,
                }))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Options {
    View,
    Sort,
    Group,
    Columns,
}

#[derive(Clone, Copy)]
enum Toggle {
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

impl Explorer {
    pub(super) fn toggle_pane_preference(&mut self, command: Command, cx: &mut Context<Self>) {
        let toggle = match command {
            Command::ToggleNavigationPane => Toggle::Sidebar,
            Command::ToggleDetailsPane => Toggle::Details,
            Command::TogglePreviewPane => Toggle::Preview,
            _ => return,
        };
        self.toggle_preference(toggle, cx);
    }

    fn toggle_preference(&mut self, toggle: Toggle, cx: &mut Context<Self>) {
        self.change_preferences(
            |prefs| {
                let value = toggle.field(prefs);
                *value = !*value;
            },
            cx,
        );
    }
}

#[derive(Clone)]
enum Control {
    Command(Command),
    KeyboardShortcut(settings::ShortcutControl),
    ItemMode(settings::ItemModeRow, DisplayMode),
    FontSize { minimum: bool, delta: i8 },
    DetailsBorderOpacity { horizontal: bool, delta: i8 },
    ChooseFont,
    FontFamily(Option<String>),
    Narrow(NarrowMode),
    SmoothWheel,
    WindowsMenu,
    ShellChoice(ShellChoice),
    MenuPage(usize),
    ContextMenuStyle(ContextMenuStyle),
    Show(Options, MenuAnchor),
    Settings(bool),
    Theme(ThemeChoice),
    AppIcon(AppIconAction),
    EditCustomTheme(Option<u64>),
    SaveCustomTheme,
    CancelCustomTheme,
    RequestDeleteTheme(Option<u64>),
    ConfirmDeleteTheme(u64),
    OpenClick { directory: bool, mode: OpenClick },
    AddressClick(AddressClick),
    Startup(Startup),
    ExplorerIntegration(bool),
    Toggle(Toggle),
    Layout(Layout),
    Sort(Column),
    SortRelevance,
    Descending(bool),
    Group(GroupBy),
    GroupDescending(bool),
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
    CopyPath,
    PasteInto(PathBuf),
    QuickAccessAdd(PathBuf),
    QuickAccessRemove(u64),
    Restore,
    EmptyBin,
    CloseTab(u64),
    CloseOtherTabs(u64),
    DuplicateTab(u64),
    MoveTab(u64),
}

impl Control {
    fn equivalent_shell_action(&self) -> Option<MenuAction> {
        match self {
            Self::Command(Command::Copy) => Some(MenuAction::Copy),
            Self::Command(Command::Cut) => Some(MenuAction::Cut),
            Self::Command(Command::Paste) | Self::PasteInto(_) => Some(MenuAction::Paste),
            Self::Command(Command::Rename) => Some(MenuAction::Rename),
            Self::Command(Command::Properties) => Some(MenuAction::Properties),
            _ => None,
        }
    }

    fn menu_icon(&self) -> Option<Icon> {
        use super::Command as Cmd;

        Some(match self {
            Self::Command(Cmd::Refresh) => Icon::Refresh,
            Self::Command(Cmd::NewFolder) => Icon::FolderAdd,
            Self::Command(Cmd::Properties) => Icon::Info,
            Self::Command(Cmd::Activate) => Icon::FolderOpen,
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
            Self::SortRelevance => Icon::Search,
            Self::Descending(false) | Self::GroupDescending(false) => Icon::ArrowUp,
            Self::Descending(true) | Self::GroupDescending(true) => Icon::ArrowDown,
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
            Self::Toggle(Toggle::RightDragWindow) => Icon::Window,
            Self::OpenParent => Icon::ArrowUp,
            Self::Reveal(_) => Icon::OpenNew,
            Self::OpenTab(_) => Icon::Tab,
            Self::CopyPath => Icon::Link,
            Self::QuickAccessAdd(_) => Icon::FolderAdd,
            Self::QuickAccessRemove(_) => Icon::Remove,
            Self::Restore => Icon::Restore,
            Self::CloseTab(_) => Icon::Close,
            Self::CloseOtherTabs(_) => Icon::Tab,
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
    native_key: Option<String>,
    force_visible: bool,
    display_mode: Option<DisplayMode>,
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
            native_key: None,
            force_visible: false,
            display_mode: None,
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

    fn force_visible(mut self) -> Self {
        self.force_visible = true;
        self
    }

    fn action_highlight(&self) -> bool {
        self.enabled
            && match &self.control {
                Control::Command(command) => action_style::for_command(*command),
                Control::Settings(false)
                | Control::CancelCustomTheme
                | Control::RequestDeleteTheme(_)
                | Control::ConfirmDeleteTheme(_)
                | Control::ResetFolder
                | Control::ResetViews
                | Control::ClearRecents
                | Control::QuickAccessRemove(_)
                | Control::EmptyBin
                | Control::CloseTab(_)
                | Control::CloseOtherTabs(_) => true,
                Control::ShellChoice(ShellChoice::Action { .. }) => {
                    matches!(
                        self.native_key.as_deref(),
                        Some("delete" | "emptyrecyclebin")
                    )
                }
                _ => false,
            }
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
        self.cancel_menu_inventory();
        self.native.cancel();
        if !self.native_command_running() {
            self.active_menu = None;
        }
        self.discard_popup();
    }

    fn discard_popup(&mut self) {
        if let Some(mut popup) = self.popup.take() {
            self.assets.retire_images(popup.cascade.take_images());
            if let Some(mut windows) = popup.windows {
                self.assets.retire_images(windows.take_images());
            }
        }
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
        let style = self.settings.0.0.borrow().context_menu;
        let extended = position.is_some() && window.modifiers().shift;
        let classic = style == ContextMenuStyle::WindowsClassic || extended;
        let windows_only = style == ContextMenuStyle::WindowsThemed;
        let surface = if tab.location == Some(Location::RecycleBin) {
            MenuSurface::Recycle
        } else if tab.selected.is_empty() {
            MenuSurface::Background
        } else {
            MenuSurface::Selection
        };
        let fallback = MenuFallback {
            at,
            key: tab.key(),
            query: tab.query_generation,
            selected: tab.selected.clone(),
            confirmed: false,
            themed: !classic
                && matches!(
                    style,
                    ContextMenuStyle::AltoveWindows | ContextMenuStyle::WindowsThemed
                ),
            extended,
            windows_only,
            surface,
            sidebar: None,
        };
        if classic
            && self
                .show_windows_context(
                    &fallback,
                    MenuPresentation::Classic {
                        include_altove_items: style != ContextMenuStyle::WindowsThemed,
                    },
                    window,
                )
                .is_some()
        {
            cx.notify();
            return;
        }
        let mut popup = Popup::new(PopupKind::Context(fallback.clone()));
        popup.started = started;
        if fallback.themed {
            let token = self.show_windows_context(
                &fallback,
                MenuPresentation::Themed {
                    canonical_verbs: !fallback.windows_only,
                },
                window,
            );
            let mut windows = ShellPopup::new(token);
            if windows.pending {
                windows.preview = self
                    .shell_preview
                    .as_ref()
                    .filter(|preview| preview.matches(&fallback, Instant::now()))
                    .map(|preview| preview.content.clone());
            }
            popup.windows = Some(windows);
        } else if fallback.windows_only {
            popup.windows = Some(ShellPopup::new(None));
        }
        self.popup = Some(popup);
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
        let Some(mut popup) = self.popup.take() else {
            return;
        };
        if let PopupKind::Context(fallback) = &mut popup.kind
            && fallback.accepts(self)
        {
            if fallback.themed {
                self.dismiss_menu();
            }
            let mut classic = fallback.clone();
            classic.themed = false;
            classic.extended = true;
            if self
                .show_windows_context(
                    &classic,
                    MenuPresentation::Classic {
                        include_altove_items: false,
                    },
                    window,
                )
                .is_some()
            {
                if let Some(mut windows) = popup.windows.take() {
                    self.assets.retire_images(windows.take_images());
                }
                cx.notify();
                return;
            }
            if let Some(windows) = &mut popup.windows {
                windows.failed = true;
                windows.pending = false;
                self.assets.retire_images(windows.take_images());
            }
            self.assets.retire_images(popup.cascade.take_images());
        }
        self.popup = Some(popup);
        cx.notify();
    }

    fn show_windows_context(
        &mut self,
        fallback: &MenuFallback,
        presentation: MenuPresentation,
        window: &Window,
    ) -> Option<u64> {
        if self.operation.is_some()
            || self.native_command_running()
            || !self.has_windows_menu_target()
        {
            return None;
        }
        let owner = owner_hwnd(window);
        if owner == 0 {
            return None;
        }
        let POINT { x, y } = screen_position(owner, fallback.at, window)?;
        let target = match self.current().selected.iter().next() {
            None => {
                let path = self.current().path()?;
                MenuTarget::Background(path.to_path_buf())
            }
            Some(ItemId::File(_)) => MenuTarget::Paths(self.current().selected_paths()),
            Some(ItemId::Shell(_)) => MenuTarget::Shell(self.selected_shell()),
        };
        self.start_windows_menu(fallback, presentation, owner, POINT { x, y }, target)
    }

    fn start_windows_menu(
        &mut self,
        fallback: &MenuFallback,
        presentation: MenuPresentation,
        owner: isize,
        POINT { x, y }: POINT,
        target: MenuTarget,
    ) -> Option<u64> {
        let token = self.request_id();
        match self.native.show(MenuRequest {
            token,
            owner,
            x,
            y,
            target,
            presentation,
            extended: fallback.extended,
        }) {
            Ok(()) => {
                self.active_menu = Some((token, fallback.key, fallback.clone()));
                Some(token)
            }
            Err(error) => {
                self.status = Some(error);
                None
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
        if self.is_menu_inventory(event.token) {
            self.receive_menu_inventory(event.result, in_scope, cx);
            return;
        }
        match event.result {
            Ok(NativeOutcome::Themed(content)) => {
                if in_scope {
                    let remember = (content.request == 0 && content.ancestors.is_empty())
                        .then(|| fallback.clone());
                    self.update_windows_choices(event.token, content, cx);
                    if let Some(target) = remember
                        && let Some(windows) =
                            self.popup.as_mut().and_then(|popup| popup.windows.as_mut())
                        && windows.token == event.token
                    {
                        windows.preview = None;
                        self.shell_preview = windows.content.as_ref().map(|content| ShellPreview {
                            target,
                            captured_at: Instant::now(),
                            content: content.preview(),
                        });
                    }
                } else {
                    self.dismiss_menu();
                    cx.notify();
                }
                return;
            }
            Ok(NativeOutcome::ThemedIcons(icons)) => {
                if in_scope {
                    self.update_windows_icons(event.token, icons, cx);
                }
                return;
            }
            Ok(NativeOutcome::ThemedRejected { request, message }) => {
                if in_scope {
                    self.status = Some(message);
                    self.reject_windows_branch(event.token, request, cx);
                }
                return;
            }
            Ok(NativeOutcome::Selected) => {
                if !in_scope || self.operation.is_some() {
                    self.dismiss_menu();
                    return;
                }
                // Drop and hide the owned windows before waking the invoking Shell helper.
                if fallback.themed {
                    self.discard_popup();
                    cx.notify();
                }
                if self.native.confirm(event.token)
                    && let Some((_, _, fallback)) = &mut self.active_menu
                {
                    fallback.confirmed = true;
                }
                return;
            }
            _ => {}
        }
        let Some((_, _, fallback)) = self.active_menu.take() else {
            return;
        };
        match event.result {
            Ok(NativeOutcome::Dismissed) if in_scope && fallback.themed => {
                self.windows_menu_unavailable(event.token);
            }
            Ok(NativeOutcome::Dismissed | NativeOutcome::Selected) => {}
            Ok(NativeOutcome::Invoked) => {
                self.status = Some("Windows の操作を実行した".into());
                self.refresh_shell_views(&[], true, cx);
                if in_scope {
                    self.refresh_current(cx);
                }
            }
            Ok(NativeOutcome::Properties(items)) if in_scope => {
                self.submit(shell::Action::Properties(items), window, cx);
            }
            Ok(NativeOutcome::AppAction(action)) if in_scope && fallback.sidebar.is_some() => {
                if let Some(path) = fallback.sidebar.as_ref().and_then(Location::path) {
                    match action {
                        MenuAction::Copy | MenuAction::Cut => self.submit(
                            shell::Action::Clipboard {
                                paths: vec![path.to_path_buf()],
                                cut: action == MenuAction::Cut,
                            },
                            window,
                            cx,
                        ),
                        MenuAction::Paste => self.paste_into(path.to_path_buf(), window, cx),
                        _ => {}
                    }
                }
            }
            Ok(NativeOutcome::AppAction(action)) if in_scope => match action {
                MenuAction::View | MenuAction::Sort | MenuAction::Group => {
                    self.options_menu(action, MenuAnchor::Pointer(fallback.at), cx);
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
                MenuAction::Properties => unreachable!("properties carry the original menu target"),
                MenuAction::OpenParent => self.open_selection_parent(window, cx),
            },
            Ok(NativeOutcome::AppAction(_) | NativeOutcome::Properties(_)) => {
                self.status = Some("表示先が変わったため操作を取り消した".into());
            }
            Err(error) if fallback.confirmed => {
                self.status = Some(format!("Windows の操作が失敗 · {error}"));
                if in_scope {
                    self.refresh_current(cx);
                }
            }
            Err(error) if in_scope && fallback.themed => {
                self.status = Some(format!("Windows の項目を取得できない · {error}"));
                self.windows_menu_unavailable(event.token);
            }
            Err(error) if in_scope => {
                self.status = Some(format!("Windows のメニューを開けません · {error}"));
                if !fallback.windows_only {
                    self.popup = Some(Popup::new(PopupKind::Context(fallback)));
                }
            }
            Err(_) => {}
            Ok(
                NativeOutcome::Themed(_)
                | NativeOutcome::ThemedIcons(_)
                | NativeOutcome::ThemedRejected { .. },
            ) => unreachable!(),
        }
        cx.notify();
    }

    fn windows_menu_unavailable(&mut self, token: u64) {
        if let Some(popup) = &mut self.popup
            && let Some(windows) = &mut popup.windows
            && windows.token == token
        {
            windows.failed = true;
            windows.pending = false;
            windows.preview = None;
            self.assets.retire_images(windows.take_images());
            self.assets.retire_images(popup.cascade.take_images());
            popup.cascade.root.focused = None;
            popup.cascade.root.page = 0;
        }
    }

    pub(super) fn options_menu(
        &mut self,
        action: MenuAction,
        anchor: MenuAnchor,
        cx: &mut Context<Self>,
    ) {
        let options = match action {
            MenuAction::View => Options::View,
            MenuAction::Sort => Options::Sort,
            MenuAction::Group => Options::Group,
            _ => return,
        };
        self.open_options_menu(options, anchor, cx);
    }

    pub(super) fn column_menu(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        if self.current().pending.is_none() {
            self.open_options_menu(Options::Columns, MenuAnchor::Pointer(at), cx);
        }
    }

    fn open_options_menu(&mut self, options: Options, anchor: MenuAnchor, cx: &mut Context<Self>) {
        self.dismiss_menu();
        self.popup = Some(Popup::new(PopupKind::Options(options, anchor)));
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
        if self.modal_settings || self.operation.is_some() || self.native_command_running() {
            return;
        }
        self.dismiss_menu();
        let owner = owner_hwnd(window);
        if owner == 0 {
            return;
        }
        let Some(position) = screen_position(owner, at, window) else {
            return;
        };
        window.focus(&self.list_focus);
        let target = sidebar_menu_target(&location);
        let tab = self.current();
        let fallback = MenuFallback {
            at,
            key: tab.key(),
            query: tab.query_generation,
            selected: Default::default(),
            confirmed: false,
            themed: false,
            extended: window.modifiers().shift,
            windows_only: true,
            surface: MenuSurface::Selection,
            sidebar: Some(location),
        };
        self.start_windows_menu(
            &fallback,
            MenuPresentation::Sidebar,
            owner,
            position,
            target,
        );
        cx.notify();
    }

    fn quick_access_choice(&self, path: &Path, shortcut_id: Option<u64>) -> Choice {
        if let Some(id) = shortcut_id.or_else(|| self.quick_access_id(path)) {
            Choice::new("クイックアクセスから削除", Control::QuickAccessRemove(id))
        } else {
            Choice::new(
                "クイックアクセスに追加",
                Control::QuickAccessAdd(path.to_path_buf()),
            )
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
            let anchor = MenuAnchor::Pointer(fallback.at);
            choices.extend([
                Choice::new("表示", Show(Options::View, anchor)),
                Choice::new("並べ替え", Show(Options::Sort, anchor)),
                Choice::new("グループ化", Show(Options::Group, anchor)),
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
                choices.push(Choice::new("新しいタブで開く", OpenTab(location)));
            }
            if let Some(path) = item.and_then(Item::path) {
                if path.parent().is_some() {
                    choices.push(Choice::new("親フォルダーを開く", OpenParent));
                    let label = if uses_altove_to_reveal() {
                        "フォルダーに表示"
                    } else {
                        "エクスプローラーで表示"
                    };
                    choices.push(Choice::new(label, Reveal(path.to_path_buf())).if_enabled(!busy));
                }
                if item.is_some_and(Item::directory) {
                    choices.push(self.quick_access_choice(path, None));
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
        if fallback.themed && self.has_windows_menu_target() {
            choices.push(
                Choice::new("Windows の元のメニュー", Control::WindowsMenu)
                    .if_enabled(!busy && !self.native_command_running()),
            );
        }
        choices
    }

    fn option_choices(&self, options: Options, anchor: MenuAnchor) -> Vec<Choice> {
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
                    Choice::new("列の設定", Show(Options::Columns, anchor)),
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
            Options::Sort => {
                let order = self.item_sort();
                let relevance = self
                    .current()
                    .is_searching()
                    .then(|| Choice::new("一致度", Control::SortRelevance).marked(order.is_none()));
                relevance
                    .into_iter()
                    .chain(COLUMNS.into_iter().map(|column| {
                        Choice::new(column_label(column), Sort(column))
                            .marked(order.is_some_and(|(active, _)| active == column))
                    }))
                    .chain([
                        Choice::new("昇順", Descending(false))
                            .marked(order.is_some_and(|(_, descending)| !descending)),
                        Choice::new("降順", Descending(true))
                            .marked(order.is_some_and(|(_, descending)| descending)),
                    ])
                    .collect()
            }
            Options::Group => GROUPS
                .into_iter()
                .map(|(group, text)| Choice::new(text, Group(group)).marked(group == view.group))
                .chain([
                    Choice::new("昇順", Control::GroupDescending(false))
                        .marked(!view.group_descending)
                        .if_enabled(view.group != GroupBy::None),
                    Choice::new("降順", Control::GroupDescending(true))
                        .marked(view.group_descending)
                        .if_enabled(view.group != GroupBy::None),
                ])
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

    fn popup_choices(&self, popup: &Popup) -> (MenuAnchor, Vec<Choice>) {
        let anchor = popup.kind.anchor();
        let mut choices = match &popup.kind {
            PopupKind::Context(fallback) => {
                if fallback.accepts(self) {
                    self.layout_context_choices(fallback, popup.windows.as_ref())
                } else {
                    Vec::new()
                }
            }
            PopupKind::Options(options, _) => self.option_choices(*options, anchor),
            PopupKind::Tab(view, _) => {
                let mut choices = vec![
                    Choice::new("タブを閉じる", Control::CloseTab(*view)),
                    Choice::new("他のタブを閉じる", Control::CloseOtherTabs(*view))
                        .if_enabled(self.tabs.len() > 1),
                    Self::popup_divider(),
                    Choice::new("タブを複製", Control::DuplicateTab(*view)),
                    Choice::new("別ウィンドウに移動", Control::MoveTab(*view))
                        .if_enabled(self.can_transfer_tabs()),
                ];
                if let Some(path) = self
                    .find_tab(*view)
                    .and_then(|index| self.tabs[index].folder_for_operation())
                {
                    choices.push(Self::popup_divider());
                    choices.push(self.quick_access_choice(path, None));
                }
                choices
            }
        };
        choices.retain(|choice| self.choice_mode(choice) != DisplayMode::Hidden);
        (anchor, choices)
    }

    fn append_windows_choices(
        choices: &mut Vec<Choice>,
        windows: &ShellPopup,
        explicit_shell_keys: &[&str],
        grouped: bool,
    ) {
        let equivalents: Vec<_> = choices
            .iter()
            .filter(|choice| choice.enabled)
            .filter_map(|choice| choice.control.equivalent_shell_action())
            .collect();
        let preview = windows
            .preview
            .as_ref()
            .filter(|_| windows.pending && !windows.failed);
        if grouped {
            choices.push(Self::popup_divider());
            if preview.is_none() {
                choices.push(
                    Choice::new("Windows の操作", Control::ShellChoice(ShellChoice::Label))
                        .if_enabled(false),
                );
            }
        }
        let message = if windows.failed {
            Some("Windows の項目を読み込めない")
        } else if preview.is_some() {
            Some("Windows の項目を確認中…")
        } else if windows.pending {
            Some("Windows の項目を読み込み中…")
        } else {
            None
        };
        if let Some(message) = message {
            choices.push(
                Choice::new(message, Control::ShellChoice(ShellChoice::Label)).if_enabled(false),
            );
        }
        let Some(content) = windows.content.as_ref().or(preview) else {
            return;
        };
        let token = if windows.content.is_some() {
            windows.token
        } else {
            0
        };
        Self::append_shell_rows(choices, content, token, &equivalents, explicit_shell_keys);
    }

    fn append_shell_rows(
        choices: &mut Vec<Choice>,
        content: &ShellContent,
        token: u64,
        equivalents: &[MenuAction],
        explicit_shell_keys: &[&str],
    ) {
        let branch = content.branch;
        let first_row = choices.len();
        for row in &content.rows {
            if row
                .equivalent
                .is_some_and(|action| equivalents.contains(&action))
                && !row
                    .canonical
                    .as_deref()
                    .is_some_and(|key| explicit_shell_keys.contains(&key))
            {
                continue;
            }
            let action = match row.kind {
                ThemedRowKind::Submenu(position) => ThemedAction::Open {
                    branch,
                    position,
                    request: 0,
                },
                ThemedRowKind::Command(position) => ThemedAction::Invoke { branch, position },
                ThemedRowKind::Separator => {
                    if choices.len() != first_row
                        && !choices.last().is_some_and(Self::is_shell_divider)
                    {
                        choices.push(
                            Choice::new("", Control::ShellChoice(ShellChoice::Divider))
                                .if_enabled(false),
                        );
                    }
                    continue;
                }
            };
            let mut choice = Choice::new(
                row.title.clone(),
                Control::ShellChoice(ShellChoice::Action {
                    token,
                    action,
                    request: content.request,
                    image: row.image.clone(),
                    shortcut: row.shortcut.clone(),
                    mnemonic: row.mnemonic,
                    default_item: row.default_item,
                }),
            )
            .marked(row.checked)
            .if_enabled(row.enabled);
            if content.title.is_none() {
                choice.native_key.clone_from(&row.canonical);
            }
            choices.push(choice);
        }
        if choices.len() > first_row && choices.last().is_some_and(Self::is_shell_divider) {
            choices.pop();
        }
        if choices.len() == first_row {
            choices.push(
                Choice::new(
                    "表示できる Windows の項目はありません",
                    Control::ShellChoice(ShellChoice::Label),
                )
                .if_enabled(false),
            );
        }
    }

    fn is_shell_divider(choice: &Choice) -> bool {
        matches!(choice.control, Control::ShellChoice(ShellChoice::Divider))
    }

    pub(super) fn handle_popup_key(
        &mut self,
        key: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(popup) = &self.popup else {
            return false;
        };
        let Some(key) = menu_shortcuts::popup_navigation_key(key) else {
            return false;
        };
        match key {
            "right" => {
                self.activate_popup_selection(true, window, cx);
                true
            }
            "left" => {
                if let Some(parent) = popup
                    .cascade
                    .active
                    .checked_sub(1)
                    .or_else(|| popup.cascade.children.len().checked_sub(1))
                {
                    self.close_submenus(parent, cx);
                }
                true
            }
            "escape" => self.handle_popup_command(Command::ClearSelection, window, cx),
            "enter" => self.handle_popup_command(Command::Activate, window, cx),
            "up" => self.handle_popup_command(Command::Up, window, cx),
            "down" => self.handle_popup_command(Command::Down, window, cx),
            "home" => self.handle_popup_command(Command::First, window, cx),
            "end" => self.handle_popup_command(Command::Last, window, cx),
            _ => false,
        }
    }

    fn activate_popup_selection(
        &mut self,
        submenu_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = &self.popup else { return };
        let depth = popup.cascade.active;
        let choices = self.cascade_choices(popup, depth);
        let selected = popup
            .cascade
            .pane(depth)
            .focused
            .and_then(|index| choices.get(index));
        if let Some(choice) = selected.or_else(|| choices.iter().find(|choice| choice.enabled))
            && choice.enabled
            && (!submenu_only || cascade::Target::for_control(&choice.control).is_some())
        {
            self.activate_cascade_choice(depth, choice.control.clone(), true, window, cx);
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
            Command::ClearSelection => {
                if let Some(parent) = popup.cascade.children.len().checked_sub(1) {
                    self.close_submenus(parent, cx);
                } else {
                    self.dismiss_menu();
                }
            }
            Command::Activate => self.activate_popup_selection(false, window, cx),
            Command::Up | Command::Down | Command::First | Command::Last => {
                let depth = popup.cascade.active;
                let pane = popup.cascade.pane(depth);
                let choices = self.cascade_choices(popup, depth);
                let enabled: Vec<_> = choices
                    .iter()
                    .enumerate()
                    .filter_map(|(index, choice)| choice.enabled.then_some(index))
                    .collect();
                let position = pane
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
                self.close_submenus(depth, cx);
                self.popup.as_mut().unwrap().cascade.pane_mut(depth).focused = next.copied();
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    pub(super) fn render_popup(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(popup) = self.popup.as_ref() else {
            return div().absolute().into_any_element();
        };
        let (anchor, choices) = self.popup_choices(popup);
        if choices.is_empty() {
            return div().absolute().into_any_element();
        }
        let (font, family) = {
            let prefs = self.settings.0.0.borrow();
            (
                f32::from(prefs.appearance.text_size) - 1.,
                font_family(&prefs.appearance).to_owned(),
            )
        };
        let owner = owner_hwnd(window);
        let pane = &popup.cascade.root;
        if owner != 0
            && let Some(screen_anchor) = anchor.on_screen(owner, window)
            && pane.host.show(
                pane.id,
                window,
                screen_anchor,
                choices
                    .iter()
                    .enumerate()
                    .map(|(index, choice)| {
                        self.popup_window_entry(choice, pane.focused == Some(index))
                    })
                    .collect(),
                menu_window::ShowOptions {
                    family: family.clone().into(),
                    font,
                    page: pane.page,
                    focused: pane.focused,
                    timing: popup.started.map(|started| {
                        let windows = popup.windows.as_ref().and_then(|windows| {
                            if windows.content.is_some() {
                                Some(menu_window::WindowsPaint::Live)
                            } else if windows.pending && windows.preview.is_some() {
                                Some(menu_window::WindowsPaint::Preview)
                            } else {
                                None
                            }
                        });
                        (started, windows)
                    }),
                },
                cx,
            )
        {
            let mut parent_pane = pane;
            let mut parent_rows = choices;
            for child in &popup.cascade.children {
                let Some(anchor) = parent_rows
                    .iter()
                    .position(|choice| {
                        cascade::Target::for_control(&choice.control) == Some(child.target)
                    })
                    .and_then(|row| parent_pane.host.row_bounds(row))
                else {
                    break;
                };
                parent_rows = self.child_choices(popup, child);
                let pane = &child.pane;
                if !pane.host.show(
                    pane.id,
                    window,
                    menu_window::Anchor::Cascade(anchor),
                    parent_rows
                        .iter()
                        .enumerate()
                        .map(|(i, choice)| self.popup_window_entry(choice, pane.focused == Some(i)))
                        .collect(),
                    menu_window::ShowOptions {
                        family: family.clone().into(),
                        font,
                        page: pane.page,
                        focused: pane.focused,
                        timing: None,
                    },
                    cx,
                ) {
                    break;
                }
                parent_pane = pane;
            }
            return div()
                .id("popup-dismiss-area")
                .absolute()
                .inset_0()
                .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                    this.dismiss_menu();
                    cx.notify();
                }))
                .into_any_element();
        }
        let depth = popup.cascade.active;
        let focused = popup.cascade.pane(depth).focused;
        let choices = if depth == 0 {
            choices
        } else {
            self.cascade_choices(popup, depth)
        };
        let menu = div()
            .id("action-menu")
            .occlude()
            .w(px(232.))
            .when(matches!(anchor, MenuAnchor::Dropdown(_)), |menu| {
                let viewport = window.viewport_size();
                menu.max_w(viewport.width)
                    .max_h(viewport.height)
                    .overflow_y_scroll()
            })
            .flex()
            .flex_col()
            .gap(px(2.))
            .p_1()
            .rounded_lg()
            .shadow_lg()
            .bg(color(Role::Surface))
            .text_color(color(Role::Ink))
            .border_1()
            .border_color(color(Role::Border))
            .font_family(family)
            .text_size(px(font))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.dismiss_menu();
                cx.notify();
            }))
            .children(choices.into_iter().enumerate().map(|(index, mut choice)| {
                choice.focused = focused == Some(index);
                self.control_button(("menu-option", index), choice, cx)
            }));
        let menu = match anchor {
            MenuAnchor::Pointer(at) => anchored().position(at).child(menu).into_any_element(),
            MenuAnchor::Dropdown(button) => menu_window::DropdownOverlay {
                button,
                menu: menu.into_any_element(),
            }
            .into_any_element(),
        };
        deferred(div().absolute().top_0().left_0().size_full().child(menu)).into_any_element()
    }

    fn popup_window_entry(&self, choice: &Choice, focused: bool) -> menu_window::Entry {
        use menu_window::{ActionItem, Entry, EntryKind};
        let mode = self.choice_mode(choice);
        let red = choice.action_highlight();
        let mut title = choice.title.clone();
        let kind = match &choice.control {
            Control::ShellChoice(ShellChoice::Divider) => EntryKind::Separator,
            Control::ShellChoice(ShellChoice::Label) => EntryKind::Label,
            Control::ShellChoice(ShellChoice::Action {
                action,
                image,
                shortcut,
                mnemonic,
                default_item,
                ..
            }) => EntryKind::Action(Box::new(ActionItem {
                control: choice.control.clone(),
                icon: None,
                bitmap: image.clone().filter(|_| mode.icons()),
                reserve_icon: true,
                show_title: mode.label() || image.is_none(),
                check: choice.marked,
                shortcut: shortcut.clone(),
                mnemonic: *mnemonic,
                trailing: match action {
                    ThemedAction::Open { .. } => Some(Icon::ChevronRight),
                    ThemedAction::Back { .. } => Some(Icon::ArrowLeft),
                    ThemedAction::Invoke { .. } => None,
                },
                bold: *default_item,
                enabled: choice.enabled,
                focused,
                red,
            })),
            control => {
                let (glyph, check) = choice.glyphs(true);
                let (caption, mnemonic, shortcut) = menu_shortcuts::local_caption(
                    title,
                    control,
                    &self.settings.0.0.borrow().keyboard_shortcuts,
                );
                title = caption;
                EntryKind::Action(Box::new(ActionItem {
                    control: control.clone(),
                    icon: glyph.filter(|_| mode.icons()),
                    bitmap: None,
                    reserve_icon: false,
                    show_title: mode.label() || glyph.is_none(),
                    check,
                    shortcut,
                    mnemonic,
                    trailing: matches!(control, Control::Show(..)).then_some(Icon::ChevronRight),
                    bold: false,
                    enabled: choice.enabled,
                    focused,
                    red,
                }))
            }
        };
        Entry { title, kind }
    }

    fn control_button(
        &self,
        id: impl Into<gpui::ElementId>,
        choice: Choice,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = id.into();
        if matches!(&choice.control, Control::ShellChoice(_)) {
            return Self::windows_control_button(id, choice, cx);
        }
        let mode = if self.modal_settings {
            DisplayMode::Both
        } else {
            self.choice_mode(&choice)
        };
        let (leading, check_at_end) = choice.glyphs(!self.modal_settings);
        let red = choice.action_highlight();
        let Choice {
            title,
            control,
            swatches,
            marked,
            enabled,
            focused,
            ..
        } = choice;
        let item_mode = match &control {
            Control::ItemMode(item, mode) => Some((item.clone(), *mode)),
            _ => None,
        };
        let (title, mnemonic, shortcut) = if !self.modal_settings && self.popup.is_some() {
            menu_shortcuts::local_caption(
                title,
                &control,
                &self.settings.0.0.borrow().keyboard_shortcuts,
            )
        } else {
            (title, None, None)
        };
        let handles_mouse_press = item_mode.is_some();
        let highlighted = marked || focused;
        let submenu = matches!(control, Control::Show(..));
        let (highlight_fill, highlight_ink) = if red {
            theme::action_highlight()
        } else {
            (color(Role::Selected), color(Role::SelectionText))
        };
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
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .min_h(px(if self.modal_settings { 26. } else { 24. }))
            .px_2()
            .rounded_md()
            .text_color(if highlighted {
                highlight_ink
            } else {
                foreground
            })
            .when(highlighted, |row| row.bg(highlight_fill))
            .when(enabled, |row| {
                row.cursor_pointer()
                    .when(self.modal_settings, |row| row.tab_index(0))
                    .when(red, action_style::highlight)
                    .when(self.modal_settings && !red, |row| {
                        row.focus(|row| {
                            row.bg(color(Role::Selected))
                                .text_color(color(Role::SelectionText))
                        })
                    })
                    .when(!red, |row| {
                        row.hover(move |row| {
                            row.bg(color(if highlighted {
                                Role::Selected
                            } else {
                                Role::Hover
                            }))
                        })
                    })
                    .when_some(item_mode, |row, (item, mode)| {
                        row.on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                this.begin_item_mode_paint(&item, mode, event.modifiers.shift, cx);
                                cx.stop_propagation();
                            }),
                        )
                    })
                    .on_click(cx.listener(move |this, event, window, cx| {
                        if !handles_mouse_press || matches!(event, ClickEvent::Keyboard(_)) {
                            cx.stop_propagation();
                            this.use_control(control.clone(), window, cx);
                        }
                    }))
            })
            .when(
                mode.icons() && (leading.is_some() || self.modal_settings),
                |row| {
                    row.child(
                        div()
                            .w(px(16.))
                            .flex_shrink_0()
                            .when_some(leading, |row, glyph| {
                                if red {
                                    row.child(action_icon(glyph, px(16.)))
                                } else {
                                    row.child(icon(glyph, px(16.), foreground))
                                }
                            }),
                    )
                },
            )
            .when(mode.label() || leading.is_none(), |row| {
                row.child(
                    div()
                        .min_w_0()
                        .when(
                            submenu || check_at_end || swatches.is_some() || shortcut.is_some(),
                            |label| label.flex_1(),
                        )
                        .child(menu_window::menu_caption(title.clone(), mnemonic)),
                )
            })
            .when(mode == DisplayMode::IconOnly && leading.is_some(), |row| {
                row.tooltip(move |_, app| app.new(|_| LabelTooltip(title.clone())).into())
            })
            .when_some(shortcut, |row, shortcut| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .when(!red, |text| text.text_color(color(Role::Muted)))
                        .child(shortcut),
                )
            })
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
            .into_any_element()
    }

    fn windows_control_button(
        id: gpui::ElementId,
        choice: Choice,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mode = choice.display_mode.unwrap_or(DisplayMode::Both);
        let red = choice.action_highlight();
        let Choice {
            title,
            control,
            marked,
            enabled,
            focused,
            ..
        } = choice;
        let click = control.clone();
        let Control::ShellChoice(shell) = control else {
            unreachable!()
        };
        let (action, image, shortcut, mnemonic, default_item) = match shell {
            ShellChoice::Divider => {
                return div()
                    .id(id)
                    .py_1()
                    .px_2()
                    .child(div().w_full().h(px(1.)).bg(color(Role::Border)))
                    .into_any_element();
            }
            ShellChoice::Label => {
                return div()
                    .id(id)
                    .px_2()
                    .py_1()
                    .text_color(color(Role::Muted))
                    .child(title)
                    .into_any_element();
            }
            ShellChoice::Action {
                action,
                image,
                shortcut,
                mnemonic,
                default_item,
                ..
            } => (action, image, shortcut, mnemonic, default_item),
        };
        let glyph = match action {
            ThemedAction::Open { .. } => Some(Icon::ChevronRight),
            ThemedAction::Back { .. } => Some(Icon::ArrowLeft),
            ThemedAction::Invoke { .. } => None,
        };
        let show_title = mode.label() || image.is_none();
        let (highlight_fill, highlight_ink) = if red {
            theme::action_highlight()
        } else {
            (color(Role::Selected), color(Role::SelectionText))
        };
        let foreground = color(if focused {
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
            .text_color(if focused { highlight_ink } else { foreground })
            .when(focused, |row| row.bg(highlight_fill))
            .when(enabled, |row| {
                row.cursor_pointer()
                    .when(red, action_style::highlight)
                    .when(!red, |row| {
                        row.hover(move |row| {
                            row.bg(color(if focused { Role::Selected } else { Role::Hover }))
                        })
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.use_control(click.clone(), window, cx);
                    }))
            })
            .child(div().size(px(16.)).flex_shrink_0().when_some(
                image.filter(|_| mode.icons()),
                |slot, image| {
                    slot.child(
                        img(image)
                            .size(px(16.))
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(default_item, |label| {
                        label.font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(show_title, |label| {
                        label.child(menu_window::menu_caption(title, mnemonic))
                    }),
            )
            .when_some(shortcut, |row, key| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .when(!red, |text| text.text_color(color(Role::Muted)))
                        .child(key),
                )
            })
            .when(marked, |row| {
                row.child(icon(Icon::Check, px(16.), foreground))
            })
            .when_some(glyph, |row, glyph| {
                row.child(icon(glyph, px(16.), foreground))
            })
            .into_any_element()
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
        if !matches!(
            control,
            Control::WindowsMenu
                | Control::ShellChoice(_)
                | Control::MenuPage(_)
                | Control::ColumnVisible(_)
        ) {
            self.dismiss_menu();
        }
        match control {
            Control::Command(command) => self.dispatch(command, window, cx),
            Control::KeyboardShortcut(action) => self.use_shortcut_control(action, window, cx),
            Control::ItemMode(item, mode) => self.select_item_mode(&item, mode, false, cx),
            Control::FontSize { minimum, delta } => self.change_preferences(
                |prefs| {
                    let style = &mut prefs.appearance;
                    let size = if minimum {
                        &mut style.min_text_size
                    } else {
                        &mut style.text_size
                    };
                    *size = size.saturating_add_signed(delta);
                    style.normalize_font();
                },
                cx,
            ),
            Control::DetailsBorderOpacity { horizontal, delta } => self.change_preferences(
                |prefs| {
                    let appearance = &mut prefs.appearance;
                    let opacity = if horizontal {
                        &mut appearance.details_horizontal_border_opacity
                    } else {
                        &mut appearance.details_vertical_border_opacity
                    };
                    *opacity = opacity.saturating_add_signed(delta).min(100);
                },
                cx,
            ),
            Control::ChooseFont => self.toggle_font_picker(cx),
            Control::FontFamily(family) => {
                self.close_font_picker();
                self.change_preferences(|prefs| prefs.appearance.font_family = family, cx);
            }
            Control::Narrow(mode) => {
                self.change_preferences(|prefs| prefs.appearance.narrow = mode, cx)
            }
            Control::SmoothWheel => self.change_preferences(
                |prefs| prefs.appearance.smooth_wheel = !prefs.appearance.smooth_wheel,
                cx,
            ),
            Control::WindowsMenu => self.open_windows_context(window, cx),
            Control::ShellChoice(ShellChoice::Action {
                token,
                action,
                request,
                ..
            }) => {
                if !self.shell_action_is_current(token, action.branch(), request) {
                    return;
                }
                if let ThemedAction::Open {
                    branch, position, ..
                } = action
                {
                    let depth = self.popup.as_ref().map_or(0, |popup| popup.cascade.active);
                    self.open_submenu(
                        depth,
                        cascade::Target::Shell { branch, position },
                        false,
                        cx,
                    );
                } else {
                    self.activate_windows_choice(token, action, request);
                }
            }
            Control::ShellChoice(_) => {}
            Control::MenuPage(page) => {
                if let Some(popup) = &mut self.popup {
                    let pane = popup.cascade.pane_mut(popup.cascade.active);
                    pane.page = page;
                    pane.focused = None;
                }
            }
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
            Control::AppIcon(action) => self.use_app_icon_action(action, cx),
            Control::EditCustomTheme(id) => self.edit_custom_theme(id, window, cx),
            Control::SaveCustomTheme => self.save_custom_theme(window, cx),
            Control::CancelCustomTheme => self.cancel_custom_theme(window, cx),
            Control::RequestDeleteTheme(id) => self.request_delete_theme(id, cx),
            Control::ConfirmDeleteTheme(id) => self.confirm_delete_theme(id, cx),
            Control::OpenClick { directory, mode } => {
                if self.settings.0.0.borrow().open_click(directory) != mode {
                    self.change_preferences(|prefs| prefs.set_open_click(directory, mode), cx);
                }
            }
            Control::AddressClick(mode) => {
                if self.settings.0.0.borrow().address_click != mode {
                    self.change_preferences(|prefs| prefs.address_click = mode, cx);
                }
            }
            Control::Startup(startup) => {
                self.change_preferences(|prefs| prefs.startup = startup, cx)
            }
            Control::ExplorerIntegration(enabled) => self.set_explorer_integration(enabled, cx),
            Control::Toggle(toggle) => self.toggle_preference(toggle, cx),
            Control::Layout(layout) => self.apply_view(|view| view.layout = layout, cx),
            Control::Sort(column) => {
                let descending = self.item_sort().is_some_and(|(_, descending)| descending);
                self.set_item_sort(Some((column, descending)), cx);
            }
            Control::SortRelevance => self.set_item_sort(None, cx),
            Control::Descending(descending) => {
                let column = self.item_sort().map_or(Column::Name, |(column, _)| column);
                self.set_item_sort(Some((column, descending)), cx);
            }
            Control::Group(group) => self.apply_view(|view| view.group = group, cx),
            Control::GroupDescending(descending) => {
                self.apply_view(|view| view.group_descending = descending, cx)
            }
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
            Control::ColumnWidth(column, delta) => {
                let measured = self.details_columns.measured_width(column);
                self.apply_view(
                    |view| {
                        if let Some(prefs) =
                            view.columns.iter_mut().find(|prefs| prefs.column == column)
                        {
                            let width = if prefs.automatic {
                                measured.unwrap_or(prefs.width)
                            } else {
                                prefs.width
                            };
                            prefs.set_manual_width(width.saturating_add_signed(delta));
                        }
                    },
                    cx,
                )
            }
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
            Control::Reveal(path) => {
                if uses_altove_to_reveal() {
                    if let Err(error) = super::open_startup_window(
                        Target::Select(path),
                        self.home.clone(),
                        self.settings.clone(),
                        window_chrome::new_window_bounds(window, None),
                        cx,
                    ) {
                        self.status = Some(format!("フォルダーを表示できません · {error}"));
                        cx.notify();
                    }
                } else {
                    self.submit(shell::Action::Reveal(path), window, cx);
                }
            }
            Control::OpenTab(location) => self.add_tab(location, window, cx),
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
            Control::QuickAccessAdd(path) => self.add_quick_access(&path, cx),
            Control::QuickAccessRemove(id) => self.remove_navigation_item(id, cx),
            Control::Restore => self.restore(window, cx),
            Control::EmptyBin => self.submit(shell::Action::EmptyRecycleBin, window, cx),
            Control::CloseTab(view) => {
                if let Some(index) = self.find_tab(view) {
                    self.close_tab(index, window, cx);
                }
            }
            Control::CloseOtherTabs(view) => self.close_other_tabs(view, window, cx),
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
    use super::*;

    #[test]
    fn action_highlight_is_semantic_and_excludes_disabled_controls() {
        let command = |command| Choice::new("操作", Control::Command(command));
        assert!(command(Command::Delete).action_highlight());
        assert!(command(Command::DisconnectNetworkDrive).action_highlight());
        assert!(Choice::new("閉じる", Control::Settings(false)).action_highlight());
        assert!(Choice::new("解除", Control::QuickAccessRemove(3)).action_highlight());
        assert!(
            !command(Command::Delete)
                .if_enabled(false)
                .action_highlight()
        );
        assert!(!command(Command::Copy).action_highlight());
        assert!(!Choice::new("設定", Control::Settings(true)).action_highlight());
        assert!(
            !Choice::new("縮小", Control::ColumnWidth(Column::Name, -24))
                .leading(Icon::Remove)
                .action_highlight()
        );
    }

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

    #[test]
    fn combined_menu_only_suppresses_equivalent_visible_enabled_altove_actions() {
        let mut choices = vec![
            Choice::new("アプリのコピー", Control::Command(Command::Copy)),
            Choice::new("アプリの切り取り", Control::Command(Command::Cut)).if_enabled(false),
        ];
        let native = |title: &str, position, equivalent| ShellRow {
            title: title.to_owned(),
            shortcut: None,
            mnemonic: None,
            kind: ThemedRowKind::Command(position),
            enabled: true,
            checked: false,
            default_item: false,
            equivalent: Some(equivalent),
            canonical: None,
            image: None,
        };
        let popup = ShellPopup {
            token: 3,
            pending: false,
            failed: false,
            preview: None,
            navigation: cascade::ShellNavigation::default(),
            content: Some(ShellContent {
                branch: 2,
                request: 0,
                title: None,
                omitted: false,
                rows: vec![
                    native("Windows のコピー", 0, MenuAction::Copy),
                    native("Windows の切り取り", 1, MenuAction::Cut),
                ],
            }),
        };
        Explorer::append_windows_choices(&mut choices, &popup, &[], true);
        assert!(
            choices
                .iter()
                .any(|choice| choice.title.as_ref() == "Windows の操作")
        );
        assert!(
            !choices
                .iter()
                .any(|choice| choice.title.as_ref() == "Windows のコピー")
        );
        assert!(choices.iter().any(|choice| matches!(
            choice.control,
            Control::ShellChoice(ShellChoice::Action {
                token: 3,
                action: ThemedAction::Invoke {
                    branch: 2,
                    position: 1
                },
                ..
            })
        ) && choice.enabled));
        let mut windows_only = Vec::new();
        Explorer::append_windows_choices(&mut windows_only, &popup, &[], false);
        assert_eq!(
            windows_only
                .iter()
                .map(|choice| choice.title.as_ref())
                .collect::<Vec<_>>(),
            ["Windows のコピー", "Windows の切り取り"]
        );
    }

    #[test]
    fn shell_preview_only_displays_disabled_rows_for_the_same_fresh_target() {
        let target = MenuFallback {
            at: point(px(12.), px(26.)),
            key: RequestKey {
                view: 4,
                generation: 8,
            },
            query: 3,
            selected: Default::default(),
            confirmed: false,
            themed: true,
            extended: false,
            windows_only: true,
            surface: MenuSurface::Background,
            sidebar: None,
        };
        let live = ShellContent {
            branch: 7,
            request: 2,
            title: None,
            omitted: false,
            rows: vec![ShellRow {
                title: "Properties".into(),
                shortcut: None,
                mnemonic: None,
                kind: ThemedRowKind::Command(0),
                enabled: true,
                checked: false,
                default_item: false,
                equivalent: None,
                canonical: None,
                image: None,
            }],
        };
        let now = Instant::now();
        let cached = ShellPreview {
            target: target.clone(),
            captured_at: now,
            content: live.preview(),
        };
        let mut next = target;
        next.at = point(px(80.), px(15.));
        assert!(cached.matches(
            &next,
            now + ShellPreview::MAX_AGE - std::time::Duration::from_millis(1)
        ));
        assert!(!cached.matches(&next, now + ShellPreview::MAX_AGE));
        next.key.generation += 1;
        assert!(!cached.matches(&next, now));

        let mut windows = ShellPopup::new(Some(4));
        windows.preview = Some(cached.content);
        let mut choices = Vec::new();
        Explorer::append_windows_choices(&mut choices, &windows, &[], false);
        assert_eq!(choices[0].title.as_ref(), "Windows の項目を確認中…");
        assert!(choices.iter().any(|choice| !choice.enabled
            && matches!(
                choice.control,
                Control::ShellChoice(ShellChoice::Action {
                    token: 0,
                    action: ThemedAction::Invoke { branch: 0, .. },
                    ..
                })
            )));
        assert!(live.rows[0].enabled);
    }
}
