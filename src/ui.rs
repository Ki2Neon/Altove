mod controls;
pub(crate) mod icons;
mod model;
mod scrolling;
mod tab_drop;
mod tree;
mod views;
mod window_chrome;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    Action, AnyWindowHandle, App, AppContext, Bounds, Context, Entity, FocusHandle, KeyBinding,
    PathPromptOptions, ScrollHandle, ScrollStrategy, TitlebarOptions, UniformListScrollHandle,
    Window, WindowBounds, WindowHandle, WindowOptions, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
    browser::{self, Browser, Entry, ListingOptions, RequestKey},
    input::{Input, InputEvent},
    native_menu::{self, NativeMenu},
    prefs::{Preferences, PrefsStore, Startup, StoredPath, ViewPrefs},
    presentation::{self, KnownFolder, Presentation, ShellRow},
    search::{self, Search},
    shell::{self, Shell},
};
use controls::{MenuFallback, Popup, SettingsPanel};
use model::{Item, ItemId, Items, Location};
use tree::FolderTree;
use views::{AssetCache, Panes};

const TAB_LIMIT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Command {
    Back,
    Forward,
    Parent,
    Refresh,
    ChooseFolder,
    FocusAddress,
    FocusSearch,
    NewTab,
    NewWindow,
    CloseTab,
    NextTab,
    PreviousTab,
    Activate,
    Down,
    Up,
    ExtendDown,
    ExtendUp,
    First,
    Last,
    SelectAll,
    ClearSelection,
    NewFolder,
    Rename,
    Copy,
    Cut,
    Paste,
    Delete,
    DeletePermanently,
    ContextMenu,
    Properties,
    OpenParent,
    Restore,
    EmptyRecycleBin,
    MapNetworkDrive,
    DisconnectNetworkDrive,
}

#[derive(Action, Clone, Debug, PartialEq)]
#[action(no_json)]
struct Shortcut(Command);

pub fn bind_keys(app: &mut App) {
    use Command::*;
    let all = Some("Altove");
    let rows = Some("AltoveRows");
    app.bind_keys([
        KeyBinding::new("alt-left", Shortcut(Back), all),
        KeyBinding::new("alt-right", Shortcut(Forward), all),
        KeyBinding::new("alt-up", Shortcut(Parent), all),
        KeyBinding::new("f5", Shortcut(Refresh), all),
        KeyBinding::new("ctrl-o", Shortcut(ChooseFolder), all),
        KeyBinding::new("ctrl-l", Shortcut(FocusAddress), all),
        KeyBinding::new("alt-d", Shortcut(FocusAddress), all),
        KeyBinding::new("ctrl-f", Shortcut(FocusSearch), all),
        KeyBinding::new("ctrl-e", Shortcut(FocusSearch), all),
        KeyBinding::new("ctrl-t", Shortcut(NewTab), all),
        KeyBinding::new("ctrl-n", Shortcut(NewWindow), all),
        KeyBinding::new("ctrl-w", Shortcut(CloseTab), all),
        KeyBinding::new("ctrl-tab", Shortcut(NextTab), all),
        KeyBinding::new("ctrl-shift-tab", Shortcut(PreviousTab), all),
        KeyBinding::new("ctrl-shift-n", Shortcut(NewFolder), rows),
        KeyBinding::new("enter", Shortcut(Activate), rows),
        KeyBinding::new("up", Shortcut(Up), rows),
        KeyBinding::new("down", Shortcut(Down), rows),
        KeyBinding::new("shift-up", Shortcut(ExtendUp), rows),
        KeyBinding::new("shift-down", Shortcut(ExtendDown), rows),
        KeyBinding::new("home", Shortcut(First), rows),
        KeyBinding::new("end", Shortcut(Last), rows),
        KeyBinding::new("ctrl-a", Shortcut(SelectAll), rows),
        KeyBinding::new("escape", Shortcut(ClearSelection), rows),
        KeyBinding::new("f2", Shortcut(Rename), rows),
        KeyBinding::new("ctrl-c", Shortcut(Copy), rows),
        KeyBinding::new("ctrl-x", Shortcut(Cut), rows),
        KeyBinding::new("ctrl-v", Shortcut(Paste), rows),
        KeyBinding::new("delete", Shortcut(Delete), rows),
        KeyBinding::new("shift-delete", Shortcut(DeletePermanently), rows),
        KeyBinding::new("shift-f10", Shortcut(ContextMenu), rows),
        KeyBinding::new("alt-enter", Shortcut(Properties), rows),
    ]);
}

#[derive(Clone)]
struct Settings(Rc<(RefCell<Preferences>, PrefsStore)>);

impl Settings {
    fn change(&self, patch: impl FnOnce(&mut Preferences)) {
        let mut prefs = self.0.0.borrow_mut();
        patch(&mut prefs);
        self.0.1.save(&prefs);
    }
}

pub fn start(initial: Option<PathBuf>, home: PathBuf, app: &mut App) -> gpui::Result<()> {
    let (prefs, store) = PrefsStore::open();
    let fallback_to_home = initial.is_none() && prefs.startup == Startup::Last;
    let location = initial
        .map(Location::Folder)
        .unwrap_or_else(|| match prefs.startup {
            Startup::Home => Location::Home,
            Startup::ThisPc => Location::ThisPc,
            Startup::Last => prefs
                .last_folder
                .as_ref()
                .map(|path| Location::Folder(path.path()))
                .unwrap_or(Location::Home),
        });
    let handle = open_window(
        location,
        home,
        Settings(Rc::new((RefCell::new(prefs), store))),
        None,
        app,
    )?;
    if fallback_to_home {
        let _ = handle.update(app, |this, _, _| this.fallback_to_home = true);
    }
    app.activate(true);
    Ok(())
}

fn open_window(
    location: Location,
    home: PathBuf,
    settings: Settings,
    adopted: Option<Tab>,
    app: &mut App,
) -> gpui::Result<WindowHandle<Explorer>> {
    let bounds = Bounds::centered(None, size(px(1160.), px(740.)), app);
    let title = location.label().to_string_lossy().into_owned();
    app.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(720.), px(420.))),
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                appears_transparent: true,
                ..Default::default()
            }),
            ..Default::default()
        },
        move |window, app| {
            window_chrome::install(window, settings.clone());
            app.new(|cx| Explorer::new(location, home, settings, adopted, window, cx))
        },
    )
}

#[derive(Clone, Copy)]
enum Navigation {
    Visit,
    History(usize),
    Refresh,
}

#[derive(Clone)]
struct Pending {
    location: Location,
    navigation: Navigation,
    preview: Option<Arc<[Entry]>>,
    started: Instant,
    changed: bool,
}

#[derive(Clone)]
struct Tab {
    id: u64,
    generation: u64,
    pending: Option<Pending>,
    location: Option<Location>,
    history: Vec<Location>,
    position: usize,
    entries: Arc<[Entry]>,
    virtual_entries: Arc<[ShellRow]>,
    query: String,
    query_generation: u64,
    search_started: Option<Instant>,
    results: Arc<[Entry]>,
    recursive: bool,
    selected: HashSet<ItemId>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    scroll: UniformListScrollHandle,
    horizontal_scroll: ScrollHandle,
    scroll_wheel: scrolling::WheelState,
    warning: Option<String>,
}

impl Tab {
    fn new(id: u64) -> Self {
        Self {
            id,
            generation: 0,
            pending: None,
            location: None,
            history: Vec::new(),
            position: 0,
            entries: Arc::from([]),
            virtual_entries: Arc::from([]),
            query: String::new(),
            query_generation: 0,
            search_started: None,
            results: Arc::from([]),
            recursive: false,
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            scroll: UniformListScrollHandle::new(),
            horizontal_scroll: ScrollHandle::default(),
            scroll_wheel: scrolling::WheelState::default(),
            warning: None,
        }
    }

    fn key(&self) -> RequestKey {
        RequestKey {
            view: self.id,
            generation: self.generation,
        }
    }

    fn snapshot(&self) -> Self {
        let mut tab = self.clone();
        let offset = self.scroll.0.borrow().base_handle.offset();
        tab.scroll = UniformListScrollHandle::new();
        tab.scroll.0.borrow().base_handle.set_offset(offset);
        tab.horizontal_scroll = ScrollHandle::default();
        tab.horizontal_scroll
            .set_offset(self.horizontal_scroll.offset());
        tab.scroll_wheel = scrolling::WheelState::default();
        tab.pending = None;
        tab
    }

    fn accepts(&self, key: RequestKey) -> bool {
        self.key() == key
    }

    fn accepts_search(&self, key: RequestKey, query_generation: u64) -> bool {
        self.accepts(key) && self.query_generation == query_generation
    }

    fn displayed(&self) -> Items<'_> {
        if let Some(preview) = self
            .pending
            .as_ref()
            .and_then(|pending| pending.preview.as_deref())
        {
            Items::Files(preview)
        } else if self.path().is_none() {
            Items::Shell(&self.virtual_entries)
        } else if !self.query.trim().is_empty() {
            Items::Files(&self.results)
        } else {
            Items::Files(&self.entries)
        }
    }

    fn path(&self) -> Option<&Path> {
        self.location.as_ref().and_then(Location::path)
    }

    fn destination(&self) -> Option<&Location> {
        self.pending
            .as_ref()
            .map(|pending| &pending.location)
            .or(self.location.as_ref())
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
    }

    fn select(&mut self, row: usize, extend: bool, toggle: bool, range: Option<Vec<usize>>) {
        let Some(entry) = self.displayed().get(row) else {
            return;
        };
        if extend {
            let anchor = self.anchor.unwrap_or(row).min(self.displayed().len() - 1);
            let items = self.displayed();
            let selection: HashSet<_> = if let Some(indices) = range {
                indices
                    .into_iter()
                    .filter_map(|index| items.get(index).map(Item::id))
                    .collect()
            } else {
                (row.min(anchor)..=row.max(anchor))
                    .filter_map(|index| items.get(index).map(Item::id))
                    .collect()
            };
            if toggle {
                self.selected.extend(selection);
            } else {
                self.selected = selection;
            }
            self.anchor = Some(anchor);
        } else {
            let id = entry.id();
            if toggle {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
            } else {
                self.selected.clear();
                self.selected.insert(id);
            }
            self.anchor = Some(row);
        }
        self.cursor = Some(row);
    }

    fn selected_entry(&self) -> Option<Item<'_>> {
        if self.pending.is_some() || self.selected.len() != 1 {
            return None;
        }
        self.cursor
            .and_then(|row| self.displayed().get(row))
            .filter(|entry| self.selected.contains(&entry.id()))
            .or_else(|| {
                self.displayed()
                    .iter()
                    .find(|entry| self.selected.contains(&entry.id()))
            })
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        if self.pending.is_some() {
            return Vec::new();
        }
        self.selected
            .iter()
            .filter_map(|item| match item {
                ItemId::File(path) => Some(path.clone()),
                ItemId::Shell(_) => None,
            })
            .collect()
    }

    fn folder_for_operation(&self) -> Option<&Path> {
        if self.pending.is_some() {
            return None;
        }
        self.path()
    }
}

enum NameEdit {
    NewFolder(PathBuf),
    Rename(PathBuf),
}

#[derive(Clone, Copy)]
struct TabDrag {
    window: AnyWindowHandle,
    tab: u64,
}

pub struct Explorer {
    tabs: Vec<Tab>,
    tab_strip: ScrollHandle,
    sidebar_scroll: ScrollHandle,
    active: usize,
    next_view: u64,
    home: PathBuf,
    settings: Settings,
    address: Entity<Input>,
    query: Entity<Input>,
    name: Entity<Input>,
    editor: Option<NameEdit>,
    list_focus: FocusHandle,
    settings_panel: SettingsPanel,
    browser: Browser,
    search: Search,
    shell: Shell,
    presentation: Presentation,
    native: NativeMenu,
    known_folders: Vec<KnownFolder>,
    shell_lists: HashMap<u64, RequestKey>,
    assets: AssetCache,
    panes: Panes,
    tree: FolderTree,
    popup: Option<Popup>,
    active_menu: Option<(u64, RequestKey, MenuFallback)>,
    collapsed: HashSet<String>,
    address_edit: bool,
    modal_settings: bool,
    caption: String,
    next_request: u64,
    status: Option<String>,
    operation: Option<u64>,
    operation_refreshes_places: bool,
    recent_open: Option<(u64, PathBuf)>,
    next_operation: u64,
    perf: bool,
    fallback_to_home: bool,
}

impl Explorer {
    fn new(
        initial: Location,
        home: PathBuf,
        settings: Settings,
        adopted: Option<Tab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (browser, browse_events) = browser::start();
        let (search, search_events) = search::start();
        let (shell, shell_events) = shell::start();
        let (presentation, presentation_events) = presentation::start();
        let (native, native_events) = native_menu::start();
        let (tree, tree_events) = FolderTree::new();
        let address = cx.new(|cx| Input::new("フォルダーのパス", cx));
        let query = cx.new(|cx| Input::new("フォルダー内を検索", cx));
        let name = cx.new(|cx| Input::new("名前", cx));
        let settings_panel = SettingsPanel::new(window, cx);

        cx.subscribe_in(&address, window, Self::address_event)
            .detach();
        cx.subscribe_in(&query, window, Self::query_event).detach();
        cx.subscribe_in(&name, window, Self::name_event).detach();
        Self::receive(browse_events, Self::browse_event, window, cx);
        Self::receive(search_events, Self::search_event, window, cx);
        Self::receive(shell_events, Self::shell_event, window, cx);
        Self::receive(presentation_events, Self::presentation_event, window, cx);
        Self::receive(native_events, Self::menu_event, window, cx);
        Self::receive(tree_events, Self::tree_event, window, cx);
        let _ = presentation.try_send(presentation::Request::KnownFolders);
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |_, app| {
            view.update(app, |this, cx| this.can_close(cx))
                .unwrap_or(true)
        });
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();

        let mut tab = adopted.unwrap_or_else(|| Tab::new(1));
        tab.id = 1;
        tab.pending = None;
        let mut explorer = Self {
            tabs: vec![tab],
            tab_strip: ScrollHandle::new(),
            sidebar_scroll: ScrollHandle::default(),
            active: 0,
            next_view: 2,
            home,
            settings,
            address,
            query,
            name,
            editor: None,
            list_focus: cx.focus_handle(),
            settings_panel,
            browser,
            search,
            shell,
            presentation,
            native,
            known_folders: Vec::new(),
            shell_lists: HashMap::new(),
            assets: AssetCache::default(),
            panes: Panes::default(),
            tree,
            popup: None,
            active_menu: None,
            collapsed: HashSet::new(),
            address_edit: false,
            modal_settings: false,
            caption: String::new(),
            next_request: 1,
            status: None,
            operation: None,
            operation_refreshes_places: false,
            recent_open: None,
            next_operation: 1,
            perf: std::env::var_os("ALTOVE_PERF").is_some(),
            fallback_to_home: false,
        };
        window.focus(&explorer.list_focus);
        let direction = if explorer.current().location.is_some() {
            Navigation::Refresh
        } else {
            Navigation::Visit
        };
        explorer.navigate_to(0, initial, direction, cx);
        explorer.sync_address(cx);
        explorer.sync_query(cx);
        explorer
    }

    fn receive<T: 'static>(
        rx: flume::Receiver<T>,
        apply: fn(&mut Self, T, &mut Window, &mut Context<Self>),
        window: &Window,
        cx: &Context<Self>,
    ) {
        cx.spawn_in(window, async move |view, cx| {
            while let Ok(first) = rx.recv_async().await {
                let result = view.update_in(cx, |this, window, cx| {
                    let start = Instant::now();
                    apply(this, first, window, cx);
                    for _ in 1..8 {
                        if start.elapsed() >= Duration::from_millis(2) {
                            break;
                        }
                        let Ok(event) = rx.try_recv() else { break };
                        apply(this, event, window, cx);
                    }
                });
                if result.is_err() {
                    break;
                }
                if !rx.is_empty() {
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                }
            }
        })
        .detach();
    }

    fn current(&self) -> &Tab {
        &self.tabs[self.active]
    }
    fn current_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    fn find_tab(&self, view: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == view)
    }

    fn sync_address(&self, cx: &mut Context<Self>) {
        let text = self
            .current()
            .destination()
            .map(Location::address)
            .unwrap_or_default();
        self.address.update(cx, |input, cx| input.set(text, cx));
    }

    fn sync_query(&self, cx: &mut Context<Self>) {
        let text = self.current().query.clone();
        self.query.update(cx, |input, cx| input.set(text, cx));
    }

    fn sync_caption(&mut self, window: &mut Window) {
        let label = self
            .current()
            .destination()
            .map(Location::label)
            .unwrap_or_default()
            .to_string_lossy();
        if label != self.caption {
            self.caption = label.into_owned();
            window.set_window_title(&self.caption);
        }
    }

    fn request_id(&mut self) -> u64 {
        let token = self.next_request;
        self.next_request += 1;
        token
    }

    fn view(&self, tab: &Tab) -> ViewPrefs {
        let prefs = self.settings.0.0.borrow();
        tab.path()
            .map_or(&prefs.default_view, |path| prefs.view(path))
            .clone()
    }

    fn listing_options(&self, path: &Path) -> ListingOptions {
        let prefs = self.settings.0.0.borrow();
        let view = prefs.view(path);
        ListingOptions {
            sort: view.sort,
            descending: view.descending,
            show_hidden: prefs.show_hidden,
            show_system: prefs.show_system,
        }
    }

    fn navigate_to(
        &mut self,
        index: usize,
        location: Location,
        navigation: Navigation,
        cx: &mut Context<Self>,
    ) {
        let view = self.tabs[index].id;
        self.search.cancel(view);
        self.shell_lists.retain(|token, key| {
            if key.view == view {
                self.presentation.cancel(*token);
                false
            } else {
                true
            }
        });
        if index == self.active {
            self.dismiss_menu();
            self.popup = None;
        }
        let tab = &mut self.tabs[index];
        tab.generation += 1;
        tab.search_started = None;
        tab.warning = None;
        tab.pending = Some(Pending {
            location: location.clone(),
            navigation,
            preview: None,
            started: Instant::now(),
            changed: false,
        });
        let key = tab.key();
        if let Some(path) = location.path() {
            self.browser
                .request_ordered(key, path.to_path_buf(), self.listing_options(path));
        } else if let Some(place) = location.place() {
            let token = self.request_id();
            match self
                .presentation
                .try_send(presentation::Request::List { token, place })
            {
                Ok(()) => {
                    self.shell_lists.insert(token, key);
                }
                Err(message) => self.failed_listing(index, message, cx),
            }
        } else {
            let entries = self.home_items();
            self.finish_listing(index, location, Arc::from([]), entries, None, cx);
        }
        cx.notify();
    }

    fn home_items(&self) -> Arc<[ShellRow]> {
        let prefs = self.settings.0.0.borrow();
        let mut seen = HashSet::new();
        let pins = prefs.pins.iter().map(|path| (path, true));
        let recent = prefs
            .recents
            .iter()
            .filter(|_| prefs.show_recents)
            .map(|path| (path, false));
        pins.chain(recent)
            .filter_map(|(path, directory)| {
                let path = path.path();
                if !seen.insert(path.clone()) {
                    return None;
                }
                let name = path.file_name().unwrap_or(path.as_os_str()).to_os_string();
                Some(ShellRow {
                    pidl: Vec::new(),
                    path: Some(path),
                    name,
                    directory,
                    size: None,
                    modified: None,
                    original: None,
                })
            })
            .collect::<Vec<_>>()
            .into()
    }

    fn visit_location(&mut self, location: Location, cx: &mut Context<Self>) {
        self.status = None;
        self.editor = None;
        self.address_edit = false;
        self.navigate_to(self.active, location, Navigation::Visit, cx);
        self.sync_address(cx);
    }

    fn visit(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.visit_location(Location::Folder(path), cx);
    }

    fn refresh(&mut self, index: usize, path: PathBuf, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[index];
        if let Some(pending) = &mut tab.pending {
            if pending.location.path() == Some(&path) {
                pending.changed = true;
            }
        } else if tab.path() == Some(&path) {
            self.navigate_to(index, Location::Folder(path), Navigation::Refresh, cx);
        }
    }

    fn refresh_current(&mut self, cx: &mut Context<Self>) {
        if let Some(location) = self.current().destination().cloned() {
            if let Location::Folder(path) = location {
                self.refresh(self.active, path, cx);
            } else {
                self.navigate_to(self.active, location, Navigation::Refresh, cx);
            }
        }
    }

    fn browse_event(&mut self, event: browser::Event, _: &mut Window, cx: &mut Context<Self>) {
        if let browser::Event::Changed { view, path } = event {
            if let Some(index) = self.find_tab(view) {
                self.refresh(index, path, cx);
            }
            return;
        }
        let key = match &event {
            browser::Event::Preview { key, .. }
            | browser::Event::Finished { key, .. }
            | browser::Event::FolderSizes { key, .. }
            | browser::Event::Failed { key, .. } => *key,
            browser::Event::Changed { .. } => unreachable!(),
        };
        let Some(index) = self.find_tab(key.view) else {
            return;
        };
        if !self.tabs[index].accepts(key) {
            return;
        }
        match event {
            browser::Event::FolderSizes { path, entries, .. } => {
                self.update_folder_sizes(index, &path, entries, cx);
            }
            _ if self.tabs[index].pending.is_none() => {}
            browser::Event::Preview { path, entries, .. } => {
                if let Some(pending) = &mut self.tabs[index].pending
                    && pending.location.path() == Some(&path)
                    && !matches!(pending.navigation, Navigation::Refresh)
                {
                    if self.perf {
                        perf_sample("browse_preview", pending.started, entries.len());
                    }
                    pending.preview = Some(entries);
                }
                cx.notify();
            }
            browser::Event::Finished {
                path,
                entries,
                warning,
                ..
            } => {
                self.finish_listing(
                    index,
                    Location::Folder(path),
                    entries,
                    Arc::from([]),
                    warning,
                    cx,
                );
            }
            browser::Event::Failed { path, message, .. } => {
                self.failed_listing(
                    index,
                    format!("{} を開けません · {message}", path.display()),
                    cx,
                );
            }
            browser::Event::Changed { .. } => unreachable!(),
        }
    }

    fn update_folder_sizes(
        &mut self,
        index: usize,
        path: &Path,
        entries: Arc<[Entry]>,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[index];
        if tab.pending.is_some() || tab.path() != Some(path) {
            return;
        }
        let searching = !tab.query.trim().is_empty();
        if !searching {
            let new_index = |row: Option<usize>| {
                let old = tab.entries.get(row?)?;
                entries.iter().position(|entry| entry.path == old.path)
            };
            tab.cursor = new_index(tab.cursor);
            tab.anchor = new_index(tab.anchor);
        }
        tab.entries = entries;
        if index == self.active {
            if searching && !tab.recursive {
                self.schedule_search(cx);
            } else {
                cx.notify();
            }
        }
    }

    fn finish_listing(
        &mut self,
        index: usize,
        location: Location,
        entries: Arc<[Entry]>,
        virtual_entries: Arc<[ShellRow]>,
        warning: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[index];
        let Some(pending) = tab.pending.take() else {
            return;
        };
        let moved = tab.location.as_ref() != Some(&location);
        let old_cursor = tab
            .cursor
            .and_then(|row| tab.displayed().get(row))
            .map(Item::id);
        if self.perf && location.path().is_some() {
            perf_sample("browse_sorted", pending.started, entries.len());
        }
        match pending.navigation {
            Navigation::Visit if moved => {
                tab.history.truncate(tab.position + 1);
                tab.history.push(location.clone());
                tab.position = tab.history.len() - 1;
            }
            Navigation::History(position) => tab.position = position,
            _ => {}
        }
        if moved {
            tab.clear_selection();
            tab.scroll = UniformListScrollHandle::new();
            tab.horizontal_scroll = ScrollHandle::default();
            tab.scroll_wheel = scrolling::WheelState::default();
            tab.query.clear();
            tab.results = Arc::from([]);
        }
        tab.location = Some(location.clone());
        tab.entries = entries;
        tab.virtual_entries = virtual_entries;
        tab.warning = warning;
        if !moved && tab.query.trim().is_empty() {
            let items = if location.path().is_some() {
                Items::Files(&tab.entries)
            } else {
                Items::Shell(&tab.virtual_entries)
            };
            let mut cursor = None;
            let mut selected = HashSet::with_capacity(tab.selected.len());
            if old_cursor.is_some() || !tab.selected.is_empty() {
                for (index, item) in items.iter().enumerate() {
                    let id = item.id();
                    if old_cursor.as_ref() == Some(&id) {
                        cursor = Some(index);
                    }
                    if tab.selected.remove(&id) {
                        selected.insert(id);
                    }
                }
            }
            tab.cursor = cursor;
            tab.anchor = cursor;
            tab.selected = selected;
        }
        let view = tab.id;
        if let Some(path) = location.path() {
            self.browser.watch(view, path.to_path_buf());
            if moved && index == self.active {
                self.settings
                    .change(|prefs| prefs.last_folder = Some(StoredPath::from_path(path)));
            }
        } else if moved {
            self.browser.close(view);
        }
        if index == self.active {
            self.fallback_to_home = false;
            self.sync_tree();
            self.reset_selection_panes(cx);
            if !matches!(pending.navigation, Navigation::Refresh) {
                self.sync_address(cx);
                self.sync_query(cx);
            }
            self.schedule_search(cx);
        }
        if pending.changed {
            self.navigate_to(index, location, Navigation::Refresh, cx);
        }
        cx.notify();
    }

    fn failed_listing(&mut self, index: usize, message: String, cx: &mut Context<Self>) {
        if index == self.active && self.fallback_to_home && self.current().location.is_none() {
            self.fallback_to_home = false;
            self.navigate_to(index, Location::Home, Navigation::Visit, cx);
            self.status = Some(message);
            return;
        }
        let tab = &mut self.tabs[index];
        tab.pending = None;
        tab.warning = Some(message);
        if index == self.active {
            self.sync_address(cx);
            self.schedule_search(cx);
        }
        cx.notify();
    }

    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        let options = self.current().path().map(|path| self.listing_options(path));
        let tab = &mut self.tabs[self.active];
        tab.query_generation += 1;
        tab.search_started = None;
        if tab.pending.is_none()
            && !tab.query.trim().is_empty()
            && let Some(path) = tab.path()
        {
            let root = path.to_path_buf();
            tab.search_started = Some(Instant::now());
            if tab.recursive
                && let Some(options) = options
            {
                self.search.request_recursive_filtered(
                    tab.key(),
                    tab.query_generation,
                    tab.query.clone(),
                    root,
                    options,
                );
            } else {
                self.search.request(
                    tab.key(),
                    tab.query_generation,
                    tab.query.clone(),
                    tab.entries.clone(),
                );
            }
        } else {
            self.search.cancel(tab.id);
        }
        cx.notify();
    }

    fn search_event(&mut self, event: search::Event, _: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.find_tab(event.key.view) else {
            return;
        };
        let tab = &mut self.tabs[index];
        if !tab.accepts_search(event.key, event.query_generation) {
            return;
        }
        let cursor_path = tab
            .cursor
            .and_then(|row| tab.results.get(row))
            .map(|entry| &entry.path);
        tab.cursor =
            cursor_path.and_then(|path| event.entries.iter().position(|entry| &entry.path == path));
        tab.anchor = tab.cursor;
        tab.selected.retain(|id| matches!(id, ItemId::File(path) if event.entries.iter().any(|entry| &entry.path == path)));
        tab.results = event.entries;
        if event.warning.is_some() {
            tab.warning = event.warning;
        }
        if let Some(started) = tab.search_started.take()
            && self.perf
        {
            perf_sample("search_results", started, tab.results.len());
        }
        if index == self.active {
            self.reset_selection_panes(cx);
        }
        cx.notify();
    }

    fn presentation_event(
        &mut self,
        event: presentation::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            presentation::Event::List { token, result } => {
                let Some(key) = self.shell_lists.remove(&token) else {
                    return;
                };
                let Some(index) = self.find_tab(key.view) else {
                    return;
                };
                if !self.tabs[index].accepts(key) {
                    return;
                }
                let Some(location) = self.tabs[index]
                    .pending
                    .as_ref()
                    .map(|pending| pending.location.clone())
                else {
                    return;
                };
                match result {
                    Ok(items) => {
                        self.finish_listing(index, location, Arc::from([]), items.into(), None, cx)
                    }
                    Err(message) => self.failed_listing(index, message, cx),
                }
            }
            presentation::Event::KnownFolders { result } => {
                if let Ok(folders) = result {
                    self.known_folders = folders;
                }
                cx.notify();
            }
            event => self.presentation_asset(event, window, cx),
        }
    }

    fn shell_event(&mut self, event: shell::Outcome, _: &mut Window, cx: &mut Context<Self>) {
        let mut refresh_places = false;
        if self.operation == Some(event.key) {
            self.operation = None;
            refresh_places = std::mem::take(&mut self.operation_refreshes_places)
                && matches!(
                    event.status,
                    shell::Status::Success | shell::Status::Partial
                );
            self.status = Some(event.message);
        }
        if self
            .recent_open
            .as_ref()
            .is_some_and(|(key, _)| *key == event.key)
            && let Some((_, path)) = self.recent_open.take()
            && event.status == shell::Status::Success
        {
            self.change_preferences(|prefs| prefs.remember(&path), cx);
        }
        self.refresh_shell_views(
            &event.changed,
            refresh_places || !event.changed.is_empty(),
            cx,
        );
        cx.notify();
    }

    fn refresh_shell_views(
        &mut self,
        changed: &[PathBuf],
        virtual_places: bool,
        cx: &mut Context<Self>,
    ) {
        if changed.is_empty() && !virtual_places {
            return;
        }
        self.reload_shell_views(changed, virtual_places, cx);
        let origin = cx.entity_id();
        let changed = changed.to_vec();
        cx.defer(move |app| {
            for handle in app.windows() {
                if let Some(handle) = handle.downcast::<Self>() {
                    let _ = handle.update(app, |this, _, cx| {
                        if cx.entity_id() != origin {
                            this.reload_shell_views(&changed, virtual_places, cx);
                        }
                    });
                }
            }
        });
    }

    fn reload_shell_views(
        &mut self,
        changed: &[PathBuf],
        virtual_places: bool,
        cx: &mut Context<Self>,
    ) {
        let locations: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| {
                let location = tab.destination()?;
                let affected = match location {
                    Location::Folder(path) => changed.contains(path),
                    Location::ThisPc | Location::Network | Location::RecycleBin => virtual_places,
                    _ => false,
                };
                affected.then(|| (index, location.clone()))
            })
            .collect();
        for (index, location) in locations {
            if let Location::Folder(path) = location {
                self.refresh(index, path, cx);
            } else if let Some(pending) = &mut self.tabs[index].pending {
                pending.changed = true;
            } else {
                self.navigate_to(index, location, Navigation::Refresh, cx);
            }
        }
    }

    fn submit(&mut self, action: shell::Action, window: &Window, cx: &mut Context<Self>) {
        if self.operation.is_some() || self.native_command_running() {
            self.status = Some("実行中の操作が完了してから再試行してください".into());
            cx.notify();
            return;
        }
        let owner = owner_hwnd(window);
        let recent = match &action {
            shell::Action::Open(path) => Some(path.clone()),
            _ => None,
        };
        let refresh_places = matches!(
            action,
            shell::Action::Restore(_)
                | shell::Action::DeletePermanently(_)
                | shell::Action::EmptyRecycleBin
                | shell::Action::MapNetworkDrive
                | shell::Action::DisconnectNetworkDrive
        );
        let key = self.next_operation;
        self.next_operation += 1;
        match self.shell.try_submit(key, owner, action) {
            Ok(()) => {
                self.operation = Some(key);
                self.operation_refreshes_places = refresh_places;
                self.recent_open = recent.map(|path| (key, path));
                self.status = Some("ファイル操作を実行中…".into());
            }
            Err(error) => self.status = Some(error),
        }
        cx.notify();
    }

    fn address_event(
        &mut self,
        input: &Entity<Input>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Commit => {
                let text = input.read(cx).value();
                if text.is_empty() {
                    return;
                }
                let current = self.current().path();
                if self
                    .current()
                    .destination()
                    .is_some_and(|location| location.address() == text)
                {
                    self.address_edit = false;
                    window.focus(&self.list_focus);
                    cx.notify();
                    return;
                }
                let path = current
                    .filter(|path| path.to_string_lossy() == text)
                    .map_or_else(|| PathBuf::from(text), Path::to_path_buf);
                let path = if path.is_absolute() {
                    path
                } else {
                    self.current().path().unwrap_or(&self.home).join(path)
                };
                window.focus(&self.list_focus);
                self.visit(path, cx);
            }
            InputEvent::Revert => {
                self.address_edit = false;
                self.sync_address(cx);
                cx.notify();
                window.focus(&self.list_focus);
            }
            InputEvent::Changed => {}
        }
    }

    fn query_event(
        &mut self,
        input: &Entity<Input>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed | InputEvent::Commit => {
                if matches!(event, InputEvent::Commit) {
                    window.focus(&self.list_focus);
                }
                let value = input.read(cx).value();
                let tab = self.current_mut();
                if value != tab.query {
                    tab.query = value.to_owned();
                    tab.results = Arc::from([]);
                    tab.clear_selection();
                    tab.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    self.reset_selection_panes(cx);
                    self.schedule_search(cx);
                }
            }
            InputEvent::Revert => {
                let tab = self.current_mut();
                tab.query.clear();
                tab.results = Arc::from([]);
                tab.clear_selection();
                self.sync_query(cx);
                self.reset_selection_panes(cx);
                self.schedule_search(cx);
                window.focus(&self.list_focus);
            }
        }
    }

    fn name_event(
        &mut self,
        input: &Entity<Input>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, InputEvent::Commit) {
            let value = input.read(cx).value();
            if !valid_name(value) {
                self.status = Some("有効な名前を入力してください".into());
                cx.notify();
                return;
            }
            let name = OsString::from(value);
            let Some(editor) = self.editor.take() else {
                return;
            };
            let action = match editor {
                NameEdit::NewFolder(parent) => shell::Action::NewFolder { parent, name },
                NameEdit::Rename(path) => shell::Action::Rename { path, name },
            };
            window.focus(&self.list_focus);
            self.submit(action, window, cx);
        } else if matches!(event, InputEvent::Revert) {
            self.editor = None;
            window.focus(&self.list_focus);
            cx.notify();
        }
    }

    fn choose(&mut self, window: &Window, cx: &mut Context<Self>) {
        let view_id = self.current().id;
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("フォルダーを選択".into()),
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = prompt.await;
            let _ = view.update_in(cx, |this, window, cx| match result {
                Ok(Ok(Some(paths))) => {
                    if this.current().id == view_id
                        && let Some(path) = paths.into_iter().next()
                    {
                        window.focus(&this.list_focus);
                        this.visit(path, cx);
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    this.status = Some(format!("フォルダー選択に失敗 · {error}"));
                    cx.notify();
                }
                Err(_) => {}
            });
        })
        .detach();
    }

    fn switch_to(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if index != self.active {
            self.dismiss_menu();
            self.popup = None;
            self.search.cancel(self.current().id);
            self.current_mut().search_started = None;
            self.active = index;
            self.editor = None;
            self.address_edit = false;
            self.sync_tree();
            self.reset_selection_panes(cx);
            self.sync_address(cx);
            self.sync_query(cx);
            self.schedule_search(cx);
        }
        self.tab_strip.scroll_to_item(index);
        window.focus(&self.list_focus);
        cx.notify();
    }

    fn edit_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.address_edit = true;
        self.sync_address(cx);
        window.focus(&self.address.read(cx).focus);
        self.address.update(cx, Input::select_all);
        cx.notify();
    }

    fn set_recursive(&mut self, recursive: bool, cx: &mut Context<Self>) {
        let tab = self.current_mut();
        if tab.recursive != recursive {
            tab.recursive = recursive;
            tab.results = Arc::from([]);
            tab.clear_selection();
            tab.scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.reset_selection_panes(cx);
            self.schedule_search(cx);
        }
    }

    fn open_entry(&mut self, row: usize, window: &Window, cx: &mut Context<Self>) {
        let tab = self.current();
        if tab.pending.is_some()
            || tab.location == Some(Location::RecycleBin)
            || !self.is_visible_row(row)
        {
            return;
        }
        let Some(entry) = tab.displayed().get(row) else {
            return;
        };
        if let Some(location) = entry.location() {
            self.visit_location(location, cx);
        } else if let Some(path) = entry.path() {
            self.submit(shell::Action::Open(path.to_path_buf()), window, cx);
        } else if let ItemId::Shell(pidl) = entry.id() {
            self.submit(shell::Action::OpenShell(pidl), window, cx);
        }
    }

    fn select_row(&mut self, row: usize, extend: bool, toggle: bool, cx: &mut Context<Self>) {
        if self.current().pending.is_some() {
            return;
        }
        let range = extend
            .then(|| self.grouped_range(self.current().anchor.unwrap_or(row), row))
            .flatten();
        self.current_mut().select(row, extend, toggle, range);
        self.reset_selection_panes(cx);
        cx.notify();
    }

    fn open_selection_parent(&mut self, _: &Window, cx: &mut Context<Self>) {
        if let Some(path) = self
            .current()
            .selected_entry()
            .and_then(Item::path)
            .and_then(Path::parent)
            .map(Path::to_path_buf)
        {
            self.visit(path, cx);
        }
    }

    fn properties(&mut self, window: &Window, cx: &mut Context<Self>) {
        let action = self
            .current()
            .selected_entry()
            .map(|entry| match entry.id() {
                ItemId::File(path) => shell::Action::Properties(path),
                ItemId::Shell(pidl) => shell::Action::ShellProperties(pidl),
            })
            .or_else(|| {
                self.current()
                    .selected
                    .is_empty()
                    .then(|| self.current().path())
                    .flatten()
                    .map(|path| shell::Action::Properties(path.to_path_buf()))
            });
        if let Some(action) = action {
            self.submit(action, window, cx);
        }
    }

    fn selected_shell(&self) -> Vec<Vec<u8>> {
        let tab = self.current();
        if tab.pending.is_some() {
            return Vec::new();
        }
        tab.selected
            .iter()
            .filter_map(|item| match item {
                ItemId::Shell(pidl) => Some(pidl.clone()),
                ItemId::File(_) => None,
            })
            .collect()
    }

    fn restore(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.current().location == Some(Location::RecycleBin) {
            let items = self.selected_shell();
            if !items.is_empty() {
                self.submit(shell::Action::Restore(items), window, cx);
            }
        }
    }

    fn drop_paths(
        &mut self,
        paths: Vec<PathBuf>,
        target: Option<PathBuf>,
        cut: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let destination =
            target.or_else(|| self.current().folder_for_operation().map(Path::to_path_buf));
        if let Some(destination) = destination {
            let paths: Vec<_> = paths
                .into_iter()
                .filter(|path| {
                    path != &destination
                        && !destination.starts_with(path)
                        && !(cut && path.parent() == Some(destination.as_path()))
                })
                .collect();
            if !paths.is_empty() {
                self.submit(
                    shell::Action::Transfer {
                        paths,
                        destination,
                        cut,
                    },
                    window,
                    cx,
                );
            }
        }
    }

    fn native_drag(&mut self, paths: Vec<PathBuf>, window: &Window, cx: &mut Context<Self>) {
        if paths.is_empty() || self.operation.is_some() || self.current().pending.is_some() {
            return;
        }
        let owner = owner_hwnd(window);
        cx.spawn(async move |view, app| {
            if let Err(error) = shell::drag_files(&paths, owner) {
                let _ = view.update(app, |this, cx| {
                    this.status = Some(error);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn current_location(&self) -> Location {
        self.current().location.clone().unwrap_or(Location::Home)
    }

    fn spawn_window(
        &mut self,
        location: Location,
        tab: Option<Tab>,
        cx: &mut Context<Self>,
    ) -> bool {
        match open_window(location, self.home.clone(), self.settings.clone(), tab, cx) {
            Ok(_) => true,
            Err(error) => {
                self.status = Some(format!("新しいウィンドウを開けません · {error}"));
                cx.notify();
                false
            }
        }
    }

    fn add_tab(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() < TAB_LIMIT {
            self.tabs.push(Tab::new(self.next_view));
            self.next_view += 1;
            self.switch_to(self.tabs.len() - 1, window, cx);
            self.visit_location(location, cx);
        }
    }

    fn duplicate_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() < TAB_LIMIT
            && let Some(tab) = self.tabs.get(index).map(Tab::snapshot)
        {
            self.adopt_tab(tab, None, window, cx);
        }
    }

    fn move_tab_to_window(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation.is_some() || self.native_command_running() {
            return;
        }
        if let Some(tab) = self.tabs.get(index).map(Tab::snapshot) {
            let location = tab.location.clone().unwrap_or(Location::Home);
            if self.spawn_window(location, Some(tab), cx) {
                self.close_tab(index, window, cx);
            }
        }
    }

    fn adopt_tab(
        &mut self,
        mut tab: Tab,
        target: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let location = tab.location.clone().unwrap_or(Location::Home);
        let direction = if tab.location.is_some() {
            Navigation::Refresh
        } else {
            Navigation::Visit
        };
        tab.id = self.next_view;
        self.next_view += 1;
        tab.pending = None;
        let index = target
            .and_then(|id| self.find_tab(id))
            .unwrap_or(self.tabs.len());
        self.tabs.insert(index, tab);
        self.active += usize::from(index <= self.active);
        self.switch_to(index, window, cx);
        self.navigate_to(index, location, direction, cx);
    }

    fn receive_tab(
        &mut self,
        drag: TabDrag,
        target: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        tab_drop::forget_tab_drag(drag, cx);
        if drag.window == Window::window_handle(window) {
            let Some(from) = self.find_tab(drag.tab) else {
                return;
            };
            let to = target
                .and_then(|id| self.find_tab(id))
                .unwrap_or(self.tabs.len() - 1);
            if from != to {
                let selected = self.current().id;
                let tab = self.tabs.remove(from);
                self.tabs.insert(to, tab);
                self.active = self.find_tab(selected).unwrap_or(0);
                self.tab_strip.scroll_to_item(self.active);
                cx.notify();
            }
        } else if self.tabs.len() < TAB_LIMIT
            && let Some(source) = drag.window.downcast::<Self>()
            && let Ok(Some(tab)) = source.update(cx, |this, source_window, cx| {
                let index = this.find_tab(drag.tab)?;
                if this.operation.is_some() || this.native_command_running() {
                    return None;
                }
                let tab = this.tabs[index].snapshot();
                this.close_tab(index, source_window, cx);
                Some(tab)
            })
        {
            self.adopt_tab(tab, target, window, cx);
        }
    }

    fn apply_view(&mut self, patch: impl FnOnce(&mut ViewPrefs), cx: &mut Context<Self>) {
        let path = self.current().path().map(Path::to_path_buf);
        let before = self.view(self.current());
        let mut view = before.clone();
        patch(&mut view);
        if view == before {
            return;
        }
        self.change_preferences(
            |prefs| {
                if let Some(path) = &path {
                    prefs.set_view(path, view);
                } else {
                    prefs.default_view = view;
                }
            },
            cx,
        );
    }

    fn column_sort(&mut self, column: crate::prefs::Column, cx: &mut Context<Self>) {
        self.apply_view(
            |view| {
                if view.sort == column {
                    view.descending = !view.descending;
                } else {
                    view.sort = column;
                    view.descending = false;
                }
            },
            cx,
        );
    }

    fn use_group(&mut self, group: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(group) {
            self.collapsed.insert(group.to_owned());
            self.current_mut().clear_selection();
            self.reset_selection_panes(cx);
        }
        cx.notify();
    }

    fn pin_current(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.current().path().map(Path::to_path_buf) {
            self.change_preferences(|prefs| prefs.pin(&path), cx);
        }
    }

    fn unpin(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.change_preferences(|prefs| prefs.unpin(&path), cx);
    }

    fn change_preferences(&mut self, patch: impl FnOnce(&mut Preferences), cx: &mut Context<Self>) {
        let before = self.settings.0.0.borrow().clone();
        self.settings.change(patch);
        self.reload_settings_views(&before, cx);
        let current = cx.entity_id();
        cx.defer(move |app| {
            for handle in app.windows() {
                if let Some(handle) = handle.downcast::<Self>() {
                    let _ = handle.update(app, |this, _, cx| {
                        if cx.entity_id() != current {
                            this.reload_settings_views(&before, cx);
                        }
                    });
                }
            }
        });
        cx.refresh_windows();
    }

    fn reload_settings_views(&mut self, before: &Preferences, cx: &mut Context<Self>) {
        let after = self.settings.0.0.borrow();
        let visibility =
            before.show_hidden != after.show_hidden || before.show_system != after.show_system;
        let home = before.pins != after.pins
            || before.recents != after.recents
            || before.show_recents != after.show_recents;
        let current_path = self.current().path();
        let old_group = current_path
            .map_or(&before.default_view, |path| before.view(path))
            .group;
        let new_group = current_path
            .map_or(&after.default_view, |path| after.view(path))
            .group;
        let sidebar = before.sidebar != after.sidebar;
        let locations: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| {
                let location = tab.destination()?;
                let folder = location.path().is_some_and(|path| {
                    let old = before.view(path);
                    let new = after.view(path);
                    visibility || old.sort != new.sort || old.descending != new.descending
                });
                (folder || home && location == &Location::Home).then(|| (index, location.clone()))
            })
            .collect();
        drop(after);
        if old_group != new_group {
            self.collapsed.clear();
        }
        if visibility {
            self.clear_tree_branches();
        }
        if visibility || sidebar {
            self.sync_tree();
        }
        self.reset_selection_panes(cx);
        for (index, location) in locations {
            if let Location::Folder(path) = location {
                self.refresh(index, path, cx);
            } else {
                self.navigate_to(index, location, Navigation::Refresh, cx);
            }
        }
    }

    fn dispatch(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        if self.handle_popup_command(command, window, cx) {
            return;
        }
        use Command::*;
        match command {
            Back | Forward => {
                let tab = self.current();
                let position = if command == Back {
                    tab.position.checked_sub(1)
                } else {
                    Some(tab.position + 1)
                };
                if let Some(position) = position
                    && let Some(location) = tab.history.get(position).cloned()
                {
                    self.editor = None;
                    self.address_edit = false;
                    self.navigate_to(self.active, location, Navigation::History(position), cx);
                    self.sync_address(cx);
                }
            }
            Parent => {
                let parent = match self.current().location.as_ref() {
                    Some(Location::Folder(path)) => {
                        Some(path.parent().map_or(Location::ThisPc, |parent| {
                            Location::Folder(parent.to_path_buf())
                        }))
                    }
                    Some(Location::Shell { .. }) => self
                        .current()
                        .position
                        .checked_sub(1)
                        .and_then(|previous| self.current().history.get(previous))
                        .cloned(),
                    Some(Location::ThisPc | Location::Network | Location::RecycleBin) => {
                        Some(Location::Home)
                    }
                    _ => None,
                };
                if let Some(parent) = parent {
                    self.visit_location(parent, cx);
                }
            }
            Refresh => self.refresh_current(cx),
            ChooseFolder => self.choose(window, cx),
            FocusAddress => self.edit_address(window, cx),
            FocusSearch => {
                window.focus(&self.query.read(cx).focus);
                self.query.update(cx, Input::select_all);
            }
            NewTab => self.add_tab(self.current_location(), window, cx),
            NewWindow => {
                self.spawn_window(self.current_location(), None, cx);
            }
            CloseTab => self.close_tab(self.active, window, cx),
            NextTab => self.switch_to((self.active + 1) % self.tabs.len(), window, cx),
            PreviousTab => self.switch_to(
                (self.active + self.tabs.len() - 1) % self.tabs.len(),
                window,
                cx,
            ),
            Activate => {
                if let Some(row) = self
                    .current()
                    .cursor
                    .or_else(|| self.navigation_row(None, false))
                {
                    self.open_entry(row, window, cx);
                }
            }
            Down | Up | ExtendDown | ExtendUp | First | Last => {
                let tab = self.current();
                if tab.pending.is_some() || tab.displayed().is_empty() {
                    return;
                }
                let row = match command {
                    First => self.navigation_row(None, false),
                    Last => self.navigation_row(None, true),
                    _ => self.navigation_row(tab.cursor, matches!(command, Up | ExtendUp)),
                };
                if let Some(row) = row {
                    self.select_row(row, matches!(command, ExtendDown | ExtendUp), false, cx);
                    self.current()
                        .scroll
                        .scroll_to_item(self.list_row(row), ScrollStrategy::Top);
                }
            }
            SelectAll => {
                if self.current().pending.is_none() {
                    let rows = self.visible_selection_rows();
                    let tab = self.current_mut();
                    tab.selected = rows
                        .iter()
                        .filter_map(|row| tab.displayed().get(*row).map(Item::id))
                        .collect();
                    if !tab.selected.is_empty() && tab.cursor.is_none() {
                        tab.cursor = rows.first().copied();
                        tab.anchor = tab.cursor;
                    }
                    self.reset_selection_panes(cx);
                }
            }
            ClearSelection => {
                if self.modal_settings {
                    self.modal_settings = false;
                    cx.notify();
                    return;
                }
                if self.popup.is_some() || self.active_menu.is_some() {
                    self.dismiss_menu();
                    self.popup = None;
                    cx.notify();
                    return;
                }
                self.current_mut().clear_selection();
                self.reset_selection_panes(cx);
            }
            NewFolder | Rename => {
                if self.operation.is_some() {
                    return;
                }
                let (editor, value) = if command == NewFolder {
                    let Some(parent) = self.current().folder_for_operation() else {
                        return;
                    };
                    (
                        NameEdit::NewFolder(parent.to_path_buf()),
                        "新しいフォルダー".to_owned(),
                    )
                } else {
                    let Some(entry) = self.current().selected_entry() else {
                        return;
                    };
                    let Some(path) = entry.path() else { return };
                    (
                        NameEdit::Rename(path.to_path_buf()),
                        entry.name().to_string_lossy().into_owned(),
                    )
                };
                self.editor = Some(editor);
                self.name.update(cx, |input, cx| {
                    input.set(value, cx);
                    input.select_all(cx);
                });
                window.focus(&self.name.read(cx).focus);
            }
            Copy | Cut => {
                let paths = self.current().selected_paths();
                if !paths.is_empty() {
                    self.submit(
                        shell::Action::Clipboard {
                            paths,
                            cut: command == Cut,
                        },
                        window,
                        cx,
                    );
                }
            }
            Paste => {
                if let Some(path) = self.current().folder_for_operation() {
                    self.submit(
                        shell::Action::Paste {
                            destination: path.to_path_buf(),
                            sequence: shell::clipboard_sequence(),
                        },
                        window,
                        cx,
                    );
                }
            }
            Delete | DeletePermanently => {
                if self.current().location == Some(Location::RecycleBin) {
                    let items = self.selected_shell();
                    if !items.is_empty() {
                        self.submit(shell::Action::DeletePermanently(items), window, cx);
                    }
                } else {
                    let paths = self.current().selected_paths();
                    if !paths.is_empty() {
                        let action = if command == DeletePermanently {
                            shell::Action::DeleteFilesPermanently(paths)
                        } else {
                            shell::Action::Delete(paths)
                        };
                        self.submit(action, window, cx);
                    }
                }
            }
            ContextMenu => self.context_menu(self.current().cursor, None, window, cx),
            Properties => self.properties(window, cx),
            OpenParent => self.open_selection_parent(window, cx),
            Restore => self.restore(window, cx),
            EmptyRecycleBin => self.submit(shell::Action::EmptyRecycleBin, window, cx),
            MapNetworkDrive => self.submit(shell::Action::MapNetworkDrive, window, cx),
            DisconnectNetworkDrive => {
                self.submit(shell::Action::DisconnectNetworkDrive, window, cx)
            }
        }
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            if self.can_close(cx) {
                self.dismiss_menu();
                window.remove_window();
            }
            return;
        }
        let closing_current = index == self.active;
        let tab = self.tabs.remove(index);
        self.browser.close(tab.id);
        self.search.cancel(tab.id);
        self.shell_lists.retain(|token, key| {
            if key.view == tab.id {
                self.presentation.cancel(*token);
                false
            } else {
                true
            }
        });
        self.active -= usize::from(index < self.active);
        if closing_current {
            self.dismiss_menu();
            self.popup = None;
            self.active = self.active.min(self.tabs.len() - 1);
            self.editor = None;
            self.address_edit = false;
            self.sync_tree();
            self.reset_selection_panes(cx);
            self.sync_address(cx);
            self.sync_query(cx);
            self.schedule_search(cx);
        }
        self.tab_strip.scroll_to_item(self.active);
        window.focus(&self.list_focus);
        cx.notify();
    }

    fn can_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.operation.is_none() && !self.native_command_running() {
            return true;
        }
        self.status = Some("実行中のファイル操作が完了するまで待ってください".into());
        cx.notify();
        false
    }
}

fn owner_hwnd(window: &Window) -> isize {
    HasWindowHandle::window_handle(window)
        .ok()
        .and_then(|handle| match handle.as_raw() {
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
            _ => None,
        })
        .unwrap_or_default()
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && !value.ends_with([' ', '.'])
        && !value
            .chars()
            .any(|ch| ch.is_control() || "<>:\"/\\|?*".contains(ch))
}

fn perf_sample(kind: &str, started: Instant, count: usize) {
    eprintln!(
        "altove_perf {kind} {:.3} {count}",
        started.elapsed().as_secs_f64() * 1000.
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_only_accepts_results_for_its_current_navigation_and_query() {
        let mut tab = Tab::new(2);
        let original = tab.key();
        tab.generation += 1;
        tab.query_generation = 3;
        let current = tab.key();
        assert!(!tab.accepts(original));
        assert!(!tab.accepts(Tab::new(1).key()));
        assert!(!tab.accepts_search(current, 2));
        assert!(tab.accepts_search(current, 3));
    }
}
