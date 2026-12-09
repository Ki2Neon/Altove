mod action_style;
mod address;
mod columns;
mod controls;
mod explorer_migration;
mod folder_picker;
pub(crate) mod icons;
mod layout;
mod loading;
mod marquee;
mod model;
mod navigation;
mod scrolling;
mod search_panel;
mod tab_drop;
mod views;
mod window_chrome;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use gpui::{
    Action, AnyWindowHandle, App, AppContext, Bounds, Context, Entity, FocusHandle, Global,
    KeyBinding, PathPromptOptions, Pixels, Point, ScrollHandle, ScrollStrategy, TitlebarOptions,
    UniformListScrollHandle, Window, WindowBounds, WindowHandle, WindowOptions, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::ClientToScreen,
    UI::{
        Input::KeyboardAndMouse::GetCapture,
        WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint},
    },
};

use crate::{
    browser::{self, Browser, Entry, ListingOptions, RequestKey},
    input::{Input, InputEvent},
    native_menu::{self, NativeMenu},
    prefs::{AddressClick, Column, Preferences, PrefsStore, Startup, ViewPrefs},
    presentation::{self, KnownFolder, Presentation, ShellRow},
    search::{self, Search, SearchBackend},
    shell::{self, Shell},
    shortcuts::{Command, KeyboardShortcuts, SHORTCUTS},
    startup::Target,
};
use controls::{MenuEditor, MenuFallback, Popup, SettingsPanel, ShellPreview};
use model::{Item, ItemId, Items, Location};
use navigation::NavigationPanel;
use views::{AssetCache, Panes};

#[derive(Action, Clone, Debug, PartialEq)]
#[action(no_json)]
struct Shortcut(Command);

fn bind_shortcuts(shortcuts: &KeyboardShortcuts, app: &mut App) {
    app.clear_key_bindings();
    crate::input::bind_keys(app);
    app.bind_keys(SHORTCUTS.iter().flat_map(|spec| {
        shortcuts.keys(spec.command).map(move |key| {
            KeyBinding::new(key, Shortcut(spec.command), Some(spec.scope.context()))
        })
    }));
}

fn intercept_shortcuts(app: &mut App) {
    app.intercept_keystrokes(|event, window, app| {
        if let Some(explorer) = window.root::<Explorer>().flatten() {
            explorer.update(app, |explorer, cx| {
                if explorer.capture_shortcut(&event.keystroke, window, cx)
                    || explorer.handle_popup_key(&event.keystroke, window, cx)
                    || explorer.handle_popup_shortcut(&event.keystroke, window, cx)
                {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            });
        }
    })
    .detach();
}

#[derive(Clone)]
struct Settings(Rc<(RefCell<Preferences>, PrefsStore)>);

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum MftSetting {
    #[default]
    Idle,
    Requesting,
    Denied,
    Unavailable,
}

impl Global for MftSetting {}

impl Settings {
    fn change(&self, patch: impl FnOnce(&mut Preferences)) {
        let mut prefs = self.0.0.borrow_mut();
        patch(&mut prefs);
        self.0.1.save(&prefs);
    }

    fn remember_last_folder(&self, path: &Path) {
        let (preferences, store) = self.0.as_ref();
        store.remember_last_folder(&mut preferences.borrow_mut(), path);
    }
}

pub fn start(target: Target, home: PathBuf, app: &mut App) -> gpui::Result<()> {
    let (mut prefs, store) = PrefsStore::open();
    #[cfg(feature = "search-perf")]
    search::log_parallel_search_mode();
    search::report_mft_test_hook();
    let mft_setting =
        if prefs.search_backend == SearchBackend::Mft && !search::mft_access_available() {
            prefs.search_backend = SearchBackend::Directory;
            store.save(&prefs);
            MftSetting::Unavailable
        } else {
            MftSetting::Idle
        };
    app.set_global(mft_setting);
    search::set_index_memory_mib(prefs.search_index_memory_mib);
    search::set_disk_index_gib(prefs.search_index_disk_gib);
    search::set_resident_watch(prefs.watch_search_after_exit);
    search::set_backend(prefs.search_backend);
    bind_shortcuts(&prefs.keyboard_shortcuts, app);
    intercept_shortcuts(app);
    let settings = Settings(Rc::new((RefCell::new(prefs), store)));
    open_startup_window(target, home, settings, None, app)
}

pub fn receive_startups(app: &mut App, requests: flume::Receiver<crate::startup::Request>) {
    let Some(handle) = app
        .windows()
        .into_iter()
        .find_map(|window| window.downcast::<Explorer>())
    else {
        return;
    };
    let Ok((home, settings)) = handle.update(app, |explorer, _, _| {
        (explorer.home.clone(), explorer.settings.clone())
    }) else {
        return;
    };
    app.spawn(async move |app| {
        while let Ok(crate::startup::Request { target, completed }) = requests.recv_async().await {
            if completed.is_disconnected() {
                continue;
            }
            let result = app.update(|app| {
                let placement = startup_window_placement(app);
                open_startup_window(target, home.clone(), settings.clone(), placement, app)
            });
            let _ = completed.try_send(matches!(&result, Ok(Ok(()))));
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("Altove のウィンドウを開けません: {error}"),
                Err(_) => break,
            }
        }
    })
    .detach();
}

fn startup_window_placement(app: &mut App) -> Option<RECT> {
    let source = app
        .active_window()
        .and_then(|window| window.downcast::<Explorer>())
        .or_else(|| {
            app.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<Explorer>())
                .filter_map(|window| Some((window.read(app).ok()?.ordinal, window)))
                .max_by_key(|(ordinal, _)| *ordinal)
                .map(|(_, window)| window)
        })?;
    source
        .update(app, |_, window, _| {
            window_chrome::new_window_bounds(window, None)
        })
        .ok()
        .flatten()
}

fn open_startup_window(
    target: Target,
    home: PathBuf,
    settings: Settings,
    placement: Option<RECT>,
    app: &mut App,
) -> gpui::Result<()> {
    let (initial, reveal) = match target {
        Target::Default => (None, None),
        Target::Folder(path) => (Some(path), None),
        Target::Select(path) => {
            let parent = path.parent().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "親フォルダーがありません")
            })?;
            (Some(parent.to_path_buf()), Some(path))
        }
    };
    let (location, fallback_to_home) = {
        let prefs = settings.0.0.borrow();
        let fallback_to_home = initial.is_none() && prefs.startup == Startup::Last;
        let location = initial
            .map(Location::Folder)
            .unwrap_or_else(|| match prefs.startup {
                Startup::Home => Location::Home,
                Startup::ThisPc => Location::ThisPc,
                Startup::Last => prefs
                    .last_folder
                    .as_ref()
                    .map_or(Location::Home, |path| Location::Folder(path.path())),
            });
        (location, fallback_to_home)
    };
    let handle = open_window(location, home, settings, None, placement, app)?;
    if fallback_to_home || reveal.is_some() {
        handle.update(app, |this, _, _| {
            this.fallback_to_home = fallback_to_home;
            if let Some(pending) = &mut this.current_mut().pending {
                pending.reveal = reveal;
            }
        })?;
    }
    app.activate(true);
    Ok(())
}

fn open_window(
    location: Location,
    home: PathBuf,
    settings: Settings,
    adopted: Option<TabTransfer>,
    placement: Option<RECT>,
    app: &mut App,
) -> gpui::Result<WindowHandle<Explorer>> {
    let ordinal = if let Some(sequence) = app.try_global::<WindowSequence>() {
        sequence.0 + 1
    } else {
        1
    };
    app.set_global(WindowSequence(ordinal));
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
            if let Some(bounds) = placement {
                window_chrome::place_new_window(window, bounds);
            }
            let (tab_releases, capture_losses) = window_chrome::install(window, settings.clone());
            app.new(|cx| {
                Explorer::receive(tab_releases, Explorer::finish_sole_tab_move, window, cx);
                Explorer::receive(
                    capture_losses,
                    |this, capture, window, cx| match capture {
                        window_chrome::PointerCapture::Marquee(id) => {
                            this.marquee_capture_lost(id, window, cx)
                        }
                        window_chrome::PointerCapture::ColumnResize(id) => {
                            this.column_resize_capture_lost(id, window, cx)
                        }
                    },
                    window,
                    cx,
                );
                Explorer::new(location, home, settings, adopted, ordinal, window, cx)
            })
        },
    )
}

struct WindowSequence(u64);

impl Global for WindowSequence {}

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
    progress: loading::Work,
    changed: bool,
    search_departure: Option<SearchCheckpoint>,
    reveal: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq)]
struct SearchCheckpoint {
    query: String,
    options: search::Options,
    spec: search::Spec,
    recursive: bool,
    order: Option<(Column, bool)>,
    ranked_results: Arc<[Entry]>,
    results: Arc<[Entry]>,
    previews: Arc<HashMap<PathBuf, search::Preview>>,
    skipped: usize,
    coverage: search::Coverage,
    selected: HashSet<ItemId>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    vertical: Point<Pixels>,
    horizontal: Point<Pixels>,
    viewport: Option<SearchViewport>,
    error: Option<String>,
}

impl SearchCheckpoint {
    fn invalidate_results(&mut self) {
        self.ranked_results = Arc::from([]);
        self.results = Arc::from([]);
        self.previews = Arc::default();
        self.skipped = 0;
        self.coverage = search::Coverage::default();
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
        self.viewport = None;
    }
}

#[derive(Clone, Debug, PartialEq)]
struct SearchViewport {
    path: PathBuf,
    offset_in_row: Pixels,
}

#[derive(Clone, Debug, PartialEq)]
struct HistoryEntry {
    location: Location,
    search: Option<SearchCheckpoint>,
}

impl From<Location> for HistoryEntry {
    fn from(location: Location) -> Self {
        Self {
            location,
            search: None,
        }
    }
}

struct TabTransfer {
    tab: Tab,
    destination: Location,
    direction: Navigation,
}

#[derive(Clone)]
struct Tab {
    id: u64,
    generation: u64,
    pending: Option<Pending>,
    location: Option<Location>,
    history: Vec<HistoryEntry>,
    position: usize,
    entries: Arc<[Entry]>,
    virtual_entries: Arc<[ShellRow]>,
    query: String,
    search_options: search::Options,
    search_spec: search::Spec,
    search_error: Option<String>,
    search_viewport: Option<SearchViewport>,
    query_generation: u64,
    search_run: Option<loading::Work>,
    search_refresh_pending: bool,
    listing_refresh_pending: bool,
    search_batch_seen: bool,
    search_disk_preview: bool,
    search_order: Option<(Column, bool)>,
    ranked_results: Arc<[Entry]>,
    results: Arc<[Entry]>,
    search_previews: Arc<HashMap<PathBuf, search::Preview>>,
    search_skipped: usize,
    search_coverage: search::Coverage,
    recursive: bool,
    selected: HashSet<ItemId>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    scroll_to_cursor: bool,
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
            search_options: search::Options::default(),
            search_spec: search::Spec::default(),
            search_error: None,
            search_viewport: None,
            query_generation: 0,
            search_run: None,
            search_refresh_pending: false,
            listing_refresh_pending: false,
            search_batch_seen: false,
            search_disk_preview: false,
            search_order: None,
            ranked_results: Arc::from([]),
            results: Arc::from([]),
            search_previews: Arc::default(),
            search_skipped: 0,
            search_coverage: search::Coverage::default(),
            recursive: false,
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            scroll_to_cursor: false,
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

    fn request_search_refresh(&mut self) -> bool {
        let queue = !self.search_refresh_pending && self.search_run.is_none();
        self.search_refresh_pending = true;
        queue
    }

    fn snapshot(&self) -> Self {
        let mut tab = self.clone();
        let departure = self
            .pending
            .as_ref()
            .and_then(|pending| pending.search_departure.as_ref());
        let offset = departure.map_or_else(
            || self.scroll.0.borrow().base_handle.offset(),
            |search| search.vertical,
        );
        tab.scroll = UniformListScrollHandle::new();
        tab.scroll.0.borrow().base_handle.set_offset(offset);
        tab.horizontal_scroll = ScrollHandle::default();
        tab.horizontal_scroll.set_offset(departure.map_or_else(
            || self.horizontal_scroll.offset(),
            |search| search.horizontal,
        ));
        tab.scroll_wheel = scrolling::WheelState::default();
        tab.pending = None;
        tab
    }

    fn transfer(&self) -> TabTransfer {
        let (destination, direction) = self.pending.as_ref().map_or_else(
            || {
                self.location
                    .clone()
                    .map_or((Location::Home, Navigation::Visit), |location| {
                        (location, Navigation::Refresh)
                    })
            },
            |pending| (pending.location.clone(), pending.navigation),
        );
        TabTransfer {
            tab: self.snapshot(),
            destination,
            direction,
        }
    }

    fn accepts(&self, key: RequestKey) -> bool {
        self.key() == key
    }

    fn accepts_search(&self, key: RequestKey, query_generation: u64) -> bool {
        self.accepts(key) && self.query_generation == query_generation
    }

    fn is_searching(&self) -> bool {
        !self.search_options.pattern(&self.query).is_empty()
            || self.search_spec.target != search::Target::Content
                && !self.search_spec.filter.is_empty()
    }

    fn search_checkpoint(&self) -> Option<SearchCheckpoint> {
        (self.path().is_some() && self.is_searching()).then(|| SearchCheckpoint {
            query: self.query.clone(),
            options: self.search_options,
            spec: self.search_spec.clone(),
            recursive: self.recursive,
            order: self.search_order,
            ranked_results: self.ranked_results.clone(),
            results: self.results.clone(),
            previews: self.search_previews.clone(),
            skipped: self.search_skipped,
            coverage: self.search_coverage.clone(),
            selected: self.selected.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
            vertical: self.scroll.0.borrow().base_handle.offset(),
            horizontal: self.horizontal_scroll.offset(),
            viewport: self.search_viewport.clone(),
            error: self.search_error.clone(),
        })
    }

    fn restore_search(&mut self, previous: SearchCheckpoint) {
        self.query = previous.query;
        self.search_options = previous.options;
        self.search_spec = previous.spec;
        self.recursive = previous.recursive;
        self.search_order = previous.order;
        self.ranked_results = previous.ranked_results;
        self.results = previous.results;
        self.search_previews = previous.previews;
        self.search_skipped = previous.skipped;
        self.search_coverage = previous.coverage;
        self.selected = previous.selected;
        self.cursor = previous.cursor;
        self.anchor = previous.anchor;
        self.scroll
            .0
            .borrow()
            .base_handle
            .set_offset(previous.vertical);
        self.horizontal_scroll.set_offset(previous.horizontal);
        self.search_viewport = previous.viewport;
        self.search_error = previous.error;
    }

    fn clear_search_results(&mut self) {
        self.ranked_results = Arc::from([]);
        self.results = self.ranked_results.clone();
        self.search_previews = Arc::default();
        self.search_skipped = 0;
        self.search_coverage = search::Coverage::default();
        self.search_disk_preview = false;
    }

    fn replace_search_results(&mut self, ranked: Arc<[Entry]>) {
        let mut results = ranked.clone();
        if let Some((column, descending)) = self.search_order {
            browser::sort_search_entries(Arc::make_mut(&mut results), column, descending);
        }
        let refreshed_row = |row: Option<usize>| {
            let path = &self.results.get(row?)?.path;
            results.iter().position(|entry| &entry.path == path)
        };
        self.cursor = refreshed_row(self.cursor);
        self.anchor = refreshed_row(self.anchor).or(self.cursor);
        self.selected.retain(|id| matches!(id, ItemId::File(path) if results.iter().any(|entry| &entry.path == path)));
        self.ranked_results = ranked;
        self.results = results;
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
        } else if self.is_searching() {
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
        self.scroll_to_cursor = false;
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
    pinnable: bool,
}

pub struct Explorer {
    tabs: Vec<Tab>,
    tab_strip: ScrollHandle,
    sidebar_scroll: ScrollHandle,
    active: usize,
    ordinal: u64,
    next_view: u64,
    home: PathBuf,
    settings: Settings,
    layout: layout::LayoutState,
    details_columns: columns::DetailsColumns,
    marquee: marquee::Selection,
    address: Entity<Input>,
    completion: address::Completion,
    query: Entity<Input>,
    search_panel: search_panel::SearchPanel,
    name: Entity<Input>,
    editor: Option<NameEdit>,
    list_focus: FocusHandle,
    settings_panel: SettingsPanel,
    explorer_migration: explorer_migration::Migration,
    folder_picker: folder_picker::FolderPicker,
    menu_editor: MenuEditor,
    browser: Browser,
    search: Search,
    shell: Shell,
    presentation: Presentation,
    native: NativeMenu,
    known_folders: Vec<KnownFolder>,
    shell_lists: HashMap<u64, RequestKey>,
    assets: AssetCache,
    panes: Panes,
    loading_progress: Entity<loading::Indicator>,
    navigation: NavigationPanel,
    popup: Option<Popup>,
    shell_preview: Option<ShellPreview>,
    active_menu: Option<(u64, RequestKey, MenuFallback)>,
    collapsed: HashSet<String>,
    address_edit: bool,
    modal_settings: bool,
    caption: String,
    next_request: u64,
    status: Option<String>,
    closing_after_search_save: bool,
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
        adopted: Option<TabTransfer>,
        ordinal: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (browser, browse_events) = browser::start();
        let (search, search_events) = search::start();
        let (shell, shell_events) = shell::start();
        let (presentation, presentation_events) = presentation::start();
        let (native, native_events) = native_menu::start();
        let address = cx.new(|cx| Input::new("フォルダーのパス", cx).with_composition_events());
        let query = cx.new(|cx| Input::new("検索", cx));
        let search_panel = search_panel::SearchPanel::new(window, cx);
        let name = cx.new(|cx| Input::new("名前", cx));
        let settings_panel = SettingsPanel::new(window, cx);
        let explorer_migration = explorer_migration::Migration::new(cx);
        let folder_picker = folder_picker::FolderPicker::new(window, cx);
        let navigation = NavigationPanel::new(window, cx);

        cx.subscribe_in(&address, window, Self::address_event)
            .detach();
        cx.on_focus_out(&address.read(cx).focus.clone(), window, |this, _, _, cx| {
            this.completion.invalidate();
            cx.notify();
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.completion.invalidate();
                this.finish_item_mode_paint();
                this.finish_column_resize(true, window, cx);
                this.cancel_marquee(window, cx);
                this.cancel_tab_drag(window, cx);
                if this.popup.is_some() {
                    this.dismiss_menu();
                }
                cx.notify();
            }
        })
        .detach();
        cx.subscribe_in(&query, window, Self::query_event).detach();
        cx.on_focus(&query.read(cx).focus.clone(), window, |this, _, _| {
            this.prepare_current_nested_search();
        })
        .detach();
        cx.subscribe_in(&name, window, Self::name_event).detach();
        Self::receive(browse_events, Self::browse_event, window, cx);
        Self::receive(search_events, Self::search_event, window, cx);
        Self::receive(shell_events, Self::shell_event, window, cx);
        Self::receive(presentation_events, Self::presentation_event, window, cx);
        Self::receive(native_events, Self::menu_event, window, cx);
        Self::receive(
            presentation::devices::subscribe(),
            |_, (), _, cx| cx.notify(),
            window,
            cx,
        );
        let _ = presentation.try_send(presentation::Request::KnownFolders);
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, app| {
            view.update(app, |this, cx| this.prepare_window_close(window, cx))
                .unwrap_or(true)
        });
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();

        let (mut tab, initial, direction) = adopted.map_or_else(
            || (Tab::new(1), initial, Navigation::Visit),
            |transfer| (transfer.tab, transfer.destination, transfer.direction),
        );
        tab.id = 1;
        tab.pending = None;
        let layout = layout::LayoutState::new(settings.0.0.borrow().appearance.pane_widths);
        let mut explorer = Self {
            tabs: vec![tab],
            tab_strip: ScrollHandle::new(),
            sidebar_scroll: ScrollHandle::default(),
            active: 0,
            ordinal,
            next_view: 2,
            home,
            settings,
            layout,
            details_columns: columns::DetailsColumns::default(),
            marquee: marquee::Selection::default(),
            address,
            completion: address::Completion::default(),
            query,
            search_panel,
            name,
            editor: None,
            list_focus: cx.focus_handle(),
            settings_panel,
            explorer_migration,
            folder_picker,
            menu_editor: MenuEditor::default(),
            browser,
            search,
            shell,
            presentation,
            native,
            known_folders: Vec::new(),
            shell_lists: HashMap::new(),
            assets: AssetCache::default(),
            panes: Panes::default(),
            loading_progress: cx.new(|_| loading::Indicator::default()),
            navigation,
            popup: None,
            shell_preview: None,
            active_menu: None,
            collapsed: HashSet::new(),
            address_edit: false,
            modal_settings: false,
            caption: String::new(),
            next_request: 1,
            status: None,
            closing_after_search_save: false,
            operation: None,
            operation_refreshes_places: false,
            recent_open: None,
            next_operation: 1,
            perf: std::env::var_os("ALTOVE_PERF").is_some(),
            fallback_to_home: false,
        };
        window.focus(&explorer.list_focus);
        explorer.navigate_to(0, initial, direction, cx);
        explorer.sync_address(cx);
        explorer.sync_query(cx);
        if ordinal == 1 {
            explorer.offer_explorer_migration(window, cx);
        }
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

    fn clear_workspace_click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal_settings
            || self.popup.is_some()
            || self.folder_picker.is_open()
            || self.explorer_migration.is_open()
        {
            return;
        }
        if std::mem::take(&mut self.address_edit) {
            self.completion.invalidate();
            self.completion.filled = None;
            self.sync_address(cx);
        }
        self.editor = None;
        self.current_mut().clear_selection();
        self.reset_selection_panes(cx);
        window.focus(&self.list_focus);
        cx.notify();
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
            self.search_panel.open = false;
            self.completion.invalidate();
            if !matches!(navigation, Navigation::Refresh)
                || self.tabs[index].location.as_ref() != Some(&location)
            {
                self.completion.filled = None;
            }
        }
        let viewport = (index == self.active && !matches!(navigation, Navigation::Refresh))
            .then(|| self.search_viewport())
            .flatten();
        let tab = &mut self.tabs[index];
        let search_departure = if !matches!(navigation, Navigation::Refresh)
            && tab
                .location
                .as_ref()
                .is_some_and(|current| current != &location)
        {
            tab.pending
                .as_ref()
                .and_then(|pending| pending.search_departure.clone())
                .or_else(|| {
                    let mut checkpoint = tab.search_checkpoint()?;
                    if viewport.is_some() {
                        checkpoint.viewport = viewport;
                    }
                    Some(checkpoint)
                })
        } else {
            None
        };
        tab.generation += 1;
        tab.search_run = None;
        tab.listing_refresh_pending = false;
        tab.warning = None;
        tab.pending = Some(Pending {
            location: location.clone(),
            navigation,
            preview: None,
            progress: loading::Work::new(loading::Kind::Folder, Instant::now(), None),
            changed: false,
            search_departure,
            reveal: None,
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
        let shortcuts = self
            .quick_access_locations()
            .into_iter()
            .map(|(path, name)| (path, name, true));
        let recent = prefs
            .recents
            .iter()
            .filter(|_| prefs.show_recents)
            .map(|path| {
                let path = path.path();
                let name = path.file_name().unwrap_or(path.as_os_str()).to_os_string();
                (path, name, false)
            });
        shortcuts
            .chain(recent)
            .filter_map(|(path, name, directory)| {
                if !seen.insert(path.clone()) {
                    return None;
                }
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

    fn browse_event(&mut self, event: browser::Event, window: &mut Window, cx: &mut Context<Self>) {
        if let browser::Event::Changed { view, path } = event {
            if let Some(index) = self.find_tab(view) {
                let tab = &mut self.tabs[index];
                if index == self.active
                    && tab.pending.is_none()
                    && tab.path() == Some(path.as_path())
                    && tab.recursive
                    && tab.is_searching()
                {
                    // A recursive watch also reports changes below the hidden
                    // folder listing. Keep its reload from cancelling search.
                    tab.listing_refresh_pending = true;
                    if tab.request_search_refresh() {
                        self.refresh_search_after_changes(window, cx);
                    }
                } else {
                    self.refresh(index, path, cx);
                }
            }
            return;
        }
        if let browser::Event::Progress { key, processed } = event {
            self.record_listing_progress(key, processed, cx);
            return;
        }
        let key = match &event {
            browser::Event::Preview { key, .. }
            | browser::Event::Finished { key, .. }
            | browser::Event::FolderSizes { key, .. }
            | browser::Event::Failed { key, .. } => *key,
            browser::Event::Changed { .. } | browser::Event::Progress { .. } => unreachable!(),
        };
        if key.view == folder_picker::VIEW_ID {
            self.folder_picker_event(event, key, cx);
            return;
        }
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
                        perf_sample("browse_preview", pending.progress.started, entries.len());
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
                let resume_completion = index == self.active
                    && self.address_edit
                    && self.tabs[index].pending.as_ref().is_some_and(|pending| {
                        matches!(pending.navigation, Navigation::Refresh)
                            && self.tabs[index].path() == Some(path.as_path())
                    });
                self.finish_listing(
                    index,
                    Location::Folder(path),
                    entries,
                    Arc::from([]),
                    warning,
                    cx,
                );
                if resume_completion && self.tabs[index].pending.is_none() {
                    self.schedule_address_completion(window, cx);
                }
            }
            browser::Event::Failed { path, message, .. } => {
                self.failed_listing(
                    index,
                    format!("{} を開けません · {message}", path.display()),
                    cx,
                );
            }
            browser::Event::Changed { .. } | browser::Event::Progress { .. } => unreachable!(),
        }
    }

    fn record_listing_progress(
        &mut self,
        key: RequestKey,
        processed: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.find_tab(key.view)
            && self.tabs[index].accepts(key)
            && let Some(pending) = &mut self.tabs[index].pending
            && pending.progress.record(processed)
            && index == self.active
        {
            cx.notify();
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
        let searching = tab.is_searching();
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
            self.details_columns.invalidate();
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
            perf_sample("browse_sorted", pending.progress.started, entries.len());
        }
        if moved && let Some(previous) = tab.history.get_mut(tab.position) {
            previous.search = pending.search_departure;
        }
        match pending.navigation {
            Navigation::Visit if moved => {
                tab.history.truncate(tab.position + 1);
                tab.history.push(location.clone().into());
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
            tab.search_spec.filter = search::Filter::default();
            tab.search_order = None;
            tab.clear_search_results();
            tab.search_error = None;
            tab.search_viewport = None;
            if matches!(pending.navigation, Navigation::History(_))
                && let Some(checkpoint) = tab
                    .history
                    .get(tab.position)
                    .and_then(|entry| entry.search.clone())
            {
                tab.restore_search(checkpoint);
            }
        }
        tab.location = Some(location.clone());
        tab.entries = entries;
        tab.virtual_entries = virtual_entries;
        tab.warning = warning;
        if !moved && !tab.is_searching() {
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
        if let Some(path) = pending.reveal {
            if let Some(name) = path.file_name()
                && let Some(row) = tab.entries.iter().position(|entry| entry.name == name)
            {
                tab.select(row, false, false, None);
                tab.scroll_to_cursor = true;
            } else {
                tab.warning = Some(format!("{} を一覧で選択できません", path.display()));
            }
        }
        let view = tab.id;
        if let Some(path) = location.path() {
            self.browser.watch(view, path.to_path_buf());
            if moved && index == self.active {
                search::prepare_saved_volume(path, self.listing_options(path));
                self.settings.remember_last_folder(path);
            }
        } else if moved {
            self.browser.close(view);
        }
        if index == self.active {
            self.fallback_to_home = false;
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
        if let Some(departure) = tab
            .pending
            .take()
            .and_then(|pending| pending.search_departure)
        {
            tab.scroll
                .0
                .borrow()
                .base_handle
                .set_offset(departure.vertical);
            tab.horizontal_scroll.set_offset(departure.horizontal);
        }
        tab.warning = Some(message);
        if index == self.active {
            self.sync_address(cx);
            self.schedule_search(cx);
        }
        cx.notify();
    }

    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        let listing_options = self.current().path().map(|path| self.listing_options(path));
        let cache_content = self.settings.0.0.borrow().cache_search_content;
        let tab = &mut self.tabs[self.active];
        if tab.listing_refresh_pending
            && (!tab.recursive || !tab.is_searching())
            && let Some(path) = tab.path().map(Path::to_path_buf)
        {
            self.refresh(self.active, path, cx);
            return;
        }
        tab.query_generation += 1;
        tab.search_run = None;
        tab.search_refresh_pending = false;
        tab.search_batch_seen = false;
        tab.search_disk_preview = false;
        if tab.pending.is_none()
            && tab.is_searching()
            && let Some(path) = tab.path()
            && let Some(listing_options) = listing_options
        {
            let root = path.to_path_buf();
            let total = (!tab.recursive).then_some(tab.entries.len());
            tab.search_run = Some(loading::Work::new(
                loading::Kind::Search,
                Instant::now(),
                total,
            ));
            self.search.request_with_spec(
                tab.key(),
                tab.query_generation,
                tab.query.clone(),
                tab.search_options,
                search::Spec {
                    cache_content,
                    ..tab.search_spec.clone()
                },
                root,
                tab.recursive,
                tab.entries.clone(),
                listing_options,
            );
        } else {
            self.search.cancel(tab.id);
        }
        cx.notify();
    }

    fn search_event(&mut self, event: search::Event, window: &mut Window, cx: &mut Context<Self>) {
        let (event, finished, disk_preview) = match event {
            search::Event::Progress {
                key,
                query_generation,
                processed,
            } => {
                if let Some(index) = self.find_tab(key.view)
                    && self.tabs[index].accepts_search(key, query_generation)
                    && let Some(run) = &mut self.tabs[index].search_run
                    && run.record(processed)
                    && index == self.active
                {
                    cx.notify();
                }
                return;
            }
            search::Event::ScopeChanged(root) => {
                self.search_scope_changed(&root, window, cx);
                return;
            }
            search::Event::Batch(event) => (event, false, false),
            search::Event::DiskBatch(event) => (event, false, true),
            search::Event::Finished(event) => (event, true, false),
        };
        let Some(index) = self.find_tab(event.key.view) else {
            return;
        };
        if !self.tabs[index].accepts_search(event.key, event.query_generation) {
            return;
        }
        // A restored or selected row might not be included in a provisional batch.
        if !finished
            && (!self.tabs[index].selected.is_empty() || self.tabs[index].search_viewport.is_some())
        {
            return;
        }
        let key = event.key;
        let generation = event.query_generation;
        let viewport = self.tabs[index].search_viewport.clone().or_else(|| {
            (index == self.active)
                .then(|| self.search_viewport())
                .flatten()
        });
        let tab = &mut self.tabs[index];
        tab.replace_search_results(event.entries);
        tab.search_previews = Arc::new(event.previews);
        tab.search_skipped = event.skipped;
        tab.search_viewport = viewport;
        tab.search_error = event.invalid_pattern;
        tab.search_coverage = event.coverage;
        tab.search_disk_preview = disk_preview;
        let first_visible = (finished || !tab.results.is_empty())
            && !std::mem::replace(&mut tab.search_batch_seen, true);
        let run = if finished {
            tab.search_run.take()
        } else {
            tab.search_run
        };
        let refresh = finished && tab.search_refresh_pending;
        #[cfg(feature = "search-perf")]
        let trace_this_query = self.perf && search::perf_requested_query(&tab.query);
        #[cfg(not(feature = "search-perf"))]
        let trace_this_query = self.perf;
        if trace_this_query && let Some(run) = run {
            if finished {
                let event = if tab.search_error.is_some() {
                    "search_invalid_pattern"
                } else {
                    "search_results"
                };
                perf_sample(event, run.started, tab.results.len());
            } else if first_visible {
                perf_sample("search_first_batch", run.started, tab.results.len());
            }
            if index == self.active && tab.search_error.is_none() && (first_visible || finished) {
                window.on_next_frame(move |window, cx| {
                    let Some(explorer) = window.root::<Explorer>().flatten() else {
                        return;
                    };
                    let tab = explorer.read(cx).current();
                    if !tab.accepts_search(key, generation) || tab.search_error.is_some() {
                        return;
                    }
                    if first_visible {
                        perf_sample("search_first_frame", run.started, tab.results.len());
                    }
                    if finished {
                        perf_sample("search_final_frame", run.started, tab.results.len());
                        #[cfg(feature = "search-perf")]
                        search::perf_ordered_digest(&tab.ranked_results);
                    }
                });
            }
        }
        if index == self.active {
            self.reset_selection_panes(cx);
            if refresh {
                self.refresh_search_after_changes(window, cx);
            }
        }
        if finished
            && self.settings.0.0.borrow().search_backend == SearchBackend::Mft
            && !search::mft_access_available()
        {
            cx.set_global(MftSetting::Unavailable);
            self.change_preferences(|prefs| prefs.search_backend = SearchBackend::Directory, cx);
        }
        cx.notify();
    }

    fn search_scope_changed(&mut self, root: &Path, window: &Window, cx: &mut Context<Self>) {
        let overlaps = |path: &Path| path.starts_with(root) || root.starts_with(path);
        let mut restart = false;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            for history in &mut tab.history {
                if history.location.path().is_some_and(overlaps)
                    && let Some(previous) = &mut history.search
                    && previous.recursive
                {
                    previous.invalidate_results();
                }
            }
            if tab.recursive && tab.is_searching() && tab.path().is_some_and(overlaps) {
                if let Some(previous) = tab
                    .pending
                    .as_mut()
                    .and_then(|pending| pending.search_departure.as_mut())
                {
                    previous.invalidate_results();
                }
                if index == self.active && tab.pending.is_none() {
                    restart = tab.request_search_refresh();
                } else {
                    tab.query_generation += 1;
                    tab.search_run = None;
                    tab.clear_search_results();
                    tab.clear_selection();
                    tab.search_viewport = None;
                }
            }
        }
        if restart {
            self.refresh_search_after_changes(window, cx);
        }
    }

    fn refresh_search_after_changes(&mut self, window: &Window, cx: &mut Context<Self>) {
        let key = self.current().key();
        let generation = self.current().query_generation;
        // Let the active query paint its confirmed results, then apply the
        // changes that arrived while it was running in a single refresh.
        cx.spawn_in(window, async move |view, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let _ = view.update_in(cx, |this, _, cx| {
                let tab = this.current();
                if tab.accepts_search(key, generation) && tab.search_refresh_pending {
                    this.schedule_search(cx);
                }
            });
        })
        .detach();
    }

    fn presentation_event(
        &mut self,
        event: presentation::Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            presentation::Event::ListProgress { token, processed } => {
                if let Some(&key) = self.shell_lists.get(&token) {
                    self.record_listing_progress(key, processed, cx);
                }
            }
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
                    let homes = self
                        .tabs
                        .iter()
                        .enumerate()
                        .filter(|(_, tab)| tab.destination() == Some(&Location::Home))
                        .map(|(index, _)| index)
                        .collect::<Vec<_>>();
                    for index in homes {
                        self.navigate_to(index, Location::Home, Navigation::Refresh, cx);
                    }
                }
                cx.notify();
            }
            presentation::Event::ExplorerMigration { token, result } => {
                self.explorer_migration_result(token, result, cx);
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
                if let Some(index) = self.completion.selected {
                    self.choose_address_completion(index, window, cx);
                    return;
                }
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
                let base = current.unwrap_or(&self.home);
                let path = current
                    .filter(|path| path.to_string_lossy() == text)
                    .map(Path::to_path_buf)
                    .or_else(|| self.completion.resolve(base, text));
                let Some(path) = path else {
                    self.status = Some("ドライブ名の後に \\ を指定してください".into());
                    cx.notify();
                    return;
                };
                window.focus(&self.list_focus);
                self.visit(path, cx);
            }
            InputEvent::Revert => {
                if !self.completion.candidates.is_empty() {
                    self.completion.invalidate();
                    cx.notify();
                    return;
                }
                self.address_edit = false;
                self.completion.filled = None;
                self.sync_address(cx);
                cx.notify();
                window.focus(&self.list_focus);
            }
            InputEvent::Changed => self.schedule_address_completion(window, cx),
        }
    }

    fn schedule_address_completion(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.completion.invalidate();
        cx.notify();
        let input = self.address.read(cx);
        if !self.address_edit
            || input.is_composing()
            || !input.focus.is_focused(window)
            || self.modal_settings
        {
            return;
        }
        let text = input.value().to_owned();
        let base = self.current().path().unwrap_or(&self.home);
        let Some((parent, query)) = self.completion.parent_and_query(base, &text) else {
            return;
        };
        let options = self.listing_options(&parent);
        let priority_paths = std::iter::once(self.home.clone())
            .chain(self.known_folders.iter().map(|folder| folder.path.clone()))
            .filter(|path| path.starts_with(&parent))
            .collect();
        let (response, results) = flume::bounded(2);
        let generation = self.completion.generation;
        let view_id = self.current().id;
        let cancel = Arc::new(AtomicBool::new(false));
        self.completion.cancel = Some(Arc::clone(&cancel));
        let request = address::Request {
            parent,
            query: query.to_owned(),
            priority_paths,
            options,
            cancel,
            response,
        };
        cx.spawn_in(window, async move |view, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            if request.cancel.load(Ordering::Relaxed) {
                return;
            }
            if cx.update(|_, app| address::enqueue(request, app)).is_err() {
                return;
            }
            while let Ok(batch) = results.recv_async().await {
                let finished = batch.finished;
                let applied = view.update_in(cx, |this, window, cx| {
                    let input = this.address.read(cx);
                    if this.completion.generation == generation
                        && this.current().id == view_id
                        && this.address_edit
                        && !this.modal_settings
                        && input.focus.is_focused(window)
                        && !input.is_composing()
                        && input.value() == text
                    {
                        if finished {
                            this.completion.cancel = None;
                        }
                        this.completion.update_candidates(batch.candidates);
                        cx.notify();
                        return true;
                    }
                    false
                });
                if finished || !matches!(applied, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn choose_address_completion(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self
            .completion
            .candidates
            .get(index)
            .map(|item| item.destination().to_path_buf())
        {
            window.focus(&self.list_focus);
            self.visit(path, cx);
        }
    }

    fn address_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.address.read(cx);
        if !self.address_edit
            || !input.focus.is_focused(window)
            || input.is_composing()
            || self.completion.candidates.is_empty()
        {
            return;
        }
        let len = self.completion.candidates.len();
        match key {
            "down" => {
                self.completion.selected = Some(
                    self.completion
                        .selected
                        .map_or(0, |index| (index + 1) % len),
                )
            }
            "up" => {
                self.completion.selected = Some(
                    self.completion
                        .selected
                        .map_or(len - 1, |index| (index + len - 1) % len),
                )
            }
            "tab" => {
                let path = self.completion.candidates[self.completion.selected.unwrap_or(0)]
                    .destination()
                    .to_path_buf();
                let mut text = path.to_string_lossy().into_owned();
                if !text.ends_with(['\\', '/']) {
                    text.push('\\');
                }
                self.completion.filled = Some((text.clone(), path));
                self.address.update(cx, |input, cx| input.set(text, cx));
                self.schedule_address_completion(window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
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
                    self.restart_search(cx);
                }
            }
            InputEvent::Revert => {
                let tab = self.current_mut();
                tab.query.clear();
                tab.search_spec.filter = search::Filter::default();
                tab.search_order = None;
                tab.clear_search_results();
                tab.search_error = None;
                tab.search_viewport = None;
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
            self.current().scroll_wheel.cancel_animation();
            self.dismiss_menu();
            self.popup = None;
            self.search_panel.open = false;
            self.search.cancel(self.current().id);
            self.current_mut().search_run = None;
            self.active = index;
            self.editor = None;
            self.address_edit = false;
            self.completion.invalidate();
            self.completion.filled = None;
            self.reset_selection_panes(cx);
            self.sync_address(cx);
            self.sync_query(cx);
            if self.current().pending.is_none()
                && let Some(path) = self.current().path()
            {
                search::prepare_saved_volume(path, self.listing_options(path));
            }
            self.schedule_search(cx);
        }
        self.tab_strip.scroll_to_item(index);
        window.focus(&self.list_focus);
        cx.notify();
    }

    fn click_address(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mode = self.settings.0.0.borrow().address_click;
        self.edit_address(mode, window, cx);
    }

    fn edit_address(&mut self, mode: AddressClick, window: &mut Window, cx: &mut Context<Self>) {
        self.address_edit = true;
        self.completion.invalidate();
        self.completion.filled = None;
        self.sync_address(cx);
        window.focus(&self.address.read(cx).focus);
        if mode == AddressClick::SelectAll {
            self.address.update(cx, Input::select_all);
        }
        cx.notify();
    }

    fn set_recursive(&mut self, recursive: bool, cx: &mut Context<Self>) {
        let tab = self.current_mut();
        if tab.recursive != recursive {
            tab.recursive = recursive;
            if recursive {
                self.prepare_current_nested_search();
            }
            self.restart_search(cx);
        }
    }

    fn prepare_current_nested_search(&self) {
        let tab = self.current();
        if tab.recursive
            && tab.pending.is_none()
            && let Some(path) = tab.path()
        {
            search::prepare_nested(path.to_path_buf(), self.listing_options(path));
        }
    }

    fn restart_search(&mut self, cx: &mut Context<Self>) {
        let tab = self.current_mut();
        if !tab.is_searching() {
            tab.search_order = None;
        }
        tab.clear_search_results();
        tab.search_error = None;
        tab.search_viewport = None;
        tab.clear_selection();
        tab.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.reset_selection_panes(cx);
        self.schedule_search(cx);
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
                ItemId::File(path) => shell::PropertyItem::File(path),
                ItemId::Shell(pidl) => shell::PropertyItem::Shell(pidl),
            })
            .or_else(|| {
                self.current()
                    .selected
                    .is_empty()
                    .then(|| self.current().path())
                    .flatten()
                    .map(|path| shell::PropertyItem::File(path.to_path_buf()))
            });
        if let Some(item) = action {
            self.submit(shell::Action::Properties(vec![item]), window, cx);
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

    fn native_drag(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if paths.is_empty()
            || self.operation.is_some()
            || self.current().pending.is_some()
            || !cx.stop_active_drag(window)
        {
            return;
        }
        let owner = owner_hwnd(window);
        cx.spawn(async move |view, app| {
            // The Shell pumps window messages without holding a GPUI context borrow.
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
        tab: Option<TabTransfer>,
        placement: Option<RECT>,
        cx: &mut Context<Self>,
    ) -> bool {
        match open_window(
            location,
            self.home.clone(),
            self.settings.clone(),
            tab,
            placement,
            cx,
        ) {
            Ok(_) => true,
            Err(error) => {
                self.status = Some(format!("新しいウィンドウを開けません · {error}"));
                cx.notify();
                false
            }
        }
    }

    fn add_tab(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.append_tab();
        self.switch_to(index, window, cx);
        self.visit_location(location, cx);
    }

    fn add_background_tab(&mut self, location: Location, cx: &mut Context<Self>) {
        let index = self.append_tab();
        self.navigate_to(index, location, Navigation::Visit, cx);
    }

    fn append_tab(&mut self) -> usize {
        let index = self.tabs.len();
        self.tabs.push(Tab::new(self.next_view));
        self.next_view += 1;
        index
    }

    fn duplicate_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(index).map(Tab::transfer) {
            self.adopt_tab(tab, None, window, cx);
        }
    }

    fn move_tab_to_window(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.detach_tab(index, None, window, cx);
    }

    fn detach_tab(
        &mut self,
        index: usize,
        drop: Option<POINT>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_transfer_tabs() {
            return;
        }
        if let Some(tab) = self.tabs.get(index).map(Tab::transfer) {
            let location = tab.destination.clone();
            let placement = window_chrome::new_window_bounds(window, drop);
            if self.spawn_window(location, Some(tab), placement, cx) {
                self.close_tab(index, window, cx);
            }
        }
    }

    fn adopt_tab(
        &mut self,
        tab: TabTransfer,
        target: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (index, location, direction) = self.insert_tab(tab, target);
        self.switch_to(index, window, cx);
        self.navigate_to(index, location, direction, cx);
    }

    fn insert_tab(
        &mut self,
        transfer: TabTransfer,
        target: Option<u64>,
    ) -> (usize, Location, Navigation) {
        let TabTransfer {
            mut tab,
            destination,
            direction,
        } = transfer;
        tab.id = self.next_view;
        self.next_view += 1;
        tab.pending = None;
        let index = target
            .and_then(|id| self.find_tab(id))
            .unwrap_or(self.tabs.len());
        self.tabs.insert(index, tab);
        self.active += usize::from(index <= self.active);
        (index, destination, direction)
    }

    fn can_transfer_tabs(&self) -> bool {
        !self.modal_settings && self.operation.is_none() && !self.native_command_running()
    }

    fn receive_tab(
        &mut self,
        drag: TabDrag,
        target: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        tab_drop::forget_tab_drag(drag, cx);
        if !self.can_transfer_tabs() {
            return;
        }
        if drag.window == Window::window_handle(window) {
            let Some(from) = self.find_tab(drag.tab) else {
                return;
            };
            let to = target
                .and_then(|id| self.find_tab(id))
                .unwrap_or(self.tabs.len());
            let to = to - usize::from(to > from);
            if from != to {
                let started = Instant::now();
                let selected = self.current().id;
                let tab = self.tabs.remove(from);
                self.tabs.insert(to, tab);
                self.active = self.find_tab(selected).unwrap_or(0);
                self.tab_strip.scroll_to_item(self.active);
                if self.perf {
                    perf_sample("tab_reorder", started, self.tabs.len());
                }
                cx.notify();
            }
        } else if let Some(source) = drag.window.downcast::<Self>()
            && let Ok(Some(tab)) = source.update(cx, |this, _, _| {
                let index = this.find_tab(drag.tab)?;
                this.can_transfer_tabs()
                    .then(|| this.tabs[index].transfer())
            })
        {
            self.adopt_tab(tab, target, window, cx);
            let _ = source.update(cx, |this, source_window, cx| {
                if let Some(index) = this.find_tab(drag.tab) {
                    this.close_tab(index, source_window, cx);
                }
            });
        }
    }

    fn merge_windows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let started = Instant::now();
        let destination = Window::window_handle(window);
        let sources = cx
            .windows()
            .into_iter()
            .filter(|handle| *handle != destination)
            .filter_map(|handle| handle.downcast::<Self>())
            .collect::<Vec<_>>();
        if sources.is_empty() {
            return;
        }
        let expected_sources = sources.len();
        let mut transfers = Vec::with_capacity(expected_sources);
        for source in sources {
            if !self.can_transfer_tabs() {
                break;
            }
            let Ok(Some((ordinal, tabs))) = source.update(cx, |this, _, _| {
                this.can_transfer_tabs().then(|| {
                    (
                        this.ordinal,
                        this.tabs.iter().map(Tab::transfer).collect::<Vec<_>>(),
                    )
                })
            }) else {
                break;
            };
            transfers.push((ordinal, source, tabs));
        }
        if transfers.len() != expected_sources {
            self.status = Some("操作が完了してからウィンドウをまとめてください".into());
            cx.notify();
            return;
        }
        transfers.sort_by_key(|(ordinal, _, _)| *ordinal);
        for (_, source, tabs) in transfers {
            for tab in tabs {
                let (index, location, direction) = self.insert_tab(tab, None);
                self.navigate_to(index, location, direction, cx);
            }
            let _ = source.update(cx, |this, source_window, _| {
                this.dismiss_menu();
                source_window.remove_window();
            });
        }
        self.status = None;
        window.focus(&self.list_focus);
        if self.perf {
            perf_sample("merge_tabs", started, self.tabs.len());
        }
        cx.notify();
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

    fn item_sort(&self) -> Option<(Column, bool)> {
        let tab = self.current();
        if tab.is_searching() {
            tab.search_order
        } else {
            let view = self.view(tab);
            Some((view.sort, view.descending))
        }
    }

    fn set_item_sort(&mut self, order: Option<(Column, bool)>, cx: &mut Context<Self>) {
        if self.current().is_searching() {
            if self.current().search_order == order || self.current().pending.is_some() {
                return;
            }
            let viewport = (self.current().scroll.0.borrow().base_handle.offset().y < px(0.))
                .then(|| self.search_viewport())
                .flatten();
            let tab = self.current_mut();
            tab.search_order = order;
            tab.replace_search_results(tab.ranked_results.clone());
            tab.search_viewport = viewport;
            self.reset_selection_panes(cx);
            cx.notify();
        } else if let Some((column, descending)) = order {
            self.apply_view(
                |view| {
                    view.sort = column;
                    view.descending = descending;
                },
                cx,
            );
        }
    }

    fn column_sort(&mut self, column: Column, cx: &mut Context<Self>) {
        let descending = self
            .item_sort()
            .is_some_and(|(current, descending)| current == column && !descending);
        self.set_item_sort(Some((column, descending)), cx);
    }

    fn use_group(&mut self, group: &str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(group) {
            self.collapsed.insert(group.to_owned());
            self.current_mut().clear_selection();
            self.reset_selection_panes(cx);
        }
        cx.notify();
    }

    fn select_search_backend(
        &mut self,
        backend: SearchBackend,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if *cx.global::<MftSetting>() == MftSetting::Requesting
            || self.settings.0.0.borrow().search_backend == backend
        {
            return;
        }
        if backend == SearchBackend::Directory || search::mft_access_available() {
            cx.set_global(MftSetting::Idle);
            self.change_preferences(|prefs| prefs.search_backend = backend, cx);
            return;
        }

        cx.set_global(MftSetting::Requesting);
        cx.refresh_windows();
        let owner = owner_hwnd(window);
        let access = cx
            .background_executor()
            .spawn(async move { search::request_mft_access(owner) });
        cx.spawn(async move |_, cx| {
            let granted = access.await && search::mft_access_available();
            let (backend, status) = if granted {
                (SearchBackend::Mft, MftSetting::Idle)
            } else {
                (SearchBackend::Directory, MftSetting::Denied)
            };
            let _ = cx.update(|app| {
                app.set_global(status);
                for window in app.windows() {
                    if let Some(explorer) = window.downcast::<Self>()
                        && explorer
                            .update(app, |this, _, cx| {
                                this.change_preferences(|prefs| prefs.search_backend = backend, cx);
                            })
                            .is_ok()
                    {
                        break;
                    }
                }
                #[cfg(feature = "ui-test-visuals")]
                if !granted
                    && std::env::var_os("ALTOVE_TEST_DENY_MFT_UAC").as_deref() == Some("1".as_ref())
                {
                    eprintln!("altove_test mft_uac_denial_applied");
                }
                app.refresh_windows();
            });
        })
        .detach();
    }

    fn change_preferences(&mut self, patch: impl FnOnce(&mut Preferences), cx: &mut Context<Self>) {
        let before = self.settings.0.0.borrow().clone();
        self.settings.change(patch);
        let (memory_mib, watch_after_exit, search_backend) = {
            let after = self.settings.0.0.borrow();
            (
                after.search_index_memory_mib,
                after.watch_search_after_exit,
                after.search_backend,
            )
        };
        if before.search_index_memory_mib != memory_mib {
            search::set_index_memory_mib(memory_mib);
        }
        if before.watch_search_after_exit != watch_after_exit {
            search::set_resident_watch(watch_after_exit);
        }
        if before.search_backend != search_backend {
            search::set_backend(search_backend);
        }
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
        let app_icon = after.appearance.app_icon;
        let search_storage_changed = before.cache_search_content != after.cache_search_content;
        let search_index_memory_changed =
            before.search_index_memory_mib != after.search_index_memory_mib;
        let search_backend = after.search_backend;
        let search_backend_changed = before.search_backend != search_backend;
        let visibility =
            before.show_hidden != after.show_hidden || before.show_system != after.show_system;
        let home = before.quick_access() != after.quick_access()
            || before.recents != after.recents
            || before.show_recents != after.show_recents;
        let current_path = self.current().path();
        let old_group = current_path
            .map_or(&before.default_view, |path| before.view(path))
            .group;
        let new_group = current_path
            .map_or(&after.default_view, |path| after.view(path))
            .group;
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
        if app_icon != before.appearance.app_icon {
            self.reconcile_app_icon_settings(app_icon, cx);
        }
        if old_group != new_group {
            self.collapsed.clear();
        }
        self.reset_selection_panes(cx);
        for (index, location) in locations {
            if let Location::Folder(path) = location {
                self.refresh(index, path, cx);
            } else {
                self.navigate_to(index, location, Navigation::Refresh, cx);
            }
        }
        let tab = self.current();
        if tab.is_searching() {
            if search_backend_changed
                && tab.recursive
                && tab.search_spec.target == search::Target::Name
                && (search_backend == SearchBackend::Mft || tab.search_run.is_some())
            {
                self.restart_search(cx);
            } else if search_index_memory_changed && tab.recursive
                || search_storage_changed && tab.search_spec.target == search::Target::Content
            {
                self.schedule_search(cx);
            }
        }
    }

    fn dispatch(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        if self.folder_picker.is_open() || self.explorer_migration.is_open() {
            return;
        }
        if command == Command::ClearSelection
            && (self.finish_column_resize(true, window, cx)
                || self.cancel_marquee(window, cx)
                || self.cancel_tab_drag(window, cx))
        {
            return;
        }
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
                    && let Some(location) = tab
                        .history
                        .get(position)
                        .map(|entry| entry.location.clone())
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
                        .map(|entry| entry.location.clone()),
                    Some(Location::ThisPc | Location::Network | Location::RecycleBin) => {
                        Some(Location::Home)
                    }
                    _ => None,
                };
                if let Some(parent) = parent {
                    self.visit_location(parent, cx);
                }
            }
            Refresh => {
                if let Some(path) = self.current().path() {
                    search::invalidate_scope(path);
                }
                self.refresh_current(cx);
            }
            ChooseFolder => self.choose(window, cx),
            FocusAddress => self.edit_address(AddressClick::SelectAll, window, cx),
            Settings => self.toggle_settings(window, cx),
            ToggleNavigationPane | ToggleDetailsPane | TogglePreviewPane => {
                self.toggle_pane_preference(command, cx)
            }
            FocusSearch => {
                self.search_panel.open = false;
                window.focus(&self.query.read(cx).focus);
                self.query.update(cx, Input::select_all);
                cx.notify();
            }
            NewTab => self.add_tab(self.current_location(), window, cx),
            NewWindow => {
                let placement = window_chrome::new_window_bounds(window, None);
                self.spawn_window(self.current_location(), None, placement, cx);
            }
            MergeWindows => self.merge_windows(window, cx),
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
                if self.finish_splitter(true, cx) {
                    return;
                }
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

    fn close_other_tabs(&mut self, keep: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.find_tab(keep) else {
            return;
        };
        self.switch_to(index, window, cx);
        for other in (0..self.tabs.len()).rev().filter(|other| *other != index) {
            self.close_tab(other, window, cx);
        }
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs.len() == 1 {
            if self.prepare_window_close(window, cx) {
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
            self.finish_item_mode_paint();
            return true;
        }
        self.status = Some("実行中のファイル操作が完了するまで待ってください".into());
        cx.notify();
        false
    }

    fn prepare_window_close(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if self.closing_after_search_save || !self.can_close(cx) {
            return false;
        }
        if cx.windows().len() != 1 || !search::saving_disk_index() {
            return true;
        }
        self.closing_after_search_save = true;
        self.dismiss_menu();
        self.status = Some("検索索引を保存中…".into());
        cx.notify();
        // GPUI stops the Windows event loop when the last native window closes.
        // Keep that window alive until the queued transaction can finish.
        let timeout = if self.settings.0.0.borrow().watch_search_after_exit {
            Duration::from_secs(35)
        } else {
            Duration::from_secs(8)
        };
        let saved = cx
            .background_executor()
            .spawn(async move { search::flush_disk_index(timeout) });
        cx.spawn_in(window, async move |view, cx| {
            let _ = saved.await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.closing_after_search_save = false;
                if this.can_close(cx) {
                    this.dismiss_menu();
                    window.remove_window();
                }
            });
        })
        .detach();
        false
    }
}

fn should_start_native_drag(window: &Window) -> bool {
    let owner = HWND(owner_hwnd(window) as *mut _);
    if owner.is_invalid() || unsafe { GetCapture() } != owner {
        return false;
    }
    let position = window.mouse_position();
    let scale = window.scale_factor();
    let mut pointer = POINT {
        x: (f32::from(position.x) * scale).round() as i32,
        y: (f32::from(position.y) * scale).round() as i32,
    };
    window.modifiers().alt
        || (unsafe { ClientToScreen(owner, &mut pointer) }.as_bool()
            && unsafe { GetAncestor(WindowFromPoint(pointer), GA_ROOT) } != owner)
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

    #[test]
    fn moving_a_loading_tab_preserves_history_and_restarts_its_destination() {
        let mut tab = Tab::new(42);
        tab.location = Some(Location::ThisPc);
        tab.history = vec![Location::Home.into(), Location::ThisPc.into()];
        tab.position = 1;
        tab.query = "持ち越す".into();
        tab.pending = Some(Pending {
            location: Location::Home,
            navigation: Navigation::History(0),
            preview: Some(Arc::from([])),
            progress: loading::Work::new(loading::Kind::Folder, Instant::now(), None),
            changed: false,
            search_departure: None,
            reveal: None,
        });
        let moved = tab.transfer();
        assert_eq!(moved.destination, Location::Home);
        assert!(matches!(moved.direction, Navigation::History(0)));
        assert_eq!(moved.tab.location, Some(Location::ThisPc));
        assert_eq!(moved.tab.history, tab.history);
        assert_eq!(moved.tab.position, 1);
        assert_eq!(moved.tab.query, tab.query);
        assert!(moved.tab.pending.is_none());
    }

    #[test]
    fn search_checkpoint_preserves_selection_options_and_scroll() {
        use gpui::point;

        let mut tab = Tab::new(1);
        let root = PathBuf::from(r"C:\history-fixture");
        tab.location = Some(Location::Folder(root.clone()));
        assert!(tab.search_checkpoint().is_none());
        tab.query = r"cat\.txt".into();
        tab.search_options = search::Options {
            match_case: true,
            whole_word: true,
            regex: true,
        };
        tab.search_spec = search::Spec {
            target: search::Target::Content,
            filter: search::Filter {
                extension: Some("txt".into()),
                ..search::Filter::default()
            },
            cp932: true,
            ..search::Spec::default()
        };
        tab.recursive = true;
        let path = root.join("cat.txt");
        tab.search_order = Some((Column::Size, true));
        tab.replace_search_results(Arc::from([Entry::new(
            path.clone(),
            "cat.txt".into(),
            browser::EntryKind::File,
        )]));
        tab.search_previews = Arc::new(HashMap::from([(
            path.clone(),
            search::Preview {
                location: "行 5".into(),
                snippet: "cat.txt".into(),
            },
        )]));
        tab.search_skipped = 2;
        tab.selected.insert(ItemId::File(path));
        tab.cursor = Some(0);
        tab.anchor = Some(0);
        tab.scroll
            .0
            .borrow()
            .base_handle
            .set_offset(point(px(0.), px(-72.)));
        tab.horizontal_scroll.set_offset(point(px(-19.), px(0.)));
        let checkpoint = tab.search_checkpoint().unwrap();

        let mut restored = Tab::new(2);
        restored.location = tab.location.clone();
        restored.restore_search(checkpoint.clone());
        assert_eq!(restored.search_checkpoint(), Some(checkpoint));
        assert!(Arc::ptr_eq(&restored.results, &tab.results));
        assert!(Arc::ptr_eq(&restored.search_previews, &tab.search_previews));
    }

    #[test]
    fn search_filter_only_applies_to_names_and_paths_not_content() {
        let mut tab = Tab::new(1);
        assert!(!tab.is_searching());
        tab.search_spec.filter.extension = Some("txt".into());
        assert!(tab.is_searching());
        tab.search_spec.target = search::Target::Path;
        assert!(tab.is_searching());
        tab.search_spec.target = search::Target::Content;
        assert!(!tab.is_searching());
        tab.query = "検索語".into();
        assert!(tab.is_searching());
    }

    #[test]
    fn search_sort_keeps_ranked_results_and_remaps_selection_by_path() {
        use browser::EntryKind::{Directory, File};

        let mut tab = Tab::new(1);
        let root = PathBuf::from(r"C:\search-fixture");
        let entry = |name: &str, kind| Entry::new(root.join(name), name.into(), kind);
        let ranked: Arc<[Entry]> = Arc::from([
            entry("report10.txt", File),
            entry("report20", Directory),
            entry("report2.txt", File),
        ]);
        tab.replace_search_results(ranked.clone());
        let selected = ItemId::File(root.join("report10.txt"));
        tab.selected.insert(selected.clone());
        tab.cursor = Some(0);
        tab.anchor = Some(0);

        tab.search_order = Some((Column::Name, false));
        tab.replace_search_results(ranked.clone());
        let names = |tab: &Tab| {
            tab.results
                .iter()
                .map(|entry| entry.name.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&tab), ["report2.txt", "report10.txt", "report20"]);
        assert_eq!((tab.cursor, tab.anchor), (Some(1), Some(1)));
        assert!(tab.selected.contains(&selected));

        tab.search_order = Some((Column::Name, true));
        tab.replace_search_results(ranked.clone());
        assert_eq!(names(&tab), ["report20", "report10.txt", "report2.txt"]);

        let refreshed: Arc<[Entry]> =
            Arc::from([entry("report2.txt", File), entry("report10.txt", File)]);
        tab.replace_search_results(refreshed.clone());
        assert_eq!(names(&tab), ["report10.txt", "report2.txt"]);
        assert_eq!((tab.cursor, tab.anchor), (Some(0), Some(0)));

        tab.search_order = None;
        tab.replace_search_results(refreshed.clone());
        assert!(Arc::ptr_eq(&tab.results, &refreshed));
        assert_eq!((tab.cursor, tab.anchor), (Some(1), Some(1)));
        assert!(tab.selected.contains(&selected));
    }
}
