use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    Action, App, ClickEvent, Context, Entity, FocusHandle, KeyBinding, PathPromptOptions,
    ScrollStrategy, UniformListScrollHandle, Window, div, prelude::*, px, rgb, uniform_list,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
    browser::{self, Browser, Entry, EntryKind, RequestKey},
    index::{self, IndexService, RootState, RootView},
    input::{Input, InputEvent},
    search::{self, Search, SearchSource},
    shell::{self, Shell},
};

const TAB_LIMIT: usize = 16;
const BG: u32 = 0xf0f4f4;
const INK: u32 = 0x182d35;
const MUTED: u32 = 0x50636d;
const BORDER: u32 = 0xd9e3e5;
const ACCENT: u32 = 0x00665e;
const SELECTED: u32 = 0xd5efea;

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
    CloseTab,
    NextTab,
    PreviousTab,
    Activate,
    OpenParent,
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
    ]);
}

#[derive(Clone, Copy)]
enum Navigation {
    Visit,
    History(usize),
    Refresh,
}

struct Pending {
    path: PathBuf,
    navigation: Navigation,
    preview: Option<Arc<[Entry]>>,
    started: Instant,
    changed: bool,
}

struct Tab {
    id: u64,
    generation: u64,
    pending: Option<Pending>,
    path: Option<PathBuf>,
    history: Vec<PathBuf>,
    position: usize,
    entries: Arc<[Entry]>,
    query: String,
    query_generation: u64,
    search_started: Option<Instant>,
    search_refresh: bool,
    scope: Option<PathBuf>,
    results: Arc<[Entry]>,
    selected: HashSet<PathBuf>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    scroll: UniformListScrollHandle,
    warning: Option<String>,
}

impl Tab {
    fn new(id: u64) -> Self {
        Self {
            id,
            generation: 0,
            pending: None,
            path: None,
            history: Vec::new(),
            position: 0,
            entries: Arc::from([]),
            query: String::new(),
            query_generation: 0,
            search_started: None,
            search_refresh: false,
            scope: None,
            results: Arc::from([]),
            selected: HashSet::new(),
            cursor: None,
            anchor: None,
            scroll: UniformListScrollHandle::new(),
            warning: None,
        }
    }

    fn key(&self) -> RequestKey {
        RequestKey {
            view: self.id,
            generation: self.generation,
        }
    }

    fn accepts(&self, key: RequestKey) -> bool {
        self.key() == key
    }

    fn accepts_search(&self, key: RequestKey, query_generation: u64) -> bool {
        self.accepts(key) && self.query_generation == query_generation
    }

    fn displayed(&self) -> &[Entry] {
        if let Some(preview) = self
            .pending
            .as_ref()
            .and_then(|pending| pending.preview.as_deref())
        {
            preview
        } else if !self.query.trim().is_empty() {
            &self.results
        } else if self.scope.is_some() {
            &[]
        } else {
            &self.entries
        }
    }

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.cursor = None;
        self.anchor = None;
    }

    fn select(&mut self, row: usize, extend: bool, toggle: bool) {
        let Some(entry) = self.displayed().get(row) else {
            return;
        };
        if extend {
            let anchor = self.anchor.unwrap_or(row).min(self.displayed().len() - 1);
            let selection: HashSet<_> = self.displayed()[row.min(anchor)..=row.max(anchor)]
                .iter()
                .map(|entry| entry.path.clone())
                .collect();
            if toggle {
                self.selected.extend(selection);
            } else {
                self.selected = selection;
            }
            self.anchor = Some(anchor);
        } else {
            let path = entry.path.clone();
            if toggle {
                if !self.selected.remove(&path) {
                    self.selected.insert(path);
                }
            } else {
                self.selected.clear();
                self.selected.insert(path);
            }
            self.anchor = Some(row);
        }
        self.cursor = Some(row);
    }

    fn selected_entry(&self) -> Option<&Entry> {
        if self.pending.is_some() || self.selected.len() != 1 {
            return None;
        }
        self.cursor
            .and_then(|row| self.displayed().get(row))
            .filter(|entry| self.selected.contains(&entry.path))
            .or_else(|| {
                self.displayed()
                    .iter()
                    .find(|entry| self.selected.contains(&entry.path))
            })
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        if self.pending.is_some() {
            return Vec::new();
        }
        self.selected.iter().cloned().collect()
    }

    fn folder_for_operation(&self) -> Option<&Path> {
        if self.pending.is_some() || self.scope.is_some() {
            return None;
        }
        self.path.as_deref()
    }
}

enum NameEdit {
    NewFolder(PathBuf),
    Rename(PathBuf),
}

pub struct Explorer {
    tabs: Vec<Tab>,
    active: usize,
    next_view: u64,
    home: PathBuf,
    address: Entity<Input>,
    query: Entity<Input>,
    name: Entity<Input>,
    editor: Option<NameEdit>,
    list_focus: FocusHandle,
    browser: Browser,
    search: Search,
    index: IndexService,
    shell: Shell,
    roots: Vec<RootView>,
    status: Option<String>,
    operation: Option<u64>,
    next_operation: u64,
    perf: bool,
}

impl Explorer {
    pub fn new(
        initial: Option<PathBuf>,
        home: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (browser, browse_events) = browser::start();
        let (search, search_events) = search::start();
        let (index, index_events) = index::start();
        let (shell, shell_events) = shell::start();
        let address = cx.new(|cx| Input::new("フォルダーのパス", cx));
        let query = cx.new(|cx| Input::new("名前で検索", cx));
        let name = cx.new(|cx| Input::new("名前", cx));

        cx.subscribe_in(&address, window, Self::address_event)
            .detach();
        cx.subscribe_in(&query, window, Self::query_event).detach();
        cx.subscribe_in(&name, window, Self::name_event).detach();
        Self::receive(browse_events, Self::browse_event, window, cx);
        Self::receive(search_events, Self::search_event, window, cx);
        Self::receive(index_events, Self::index_event, window, cx);
        Self::receive(shell_events, Self::shell_event, window, cx);
        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |_, app| {
            view.update(app, |this, cx| this.can_close(cx))
                .unwrap_or(true)
        });

        let mut explorer = Self {
            tabs: vec![Tab::new(1)],
            active: 0,
            next_view: 2,
            home,
            address,
            query,
            name,
            editor: None,
            list_focus: cx.focus_handle(),
            browser,
            search,
            index,
            shell,
            roots: Vec::new(),
            status: None,
            operation: None,
            next_operation: 1,
            perf: std::env::var_os("ALTOVE_PERF").is_some(),
        };
        window.focus(&explorer.list_focus);
        let path = initial.unwrap_or_else(|| explorer.home.clone());
        explorer.address.update(cx, |input, cx| {
            input.set(path.to_string_lossy().into_owned(), cx)
        });
        explorer.navigate(0, path, Navigation::Visit, cx);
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
        let tab = self.current();
        let path = tab
            .pending
            .as_ref()
            .map(|pending| &pending.path)
            .or(tab.path.as_ref());
        let text = path
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.address.update(cx, |input, cx| input.set(text, cx));
    }

    fn sync_query(&self, cx: &mut Context<Self>) {
        let text = self.current().query.clone();
        self.query.update(cx, |input, cx| input.set(text, cx));
    }

    fn navigate(
        &mut self,
        tab_index: usize,
        path: PathBuf,
        navigation: Navigation,
        cx: &mut Context<Self>,
    ) {
        let previous = self.tabs[tab_index].id;
        self.search.cancel(previous);
        let tab = &mut self.tabs[tab_index];
        tab.generation += 1;
        tab.search_started = None;
        tab.search_refresh = false;
        tab.warning = None;
        tab.pending = Some(Pending {
            path: path.clone(),
            navigation,
            preview: None,
            started: Instant::now(),
            changed: false,
        });
        self.browser.request(tab.key(), path);
        cx.notify();
    }

    fn visit(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.status = None;
        self.editor = None;
        self.navigate(self.active, path, Navigation::Visit, cx);
        self.sync_address(cx);
    }

    fn refresh(&mut self, tab_index: usize, path: PathBuf, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[tab_index];
        if let Some(pending) = &mut tab.pending {
            if pending.path == path {
                pending.changed = true;
            }
        } else if tab.path.as_ref() == Some(&path) {
            self.navigate(tab_index, path, Navigation::Refresh, cx);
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
            | browser::Event::Failed { key, .. } => *key,
            browser::Event::Changed { .. } => unreachable!(),
        };
        let Some(i) = self.find_tab(key.view) else {
            return;
        };
        if !self.tabs[i].accepts(key) || self.tabs[i].pending.is_none() {
            return;
        }
        let tab = &mut self.tabs[i];
        match event {
            browser::Event::Preview { path, entries, .. } => {
                if let Some(pending) = &mut tab.pending
                    && pending.path == path
                    && !matches!(pending.navigation, Navigation::Refresh)
                {
                    if self.perf {
                        perf_sample("browse_preview", pending.started, entries.len());
                    }
                    pending.preview = Some(entries);
                }
            }
            browser::Event::Finished {
                path,
                entries,
                warning,
                ..
            } => {
                let pending = tab.pending.take().expect("checked above");
                let moved = tab.path.as_ref() != Some(&path);
                if self.perf {
                    perf_sample("browse_sorted", pending.started, entries.len());
                }
                match pending.navigation {
                    Navigation::Visit if moved => {
                        tab.history.truncate(tab.position + 1);
                        tab.history.push(path.clone());
                        tab.position = tab.history.len() - 1;
                    }
                    Navigation::History(position) => tab.position = position,
                    _ => {}
                }
                if moved {
                    tab.clear_selection();
                    tab.scroll = UniformListScrollHandle::new();
                    tab.query.clear();
                    tab.scope = None;
                    tab.results = Arc::from([]);
                } else if tab.query.trim().is_empty() && tab.scope.is_none() {
                    let cursor_path = tab
                        .cursor
                        .and_then(|row| tab.entries.get(row))
                        .map(|entry| &entry.path);
                    tab.cursor = cursor_path
                        .and_then(|path| entries.iter().position(|entry| &entry.path == path));
                    tab.anchor = tab.cursor;
                    if !tab.selected.is_empty() {
                        let mut existing = HashSet::with_capacity(tab.selected.len());
                        for entry in entries.iter() {
                            if tab.selected.remove(&entry.path) {
                                existing.insert(entry.path.clone());
                            }
                        }
                        tab.selected = existing;
                    }
                }
                tab.path = Some(path.clone());
                tab.entries = entries;
                tab.warning = warning;
                if moved {
                    self.browser.watch(key.view, path.clone());
                }
                if i == self.active {
                    if !matches!(pending.navigation, Navigation::Refresh) {
                        self.sync_address(cx);
                        self.sync_query(cx);
                    }
                    if pending.changed {
                        self.refresh(i, path, cx);
                    } else {
                        self.schedule_search(cx);
                    }
                } else if pending.changed {
                    self.refresh(i, path, cx);
                }
            }
            browser::Event::Failed { path, message, .. } => {
                tab.pending = None;
                tab.warning = Some(format!("{} を開けません · {message}", path.display()));
                if i == self.active && self.current().path.is_some() {
                    self.sync_address(cx);
                    self.schedule_search(cx);
                }
            }
            browser::Event::Changed { .. } => unreachable!(),
        }
        cx.notify();
    }

    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        let source = if let Some(path) = &self.current().scope {
            self.roots
                .iter()
                .find(|root| &root.path == path)
                .map(|root| SearchSource::Index(root.snapshot.clone()))
        } else {
            Some(SearchSource::Folder(self.current().entries.clone()))
        };
        let tab = &mut self.tabs[self.active];
        tab.query_generation += 1;
        tab.search_started = None;
        tab.search_refresh = false;
        if let Some(source) = source
            && tab.pending.is_none()
            && !tab.query.trim().is_empty()
        {
            tab.search_started = Some(Instant::now());
            self.search
                .request(tab.key(), tab.query_generation, tab.query.clone(), source);
        } else {
            self.search.cancel(tab.id);
        }
        cx.notify();
    }

    fn search_event(&mut self, event: search::Event, _: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.find_tab(event.key.view) else {
            return;
        };
        let tab = &mut self.tabs[i];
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
        tab.selected
            .retain(|path| event.entries.iter().any(|entry| &entry.path == path));
        tab.results = event.entries;
        if let Some(started) = tab.search_started.take()
            && self.perf
        {
            perf_sample("search_results", started, tab.results.len());
        }
        if tab.search_refresh && i == self.active {
            self.schedule_search(cx);
        }
        cx.notify();
    }

    fn index_event(&mut self, event: index::Event, _: &mut Window, cx: &mut Context<Self>) {
        match event {
            index::Event::Roots(roots) => {
                let current_root = |roots: &[RootView]| {
                    self.current()
                        .scope
                        .as_ref()
                        .and_then(|path| roots.iter().find(|root| &root.path == path))
                        .map(|root| root.snapshot.clone())
                };
                let previous = current_root(&self.roots);
                let next = current_root(&roots);
                self.roots = roots;
                for tab in &mut self.tabs {
                    if let Some(path) = &tab.scope
                        && !self.roots.iter().any(|root| &root.path == path)
                    {
                        tab.scope = None;
                        tab.results = Arc::from([]);
                        tab.clear_selection();
                    }
                }
                match (previous, next) {
                    (Some(previous), Some(next)) if Arc::ptr_eq(&previous, &next) => {}
                    (None, None) => {}
                    (_, Some(next)) if next.is_empty() => {
                        let tab = self.current_mut();
                        tab.results = Arc::from([]);
                        tab.clear_selection();
                        self.schedule_search(cx);
                    }
                    (_, Some(_)) if self.current().search_started.is_some() => {
                        self.current_mut().search_refresh = true;
                    }
                    _ => self.schedule_search(cx),
                }
            }
            index::Event::Error(message) => self.status = Some(message),
        }
        cx.notify();
    }

    fn index_command(&mut self, command: index::Command, cx: &mut Context<Self>) {
        if let Err(error) = self.index.try_send(command) {
            self.status = Some(error);
        }
        cx.notify();
    }

    fn shell_event(&mut self, event: shell::Outcome, _: &mut Window, cx: &mut Context<Self>) {
        if self.operation == Some(event.key) {
            self.operation = None;
            self.status = Some(event.message);
        }
        if !event.changed.is_empty() {
            let refresh: Vec<_> = self
                .tabs
                .iter()
                .enumerate()
                .filter_map(|(i, tab)| {
                    let path = tab
                        .pending
                        .as_ref()
                        .map(|pending| &pending.path)
                        .or(tab.path.as_ref())?;
                    event.changed.contains(path).then(|| (i, path.clone()))
                })
                .collect();
            for (i, path) in refresh {
                self.refresh(i, path, cx);
            }
            self.index_command(index::Command::Changed(event.changed), cx);
        }
        cx.notify();
    }

    fn submit(&mut self, action: shell::Action, window: &Window, cx: &mut Context<Self>) {
        if self.operation.is_some() {
            self.status = Some("実行中の操作が完了してから再試行してください".into());
            cx.notify();
            return;
        }
        let owner = HasWindowHandle::window_handle(window)
            .ok()
            .and_then(|handle| match handle.as_raw() {
                RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
                _ => None,
            })
            .unwrap_or_default();
        let key = self.next_operation;
        self.next_operation += 1;
        match self.shell.try_submit(key, owner, action) {
            Ok(()) => {
                self.operation = Some(key);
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
                let current = self.current().path.as_deref();
                let path = current
                    .filter(|path| path.to_string_lossy() == text)
                    .map_or_else(|| PathBuf::from(text), Path::to_path_buf);
                let path = if path.is_absolute() {
                    path
                } else {
                    self.current()
                        .path
                        .as_deref()
                        .unwrap_or(&self.home)
                        .join(path)
                };
                window.focus(&self.list_focus);
                self.visit(path, cx);
            }
            InputEvent::Revert => {
                self.sync_address(cx);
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
                    self.schedule_search(cx);
                }
            }
            InputEvent::Revert => {
                let tab = self.current_mut();
                tab.query.clear();
                tab.results = Arc::from([]);
                tab.clear_selection();
                self.sync_query(cx);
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

    fn choose(&mut self, indexing: bool, window: &Window, cx: &mut Context<Self>) {
        let view_id = self.current().id;
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                if indexing {
                    "索引ルートを選択"
                } else {
                    "フォルダーを選択"
                }
                .into(),
            ),
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = prompt.await;
            let _ = view.update_in(cx, |this, window, cx| match result {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        if indexing {
                            this.index_command(index::Command::Add(path), cx);
                        } else if this.current().id == view_id {
                            window.focus(&this.list_focus);
                            this.visit(path, cx);
                        }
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

    fn set_scope(&mut self, scope: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.current_mut();
        if tab.scope != scope {
            tab.scope = scope;
            tab.clear_selection();
            tab.results = Arc::from([]);
            tab.scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.schedule_search(cx);
        }
        if self.current().scope.is_some() {
            window.focus(&self.query.read(cx).focus);
        } else {
            window.focus(&self.list_focus);
        }
        cx.notify();
    }

    fn switch_to(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index != self.active {
            self.search.cancel(self.current().id);
            self.current_mut().search_started = None;
            self.active = index;
            self.editor = None;
            self.sync_address(cx);
            self.sync_query(cx);
            self.schedule_search(cx);
        }
        window.focus(&self.list_focus);
        cx.notify();
    }

    fn open_entry(&mut self, row: usize, window: &Window, cx: &mut Context<Self>) {
        if self.current().pending.is_some() {
            return;
        }
        let Some(entry) = self.current().displayed().get(row) else {
            return;
        };
        let path = entry.path.clone();
        if entry.kind == EntryKind::Directory {
            self.visit(path, cx);
        } else {
            self.submit(shell::Action::Open(path), window, cx);
        }
    }

    fn dispatch(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        use Command::*;
        match command {
            Back | Forward => {
                let tab = self.current();
                let position = if matches!(command, Back) {
                    tab.position.checked_sub(1)
                } else {
                    Some(tab.position + 1)
                };
                if let Some(position) = position
                    && let Some(path) = tab.history.get(position).cloned()
                {
                    self.editor = None;
                    self.navigate(self.active, path, Navigation::History(position), cx);
                    self.sync_address(cx);
                }
            }
            Parent => {
                if let Some(path) = self
                    .current()
                    .path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                {
                    self.visit(path, cx);
                }
            }
            Refresh => {
                if let Some(path) = self.current().path.clone() {
                    self.refresh(self.active, path, cx);
                }
            }
            ChooseFolder => self.choose(false, window, cx),
            FocusAddress | FocusSearch => {
                let input = if matches!(command, FocusAddress) {
                    &self.address
                } else {
                    &self.query
                };
                window.focus(&input.read(cx).focus);
                input.update(cx, Input::select_all);
            }
            NewTab => {
                if self.tabs.len() == TAB_LIMIT {
                    return;
                }
                let path = self
                    .current()
                    .path
                    .clone()
                    .unwrap_or_else(|| self.home.clone());
                self.tabs.push(Tab::new(self.next_view));
                self.next_view += 1;
                self.switch_to(self.tabs.len() - 1, window, cx);
                self.visit(path, cx);
            }
            CloseTab => self.close_tab(self.active, window, cx),
            NextTab => self.switch_to((self.active + 1) % self.tabs.len(), window, cx),
            PreviousTab => self.switch_to(
                (self.active + self.tabs.len() - 1) % self.tabs.len(),
                window,
                cx,
            ),
            Activate => {
                let tab = self.current();
                if let Some(row) = tab
                    .cursor
                    .or_else(|| (!tab.displayed().is_empty()).then_some(0))
                {
                    self.open_entry(row, window, cx);
                }
            }
            OpenParent => {
                let parent = self
                    .current()
                    .selected_entry()
                    .and_then(|entry| entry.path.parent())
                    .map(Path::to_path_buf);
                if let Some(parent) = parent {
                    self.visit(parent, cx);
                }
            }
            Down | Up | ExtendDown | ExtendUp | First | Last => {
                let tab = self.current_mut();
                if tab.pending.is_some() || tab.displayed().is_empty() {
                    return;
                }
                let last = tab.displayed().len() - 1;
                let row = match command {
                    First => 0,
                    Last => last,
                    Up | ExtendUp => tab.cursor.map_or(0, |row| row.saturating_sub(1)),
                    _ => tab.cursor.map_or(0, |row| (row + 1).min(last)),
                };
                tab.select(row, matches!(command, ExtendDown | ExtendUp), false);
                tab.scroll.scroll_to_item(row, ScrollStrategy::Top);
            }
            SelectAll => {
                let tab = self.current_mut();
                if tab.pending.is_none() {
                    tab.selected = tab
                        .displayed()
                        .iter()
                        .map(|entry| entry.path.clone())
                        .collect();
                    if !tab.selected.is_empty() && tab.cursor.is_none() {
                        tab.cursor = Some(0);
                        tab.anchor = Some(0);
                    }
                }
            }
            ClearSelection => self.current_mut().clear_selection(),
            NewFolder | Rename => {
                if self.operation.is_some() {
                    return;
                }
                let (editor, value) = if matches!(command, NewFolder) {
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
                    (
                        NameEdit::Rename(entry.path.clone()),
                        entry.name.to_string_lossy().into_owned(),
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
                            cut: matches!(command, Cut),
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
            Delete => {
                let paths = self.current().selected_paths();
                if !paths.is_empty() {
                    self.submit(shell::Action::Delete(paths), window, cx);
                }
            }
        }
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() == 1 {
            if self.can_close(cx) {
                window.remove_window();
            }
            return;
        }
        let closing_current = index == self.active;
        let tab = self.tabs.remove(index);
        self.browser.close(tab.id);
        self.search.cancel(tab.id);
        if index < self.active {
            self.active -= 1;
        }
        if closing_current {
            self.active = self.active.min(self.tabs.len() - 1);
            self.editor = None;
            self.sync_address(cx);
            self.sync_query(cx);
            self.schedule_search(cx);
        }
        window.focus(&self.list_focus);
        cx.notify();
    }

    fn can_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.operation.is_none() {
            return true;
        }
        self.status = Some("実行中のファイル操作が完了するまで待ってください".into());
        cx.notify();
        false
    }

    fn control(
        &self,
        label: &'static str,
        cmd: Command,
        enabled: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        button(label, label, enabled).on_click(cx.listener(move |this, _, window, cx| {
            if enabled {
                this.dispatch(cmd, window, cx);
            }
        }))
    }

    fn tabs(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap_1()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_color(rgb(ACCENT))
                    .font_weight(gpui::FontWeight::BOLD)
                    .pr_3()
                    .child("Altove"),
            )
            .child(
                div()
                    .id("tabs")
                    .flex()
                    .flex_1()
                    .gap_1()
                    .overflow_x_scroll()
                    .children(self.tabs.iter().enumerate().map(|(i, tab)| {
                        let label = tab
                            .path
                            .as_ref()
                            .map(|path| {
                                path.file_name()
                                    .unwrap_or(path.as_os_str())
                                    .to_string_lossy()
                                    .into_owned()
                            })
                            .unwrap_or_else(|| "フォルダー".into());
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .rounded_md()
                            .bg(rgb(if i == self.active { SELECTED } else { 0xf9fbfb }))
                            .child(
                                button(("tab", tab.id), label, true)
                                    .max_w(px(180.))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.switch_to(i, window, cx)
                                    })),
                            )
                            .child(button(("close", tab.id), "×", true).on_click(cx.listener(
                                move |this, _, window, cx| this.close_tab(i, window, cx),
                            )))
                    })),
            )
            .child(self.control("＋ タブ", Command::NewTab, self.tabs.len() < TAB_LIMIT, cx))
    }

    fn sidebar(&self, cx: &Context<Self>) -> impl IntoElement {
        let selected = self.current().scope.as_ref();
        div()
            .w(px(245.))
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(rgb(BORDER))
            .bg(rgb(0xf8fafa))
            .px_3()
            .py_3()
            .gap_2()
            .child(
                button("folder-scope", "現在のフォルダー", true)
                    .bg(rgb(if selected.is_none() {
                        SELECTED
                    } else {
                        0xf8fafa
                    }))
                    .on_click(cx.listener(|this, _, window, cx| this.set_scope(None, window, cx))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("索引ルート"),
                    )
                    .child(button("add-root", "＋ 追加", true).on_click(
                        cx.listener(|this, _, window, cx| this.choose(true, window, cx)),
                    )),
            )
            .when_some(
                self.current().folder_for_operation().map(Path::to_path_buf),
                |style, path| {
                    style.child(button("add-current-root", "現在地を登録", true).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.index_command(index::Command::Add(path.clone()), cx);
                        }),
                    ))
                },
            )
            .child(
                div()
                    .id("roots")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(self.roots.iter().enumerate().map(|(i, root)| {
                        let caption = root
                            .path
                            .file_name()
                            .unwrap_or(root.path.as_os_str())
                            .to_string_lossy()
                            .into_owned();
                        let path = root.path.clone();
                        let status = match &root.state {
                            RootState::Indexing if root.snapshot.is_empty() => "照合中".into(),
                            RootState::Indexing => {
                                format!("照合中 · {} 件確認済み", root.snapshot.len())
                            }
                            RootState::Ready => format!("利用可能 · {} 項目", root.snapshot.len()),
                            RootState::Incomplete(message) => format!("一部利用可能 · {message}"),
                            RootState::Unavailable(message) => format!("利用不可 · {message}"),
                        };
                        div()
                            .flex()
                            .flex_col()
                            .p_1()
                            .gap_1()
                            .child(
                                button(("root", i), caption, true)
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .bg(rgb(if selected == Some(&root.path) {
                                        SELECTED
                                    } else {
                                        0xf8fafa
                                    }))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_scope(Some(path.clone()), window, cx)
                                    })),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .text_xs()
                                    .text_color(rgb(MUTED))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(status),
                            )
                    })),
            )
            .when_some(selected.cloned(), |style, path| {
                let remove_path = path.clone();
                style.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(button("rescan-root", "再照合", true).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.index_command(index::Command::Rescan(path.clone()), cx)
                            },
                        )))
                        .child(button("remove-root", "解除", true).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.index_command(index::Command::Remove(remove_path.clone()), cx)
                            },
                        ))),
                )
            })
    }

    fn row(&self, row: usize, cx: &Context<Self>) -> impl IntoElement {
        let tab = self.current();
        let entry = &tab.displayed()[row];
        let selected = tab.selected.contains(&entry.path) && tab.pending.is_none();
        let kind = match entry.kind {
            EntryKind::Directory => "フォルダー",
            EntryKind::File => "ファイル",
            EntryKind::Other => "その他",
        };
        let name = entry.name.to_string_lossy().into_owned();
        let location = if tab.scope.is_some() {
            entry
                .path
                .parent()
                .map(|path| path.to_string_lossy().into_owned())
        } else {
            None
        };
        div()
            .id(row)
            .flex()
            .items_center()
            .h(px(30.))
            .px_3()
            .gap_3()
            .w_full()
            .border_b_1()
            .border_color(rgb(0xf0f4f4))
            .bg(rgb(if selected { SELECTED } else { 0xffffff }))
            .hover(|style| style.bg(rgb(if selected { SELECTED } else { 0xf2f8f7 })))
            .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(rgb(
                if entry.kind == EntryKind::Directory {
                    0xcf8f37
                } else {
                    0x6c929d
                },
            )))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(name),
            )
            .when_some(location, |style, location| {
                style.child(
                    div()
                        .w_1_3()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(rgb(MUTED))
                        .child(location),
                )
            })
            .child(div().w(px(96.)).text_color(rgb(MUTED)).child(kind))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if this.current().pending.is_some() {
                    return;
                }
                window.focus(&this.list_focus);
                let modifiers = event.modifiers();
                this.current_mut()
                    .select(row, modifiers.shift, modifiers.control);
                if event.click_count() == 2 {
                    this.open_entry(row, window, cx);
                }
                cx.notify();
            }))
    }
}

impl Render for Explorer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use Command::*;
        let tab = self.current();
        let viewing = tab.pending.is_none();
        let folder = tab.folder_for_operation().is_some();
        let selected = viewing && !tab.selected.is_empty();
        let available = self.operation.is_none();
        let rows = tab.displayed().len();
        let status = if let Some(pending) = &tab.pending {
            format!("読み込み中 · {}", pending.path.display())
        } else if tab.search_started.is_some() {
            "検索中…".into()
        } else if let Some(warning) = &tab.warning {
            warning.clone()
        } else if tab.scope.is_some() && tab.query.trim().is_empty() {
            "索引ルートを検索するには名前を入力".into()
        } else {
            format!("{rows} 件 · {} 件選択", tab.selected.len())
        };
        div()
            .key_context("Altove")
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(INK))
            .text_sm()
            .on_action(cx.listener(|this, shortcut: &Shortcut, window, cx| {
                this.dispatch(shortcut.0, window, cx)
            }))
            .child(self.tabs(cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .child(self.control("戻る", Back, tab.position > 0, cx))
                    .child(self.control("進む", Forward, tab.position + 1 < tab.history.len(), cx))
                    .child(self.control(
                        "親へ",
                        Parent,
                        tab.path.as_deref().and_then(Path::parent).is_some(),
                        cx,
                    ))
                    .child(self.control("更新", Refresh, tab.path.is_some(), cx))
                    .child(div().flex_1().min_w_0().child(self.address.clone()))
                    .child(self.control("参照…", ChooseFolder, true, cx))
                    .child(div().w(px(215.)).flex_shrink_0().child(self.query.clone())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .pb_2()
                    .child(self.control("新規フォルダー", NewFolder, folder && available, cx))
                    .child(self.control(
                        "名前変更",
                        Rename,
                        selected && tab.selected.len() == 1 && available,
                        cx,
                    ))
                    .child(self.control("コピー", Copy, selected && available, cx))
                    .child(self.control("切り取り", Cut, selected && available, cx))
                    .child(self.control("貼り付け", Paste, folder && available, cx))
                    .child(self.control("ごみ箱へ", Delete, selected && available, cx))
                    .when(tab.scope.is_some() || !tab.query.is_empty(), |style| {
                        style.child(self.control(
                            "親フォルダーを開く",
                            OpenParent,
                            selected && tab.selected.len() == 1,
                            cx,
                        ))
                    }),
            )
            .when(self.editor.is_some(), |style| {
                style.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .pb_2()
                        .child(if matches!(self.editor, Some(NameEdit::Rename(_))) {
                            "新しい名前"
                        } else {
                            "フォルダー名"
                        })
                        .child(div().w(px(320.)).child(self.name.clone()))
                        .child(button("commit-name", "確定", true).on_click(cx.listener(
                            |this, _, window, cx| {
                                let name = this.name.clone();
                                this.name_event(&name, &InputEvent::Commit, window, cx);
                            },
                        )))
                        .child(button("cancel-name", "取消", true).on_click(cx.listener(
                            |this, _, window, cx| {
                                let name = this.name.clone();
                                this.name_event(&name, &InputEvent::Revert, window, cx);
                            },
                        ))),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .child(self.sidebar(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .bg(rgb(0xffffff))
                            .key_context("AltoveRows")
                            .track_focus(&self.list_focus)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .h(px(30.))
                                    .px_3()
                                    .gap_3()
                                    .bg(rgb(0xe9f0f1))
                                    .text_color(rgb(MUTED))
                                    .child(div().flex_1().pl_5().child("名前"))
                                    .when(tab.scope.is_some(), |style| {
                                        style.child(div().w_1_3().child("場所"))
                                    })
                                    .child(div().w(px(96.)).child("種類")),
                            )
                            .child(
                                uniform_list(
                                    ("files", tab.id),
                                    rows,
                                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                        range
                                            .map(|row| this.row(row, cx).into_any_element())
                                            .collect()
                                    }),
                                )
                                .track_scroll(tab.scroll.clone())
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden(),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .px_3()
                    .h(px(32.))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(status),
                    )
                    .when_some(self.status.clone(), |style, status| {
                        style.child(
                            div()
                                .max_w(px(550.))
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(status),
                        )
                    }),
            )
    }
}

fn button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .text_color(rgb(if enabled { INK } else { 0x869297 }))
        .when(enabled, |style| {
            style
                .cursor_pointer()
                .hover(|style| style.bg(rgb(SELECTED)))
        })
        .child(label.into())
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
