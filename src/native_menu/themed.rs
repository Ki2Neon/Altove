use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::Arc,
};

use windows::{
    Win32::{
        Foundation::{HANDLE, POINT, WAIT_OBJECT_0},
        Graphics::Gdi::{
            BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS,
            DeleteDC, GetDIBits, GetObjectW, HBITMAP, HGDIOBJ,
        },
        System::Threading::{CreateEventW, INFINITE, SetEvent},
        UI::{
            Shell::{CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFOEX, SEE_MASK_UNICODE},
            WindowsAndMessaging::{
                DispatchMessageW, GetMenuItemInfoW, GetSubMenu, MENUITEMINFOW, MFS_CHECKED,
                MFS_DEFAULT, MFS_DISABLED, MFT_OWNERDRAW, MFT_SEPARATOR, MIIM_BITMAP, MIIM_FTYPE,
                MIIM_ID, MIIM_STATE, MIIM_STRING, MIIM_SUBMENU, MSG, MWMO_INPUTAVAILABLE,
                MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT, WM_QUIT,
                WM_UNINITMENUPOPUP,
            },
        },
    },
    core::PWSTR,
};

use super::*;

const MAX_ITEMS: u32 = 512;
const MAX_DEPTH: usize = 32;
const MAX_LABEL_UNITS: u32 = 4096;
const MAX_BITMAP_SIZE: i32 = 64;
const BITMAP_BYTES: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemedAction {
    Open {
        branch: u64,
        position: u32,
        request: u64,
    },
    Back {
        branch: u64,
        request: u64,
    },
    Invoke {
        branch: u64,
        position: u32,
    },
}

impl ThemedAction {
    pub fn branch(self) -> u64 {
        match self {
            Self::Open { branch, .. } | Self::Back { branch, .. } | Self::Invoke { branch, .. } => {
                branch
            }
        }
    }

    fn request(self) -> Option<u64> {
        match self {
            Self::Open { request, .. } | Self::Back { request, .. } => Some(request),
            Self::Invoke { .. } => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ThemedContent {
    pub branch: u64,
    pub ancestors: Vec<u64>,
    pub request: u64,
    pub title: Option<String>,
    pub rows: Vec<ThemedRow>,
    pub omitted: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ThemedRow {
    pub title: String,
    pub shortcut: Option<String>,
    pub mnemonic: Option<usize>,
    pub kind: ThemedRowKind,
    pub enabled: bool,
    pub checked: bool,
    pub default_item: bool,
    pub equivalent: Option<MenuAction>,
    pub canonical: Option<String>,
    pub bitmap: Option<MenuBitmap>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemedRowKind {
    Separator,
    Submenu(u32),
    Command(u32),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MenuBitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ThemedIcons {
    pub branch: u64,
    pub request: u64,
    pub icons: Vec<ThemedIcon>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ThemedIcon {
    pub row: usize,
    pub bitmap: MenuBitmap,
}

#[derive(Serialize, Deserialize)]
enum Input {
    Action(ThemedAction),
    Confirm,
}

pub(super) fn wait(
    token: u64,
    state: &State,
    results: &Sender<MenuResult>,
    helper: &mut MenuHelper,
    actions: Receiver<ThemedAction>,
    changes: &Receiver<()>,
    timing: Option<MenuTiming>,
) -> Result<NativeOutcome, String> {
    enum Event {
        Wire(Result<WireEvent, flume::RecvError>),
        Action(Result<ThemedAction, flume::RecvError>),
        PhaseChanged,
    }

    let input = helper.input.as_mut().expect("worker input");
    let mut deadline = Some(Instant::now() + STARTUP_TIMEOUT);
    let mut authorized = false;
    loop {
        let Some(phase) = menu_phase(state, token) else {
            return Ok(NativeOutcome::Dismissed);
        };
        if phase == Phase::Confirmed && !authorized {
            write_message(&mut *input, &Input::Confirm).map_err(|error| error.to_string())?;
            authorized = true;
            deadline = None;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("Windows のメニューから応答がない".into());
        }
        let mut select = flume::Selector::new().recv(&helper.events, Event::Wire);
        if !authorized {
            select = select.recv(changes, |_| Event::PhaseChanged);
        }
        if phase == Phase::Opening && deadline.is_none() {
            select = select.recv(&actions, Event::Action);
        }
        let event = if let Some(deadline) = deadline {
            select
                .wait_deadline(deadline)
                .map_err(|_| "Windows のメニューから応答がない".to_owned())?
        } else {
            select.wait()
        };
        let event = match event {
            Event::Action(Ok(action)) => {
                if menu_phase(state, token) != Some(Phase::Opening) {
                    continue;
                }
                write_message(&mut *input, &Input::Action(action))
                    .map_err(|error| error.to_string())?;
                deadline = Some(Instant::now() + STARTUP_TIMEOUT);
                continue;
            }
            Event::Action(Err(_)) => return Ok(NativeOutcome::Dismissed),
            Event::PhaseChanged => continue,
            Event::Wire(Ok(event)) => event,
            Event::Wire(Err(_)) => return Err("Windows のメニューが終了した".into()),
        };
        let outcome = match event {
            WireEvent::Parked => {
                if let Some(timing) = timing {
                    timing.sample("ole_ready");
                }
                continue;
            }
            WireEvent::ContextBound => {
                if let Some(timing) = timing {
                    timing.sample("context_bound");
                }
                continue;
            }
            WireEvent::Prepared => {
                if let Some(timing) = timing {
                    timing.sample("prepared");
                }
                continue;
            }
            WireEvent::Themed(content) => {
                if let Some(timing) = timing {
                    timing.sample(if content.ancestors.is_empty() {
                        "themed_root"
                    } else {
                        "themed_submenu"
                    });
                }
                deadline = None;
                NativeOutcome::Themed(content)
            }
            WireEvent::ThemedIcons(icons) => {
                if let Some(timing) = timing {
                    timing.sample("themed_icons");
                }
                NativeOutcome::ThemedIcons(icons)
            }
            WireEvent::ThemedRejected { request, message } => {
                deadline = None;
                NativeOutcome::ThemedRejected { request, message }
            }
            WireEvent::Selected => {
                if !request_confirmation(token, state, results)? {
                    return Ok(NativeOutcome::Dismissed);
                }
                deadline = Some(Instant::now() + CONFIRM_TIMEOUT);
                continue;
            }
            WireEvent::Invoked => return Ok(NativeOutcome::Invoked),
            WireEvent::AppAction(MenuAction::Properties) if authorized => {
                return Ok(NativeOutcome::AppAction(MenuAction::Properties));
            }
            WireEvent::Dismissed => return Ok(NativeOutcome::Dismissed),
            WireEvent::Failed(error) => return Err(error),
            _ => return Err("Windows メニューの応答が無効".into()),
        };
        let decorative = matches!(outcome, NativeOutcome::ThemedIcons(_));
        let message = MenuResult {
            token,
            result: Ok(outcome),
        };
        if decorative {
            let _ = results.try_send(message);
        } else {
            results
                .send_timeout(message, POLL)
                .map_err(|_| "Windows の項目を表示できない".to_owned())?;
        }
    }
}

/// Stdin is read on a plain thread so the COM STA can dispatch Windows messages while idle.
struct StaInput {
    input: Receiver<Input>,
    ready: Arc<OwnedHandle>,
}

impl StaInput {
    fn listen() -> Result<Self, String> {
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|error| error.to_string())?;
        let ready = Arc::new(unsafe { OwnedHandle::from_raw_handle(event.0) });
        let signal = ready.clone();
        let (output, input) = flume::bounded(1);
        thread::Builder::new()
            .name("altove-shell-menu-input".into())
            .spawn(move || {
                let mut stdin = io::stdin().lock();
                while let Ok(Some(message)) = read_message(&mut stdin) {
                    if output.send(message).is_err() {
                        break;
                    }
                    let _ = unsafe { SetEvent(HANDLE(signal.as_raw_handle())) };
                }
                drop(output);
                let _ = unsafe { SetEvent(HANDLE(signal.as_raw_handle())) };
            })
            .map_err(|error| error.to_string())?;
        Ok(Self { input, ready })
    }

    fn next(&self) -> Result<Option<Input>, String> {
        loop {
            match self.input.try_recv() {
                Ok(input) => return Ok(Some(input)),
                Err(flume::TryRecvError::Disconnected) => return Ok(None),
                Err(flume::TryRecvError::Empty) => {}
            }
            let handles = [HANDLE(self.ready.as_raw_handle())];
            let event = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&handles),
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if event == WAIT_OBJECT_0 {
                continue;
            }
            if event.0 != WAIT_OBJECT_0.0 + 1 {
                return Err(Error::from_win32().to_string());
            }
            let mut message = MSG::default();
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                if message.message == WM_QUIT {
                    return Ok(None);
                }
                unsafe { DispatchMessageW(&message) };
            }
        }
    }
}

struct Branch {
    id: u64,
    menu: HMENU,
    title: Option<String>,
    parent_position: Option<u32>,
    nodes: Vec<(u32, Node)>,
}

#[derive(Clone, Copy)]
enum Node {
    Submenu(HMENU),
    Command(u32),
}

impl Node {
    fn still_present(&self, menu: HMENU, position: u32) -> bool {
        let mut item = menu_item(MIIM_ID | MIIM_FTYPE | MIIM_STATE | MIIM_SUBMENU);
        if unsafe { GetMenuItemInfoW(menu, position, true, &mut item) }.is_err()
            || (item.fType & (MFT_OWNERDRAW | MFT_SEPARATOR)).0 != 0
            || (item.fState & MFS_DISABLED).0 != 0
        {
            return false;
        }
        match self {
            Self::Submenu(submenu) => item.hSubMenu == *submenu,
            Self::Command(ordinal) => {
                item.hSubMenu.is_invalid() && item.wID == FIRST_NATIVE_ID + ordinal
            }
        }
    }
}

struct Session<'a> {
    command_count: u32,
    context: &'a IContextMenu,
    handlers: MenuHandlers,
    target: &'a WireTarget,
    canonical_verbs: bool,
    branches: Vec<Branch>,
    next_branch: u64,
}

impl<'a> Session<'a> {
    fn new(
        menu: HMENU,
        command_count: u32,
        context: &'a IContextMenu,
        target: &'a WireTarget,
        handlers: MenuHandlers,
        canonical_verbs: bool,
    ) -> Self {
        Self {
            command_count,
            context,
            handlers,
            target,
            canonical_verbs,
            branches: vec![Branch {
                id: 1,
                menu,
                title: None,
                parent_position: None,
                nodes: Vec::new(),
            }],
            next_branch: 2,
        }
    }

    fn notify(&self, menu: HMENU, position: u32, message: u32) {
        let wparam = WPARAM(menu.0 as usize);
        let lparam = LPARAM(position as isize);
        unsafe {
            if let Some(handler) = &self.handlers.version3 {
                let mut result = LRESULT(0);
                let _ = handler.HandleMenuMsg2(message, wparam, lparam, Some(&mut result));
            } else if let Some(handler) = &self.handlers.version2 {
                let _ = handler.HandleMenuMsg(message, wparam, lparam);
            }
        }
    }

    fn content(&mut self, request: u64) -> (ThemedContent, Vec<(usize, HBITMAP)>) {
        let branch_index = self.branches.len() - 1;
        let branch = &self.branches[branch_index];
        let menu = branch.menu;
        let collect_verbs = branch_index == 0 && self.canonical_verbs;
        let mut nodes = Vec::new();
        let mut rows = Vec::new();
        let mut bitmaps = Vec::new();
        let count = unsafe { GetMenuItemCount(Some(menu)) }.max(0) as u32;
        let mut omitted = count > MAX_ITEMS;
        let mut unrendered_keys = Vec::new();
        for position in 0..count.min(MAX_ITEMS) {
            let Some((row, node, bitmap)) = self.row(menu, position, collect_verbs) else {
                omitted = true;
                if collect_verbs && let Some(key) = self.unrendered_command_key(menu, position) {
                    unrendered_keys.push(key);
                }
                continue;
            };
            if row.kind == ThemedRowKind::Separator
                && rows
                    .last()
                    .is_none_or(|row: &ThemedRow| row.kind == ThemedRowKind::Separator)
            {
                continue;
            }
            if row.enabled
                && let Some(node) = node
            {
                nodes.push((position, node));
            }
            if row.kind != ThemedRowKind::Separator && is_transferable_bitmap(bitmap) {
                bitmaps.push((rows.len(), bitmap));
            }
            rows.push(row);
        }
        if collect_verbs {
            retain_root_keys(&mut rows, unrendered_keys, count <= MAX_ITEMS);
        }
        if rows
            .last()
            .is_some_and(|row| row.kind == ThemedRowKind::Separator)
        {
            rows.pop();
        }
        let content = ThemedContent {
            branch: branch.id,
            ancestors: self.branches[..branch_index]
                .iter()
                .map(|branch| branch.id)
                .collect(),
            request,
            title: branch.title.clone(),
            rows,
            omitted,
        };
        self.branches[branch_index].nodes = nodes;
        (content, bitmaps)
    }

    fn unrendered_command_key(&self, menu: HMENU, position: u32) -> Option<String> {
        let mut item = menu_item(MIIM_ID | MIIM_FTYPE | MIIM_SUBMENU);
        unsafe { GetMenuItemInfoW(menu, position, true, &mut item) }.ok()?;
        if (item.fType & MFT_SEPARATOR).0 != 0 || !item.hSubMenu.is_invalid() {
            return None;
        }
        let ordinal = ordinal(item.wID, self.command_count)?;
        normalize_key(command_verb(self.context, ordinal)?)
    }

    fn row(
        &self,
        menu: HMENU,
        position: u32,
        collect_verbs: bool,
    ) -> Option<(ThemedRow, Option<Node>, HBITMAP)> {
        let mut item =
            menu_item(MIIM_ID | MIIM_FTYPE | MIIM_STATE | MIIM_SUBMENU | MIIM_BITMAP | MIIM_STRING);
        unsafe { GetMenuItemInfoW(menu, position, true, &mut item) }.ok()?;
        let kind = if (item.fType & MFT_OWNERDRAW).0 != 0 {
            return None;
        } else if (item.fType & MFT_SEPARATOR).0 != 0 {
            ThemedRowKind::Separator
        } else if !item.hSubMenu.is_invalid() {
            ThemedRowKind::Submenu(position)
        } else if ordinal(item.wID, self.command_count).is_some() {
            ThemedRowKind::Command(position)
        } else {
            return None;
        };

        let (title, shortcut, mnemonic) = if kind == ThemedRowKind::Separator {
            (String::new(), None, None)
        } else {
            item_label(menu, position, item.cch)?
        };
        let node = match kind {
            ThemedRowKind::Separator => None,
            ThemedRowKind::Submenu(_) => Some(Node::Submenu(item.hSubMenu)),
            ThemedRowKind::Command(_) => ordinal(item.wID, self.command_count).map(Node::Command),
        };
        let verb = match &node {
            Some(Node::Command(ordinal)) if collect_verbs => command_verb(self.context, *ordinal),
            _ => None,
        };
        let equivalent = command_action(self.target, verb.as_deref());
        let canonical = verb.and_then(normalize_key);
        Some((
            ThemedRow {
                title,
                shortcut,
                mnemonic,
                enabled: (item.fState & MFS_DISABLED).0 == 0,
                checked: (item.fState & MFS_CHECKED).0 != 0,
                default_item: (item.fState & MFS_DEFAULT).0 != 0,
                kind,
                equivalent,
                canonical,
                bitmap: None,
            },
            node,
            item.hbmpItem,
        ))
    }

    fn branch_index(&self, id: u64) -> Result<usize, String> {
        self.branches
            .iter()
            .position(|branch| branch.id == id)
            .ok_or_else(|| "Windows メニューの表示先が変わった".to_owned())
    }

    fn node(&self, branch: usize, position: u32) -> Result<Node, String> {
        let branch = &self.branches[branch];
        branch
            .nodes
            .iter()
            .find_map(|(item_position, node)| {
                (*item_position == position && node.still_present(branch.menu, position))
                    .then_some(*node)
            })
            .ok_or_else(|| "Windows の項目が変更された".to_owned())
    }

    fn open(&mut self, parent: usize, position: u32) -> Result<(), String> {
        let Node::Submenu(menu) = self.node(parent, position)? else {
            return Err("Windows のサブメニューを開けない".into());
        };
        if parent >= MAX_DEPTH
            || self.branches[..=parent]
                .iter()
                .any(|branch| branch.menu == menu)
        {
            return Err("Windows のサブメニュー階層を表示できない".into());
        }
        let parent_menu = self.branches[parent].menu;
        let (item, _, _) = self
            .row(parent_menu, position, false)
            .ok_or("Windows のサブメニュー名を取得できない")?;
        if self
            .branches
            .get(parent + 1)
            .is_some_and(|branch| branch.menu == menu && branch.parent_position == Some(position))
        {
            self.truncate(parent + 2);
            return Ok(());
        }
        self.truncate(parent + 1);
        if unsafe { GetSubMenu(parent_menu, position as i32) } != menu {
            return Err("Windows のサブメニューが変更された".into());
        }
        self.notify(menu, position, WM_INITMENUPOPUP);
        let current = unsafe { GetSubMenu(parent_menu, position as i32) };
        if current != menu {
            return Err("Windows のサブメニューが変更された".into());
        }
        self.branches.push(Branch {
            id: self.next_branch,
            menu,
            title: Some(item.title),
            parent_position: Some(position),
            nodes: Vec::new(),
        });
        self.next_branch += 1;
        Ok(())
    }

    fn truncate(&mut self, keep: usize) {
        while self.branches.len() > keep {
            let branch = self.branches.pop().expect("a branch remains to close");
            self.notify(branch.menu, 0, WM_UNINITMENUPOPUP);
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.truncate(0);
    }
}

pub(super) fn worker(
    request: WireRequest,
    canonical_verbs: bool,
    output: &mut impl Write,
) -> Result<WireEvent, String> {
    let parent = HWND(request.owner as *mut _);
    if !unsafe { IsWindow(Some(parent)) }.as_bool() {
        return Err("Altove のウィンドウを利用できない".into());
    }
    let input = StaInput::listen()?;
    let host = MenuWindow::new()?;
    let (context, _items) = create_menu(host.0, &request.target)?;
    let perf = env::var_os("ALTOVE_PERF").is_some();
    if perf {
        write_message(&mut *output, &WireEvent::ContextBound).map_err(|error| error.to_string())?;
    }
    let popup = Popup(unsafe { CreatePopupMenu() }.map_err(|error| error.to_string())?);
    let flags = menu_flags(&request);
    let query =
        unsafe { context.QueryContextMenu(popup.0, 0, FIRST_NATIVE_ID, LAST_NATIVE_ID, flags) };
    query.ok().map_err(|error| error.to_string())?;
    if perf {
        write_message(&mut *output, &WireEvent::Prepared).map_err(|error| error.to_string())?;
    }
    let mut session = Session::new(
        popup.0,
        query.0 as u32 & 0xffff,
        &context,
        &request.target,
        MenuHandlers {
            version3: context.cast().ok(),
            version2: context.cast().ok(),
        },
        canonical_verbs,
    );
    session.notify(popup.0, 0, WM_INITMENUPOPUP);
    let mut last_request = 0;
    send_content(&mut session, output, last_request)?;
    loop {
        let Some(Input::Action(action)) = input.next()? else {
            return Ok(WireEvent::Dismissed);
        };
        if let Some(request_id) = action.request() {
            if request_id <= last_request {
                write_message(
                    &mut *output,
                    &WireEvent::ThemedRejected {
                        request: request_id,
                        message: "Windows メニューの表示先が変わった".into(),
                    },
                )
                .map_err(|error| error.to_string())?;
                continue;
            }
            last_request = request_id;
        }
        let branch = session.branch_index(action.branch());
        let (request_id, change) = match action {
            ThemedAction::Open {
                position, request, ..
            } => (
                request,
                branch.and_then(|branch| session.open(branch, position)),
            ),
            ThemedAction::Back { request, .. } => (
                request,
                branch.map(|branch| session.truncate(branch.max(1))),
            ),
            ThemedAction::Invoke { position, .. } => {
                let branch = branch?;
                let Node::Command(ordinal) = session.node(branch, position)? else {
                    return Err("Windows の操作を実行できない".into());
                };
                write_message(&mut *output, &WireEvent::Selected)
                    .map_err(|error| error.to_string())?;
                if !matches!(input.next()?, Some(Input::Confirm))
                    || !unsafe { IsWindow(Some(parent)) }.as_bool()
                {
                    return Ok(WireEvent::Dismissed);
                }
                if !matches!(session.node(branch, position)?, Node::Command(current) if current == ordinal)
                {
                    return Err("Windows の項目が変更された".into());
                }
                if command_action(&request.target, command_verb(&context, ordinal).as_deref())
                    == Some(MenuAction::Properties)
                {
                    // Property sheets can outlive the one-shot menu helper.
                    return Ok(WireEvent::AppAction(MenuAction::Properties));
                }
                invoke(
                    &context,
                    parent,
                    ordinal,
                    POINT {
                        x: request.x,
                        y: request.y,
                    },
                )?;
                return Ok(WireEvent::Invoked);
            }
        };
        match change {
            Ok(()) => {
                send_content(&mut session, output, request_id)?;
            }
            Err(message) => {
                write_message(
                    &mut *output,
                    &WireEvent::ThemedRejected {
                        request: request_id,
                        message,
                    },
                )
                .map_err(|error| error.to_string())?;
            }
        }
    }
}

fn send_content(
    session: &mut Session<'_>,
    output: &mut impl Write,
    request: u64,
) -> Result<(), String> {
    let (content, bitmaps) = session.content(request);
    let branch = content.branch;
    write_message(&mut *output, &WireEvent::Themed(content)).map_err(|error| error.to_string())?;

    let mut budget = BITMAP_BYTES;
    let mut icons = Vec::new();
    for (row, bitmap) in bitmaps {
        if let Some(bitmap) = copy_bitmap(bitmap, budget) {
            budget -= bitmap.bgra.len();
            icons.push(ThemedIcon { row, bitmap });
        }
    }
    if !icons.is_empty() {
        write_message(
            &mut *output,
            &WireEvent::ThemedIcons(ThemedIcons {
                branch,
                request,
                icons,
            }),
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn invoke(context: &IContextMenu, hwnd: HWND, ordinal: u32, position: POINT) -> Result<(), String> {
    let verb = ordinal as usize;
    let command = CMINVOKECOMMANDINFOEX {
        cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_UNICODE | CMIC_MASK_PTINVOKE,
        hwnd,
        lpVerb: PCSTR(verb as *const u8),
        lpVerbW: PCWSTR(verb as *const u16),
        nShow: SW_SHOWNORMAL.0,
        ptInvoke: position,
        ..Default::default()
    };
    // The extended structure begins with the layout consumed by InvokeCommand.
    unsafe { context.InvokeCommand((&raw const command).cast()) }.map_err(|error| error.to_string())
}

fn ordinal(id: u32, command_count: u32) -> Option<u32> {
    (FIRST_NATIVE_ID..=LAST_NATIVE_ID)
        .contains(&id)
        .then(|| id - FIRST_NATIVE_ID)
        .filter(|ordinal| *ordinal < command_count)
}

fn normalize_key(verb: String) -> Option<String> {
    (!verb.is_empty() && verb.trim() == verb && !verb.chars().any(char::is_control))
        .then(|| verb.to_ascii_lowercase())
}

fn retain_root_keys(rows: &mut [ThemedRow], unrendered: Vec<String>, complete_root: bool) {
    if !complete_root {
        for row in rows {
            row.canonical = None;
        }
        return;
    }
    let mut counts = std::collections::HashMap::new();
    for key in unrendered
        .into_iter()
        .chain(rows.iter().filter_map(|row| row.canonical.clone()))
    {
        *counts.entry(key).or_insert(0usize) += 1;
    }
    for row in rows {
        if row.canonical.as_ref().is_some_and(|key| counts[key] != 1) {
            row.canonical = None;
        }
    }
}

fn menu_item(mask: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_MASK) -> MENUITEMINFOW {
    MENUITEMINFOW {
        cbSize: size_of::<MENUITEMINFOW>() as u32,
        fMask: mask,
        ..Default::default()
    }
}

fn item_label(
    menu: HMENU,
    position: u32,
    length: u32,
) -> Option<(String, Option<String>, Option<usize>)> {
    if !(1..=MAX_LABEL_UNITS).contains(&length) {
        return None;
    }
    let mut label = vec![0; length as usize + 1];
    let mut item = menu_item(MIIM_STRING);
    item.dwTypeData = PWSTR(label.as_mut_ptr());
    item.cch = label.len() as u32;
    unsafe { GetMenuItemInfoW(menu, position, true, &mut item) }.ok()?;
    display_label(&String::from_utf16_lossy(
        label.split(|unit| *unit == 0).next()?,
    ))
}

fn display_label(label: &str) -> Option<(String, Option<String>, Option<usize>)> {
    let (title, shortcut) = label
        .split_once('\t')
        .map_or((label, None), |(title, key)| (title, Some(key)));
    let mut chars = title.trim().chars().peekable();
    let mut display = String::new();
    let mut mnemonic = None;
    while let Some(character) = chars.next() {
        if character == '&' {
            if chars.next_if_eq(&'&').is_some() {
                display.push('&');
            } else if mnemonic.is_none() && chars.peek().is_some_and(|key| !key.is_whitespace()) {
                mnemonic = Some(display.len());
            }
        } else {
            display.push(character);
        }
    }
    (!display.is_empty()).then(|| {
        (
            display,
            shortcut.filter(|key| !key.is_empty()).map(str::to_owned),
            mnemonic,
        )
    })
}

fn is_transferable_bitmap(bitmap: HBITMAP) -> bool {
    // Small pseudo-handles describe system art and callback drawing, not transferable bitmaps.
    !bitmap.is_invalid() && bitmap.0.addr() > 32
}

fn copy_bitmap(bitmap: HBITMAP, budget: usize) -> Option<MenuBitmap> {
    if !is_transferable_bitmap(bitmap) || budget < 4 {
        return None;
    }
    let mut object = BITMAP::default();
    let read = unsafe {
        GetObjectW(
            HGDIOBJ(bitmap.0),
            size_of::<BITMAP>() as i32,
            Some((&raw mut object).cast()),
        )
    };
    if read != size_of::<BITMAP>() as i32
        || !(1..=MAX_BITMAP_SIZE).contains(&object.bmWidth)
        || !(1..=MAX_BITMAP_SIZE).contains(&object.bmHeight)
    {
        return None;
    }
    let (width, height) = (object.bmWidth, object.bmHeight);
    let size = (width * height * 4) as usize;
    if size > budget {
        return None;
    }
    let dc = unsafe { CreateCompatibleDC(None) };
    if dc.is_invalid() {
        return None;
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0; size];
    let copied = unsafe {
        GetDIBits(
            dc,
            bitmap,
            0,
            height as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        )
    };
    let _ = unsafe { DeleteDC(dc) };
    if copied != height {
        return None;
    }
    if !bgra.chunks_exact(4).any(|pixel| pixel[3] != 0) {
        for pixel in bgra.chunks_exact_mut(4) {
            pixel[3] = 255;
        }
    }
    Some(MenuBitmap {
        width: width as u32,
        height: height as u32,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use windows::{
        Win32::{
            Foundation::{E_NOTIMPL, S_OK},
            UI::{
                Shell::{IContextMenu_Impl, IContextMenu2_Impl, IContextMenu3_Impl},
                WindowsAndMessaging::{MF_POPUP, MF_STRING},
            },
        },
        core::{HRESULT, implement},
    };

    #[test]
    fn canonical_keys_require_unambiguous_root_verbs() {
        let mut rows = ["Copy", "COPY", "Open", "Properties", " "]
            .into_iter()
            .map(|verb| ThemedRow {
                title: String::new(),
                shortcut: None,
                mnemonic: None,
                kind: ThemedRowKind::Command(0),
                enabled: true,
                checked: false,
                default_item: false,
                equivalent: None,
                canonical: normalize_key(verb.to_owned()),
                bitmap: None,
            })
            .collect::<Vec<_>>();
        retain_root_keys(&mut rows, vec!["open".into()], true);
        assert_eq!(
            rows.iter()
                .map(|row| row.canonical.as_deref())
                .collect::<Vec<_>>(),
            vec![None, None, None, Some("properties"), None]
        );
        retain_root_keys(&mut rows, Vec::new(), false);
        assert!(rows.iter().all(|row| row.canonical.is_none()));
    }

    #[test]
    fn themed_labels_keep_literal_ampersands_and_shortcut_text() {
        assert_eq!(
            display_label("&Foo && Bar\tCtrl+F"),
            Some(("Foo & Bar".into(), Some("Ctrl+F".into()), Some(0)))
        );
        assert_eq!(
            display_label("フォルダー(&F)"),
            Some(("フォルダー(F)".into(), None, Some("フォルダー(".len())))
        );
        assert_eq!(display_label("&"), None);
    }

    #[test]
    fn themed_command_ids_must_be_inside_this_contexts_reserved_range() {
        assert_eq!(ordinal(FIRST_NATIVE_ID - 1, 2), None);
        assert_eq!(ordinal(FIRST_NATIVE_ID, 2), Some(0));
        assert_eq!(ordinal(FIRST_NATIVE_ID + 1, 2), Some(1));
        assert_eq!(ordinal(FIRST_NATIVE_ID + 2, 2), None);
        assert_eq!(ordinal(LAST_NATIVE_ID + 1, u32::MAX), None);
    }

    #[test]
    fn live_hmenu_rejects_changed_disabled_and_owner_drawn_actions() {
        use windows::Win32::UI::WindowsAndMessaging::{
            EnableMenuItem, MF_BYPOSITION, MF_GRAYED, MF_OWNERDRAW, MF_STRING,
        };

        let popup = Popup(unsafe { CreatePopupMenu() }.unwrap());
        unsafe { AppendMenuW(popup.0, MF_STRING, FIRST_NATIVE_ID as usize, w!("&Windows")) }
            .unwrap();
        unsafe {
            AppendMenuW(
                popup.0,
                MF_OWNERDRAW,
                FIRST_NATIVE_ID as usize + 1,
                PCWSTR::null(),
            )
        }
        .unwrap();
        assert!(Node::Command(0).still_present(popup.0, 0));
        assert!(!Node::Command(1).still_present(popup.0, 0));
        assert!(!Node::Command(1).still_present(popup.0, 1));
        let _ = unsafe { EnableMenuItem(popup.0, 0, MF_BYPOSITION | MF_GRAYED) };
        assert!(!Node::Command(0).still_present(popup.0, 0));
    }

    #[implement(IContextMenu3)]
    struct DynamicMenu {
        child: HMENU,
        invoked: Arc<Mutex<Option<(u32, isize)>>>,
    }

    impl IContextMenu_Impl for DynamicMenu_Impl {
        fn QueryContextMenu(&self, _: HMENU, _: u32, _: u32, _: u32, _: u32) -> HRESULT {
            S_OK
        }

        fn InvokeCommand(&self, command: *const CMINVOKECOMMANDINFO) -> windows::core::Result<()> {
            let command = unsafe { &*command };
            *self.invoked.lock().unwrap() =
                Some((command.lpVerb.0 as u32, command.hwnd.0 as isize));
            Ok(())
        }

        fn GetCommandString(
            &self,
            _: usize,
            _: u32,
            _: *const u32,
            _: PSTR,
            _: u32,
        ) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }
    }

    impl IContextMenu2_Impl for DynamicMenu_Impl {
        fn HandleMenuMsg(&self, _: u32, _: WPARAM, _: LPARAM) -> windows::core::Result<()> {
            Ok(())
        }
    }

    impl IContextMenu3_Impl for DynamicMenu_Impl {
        fn HandleMenuMsg2(
            &self,
            message: u32,
            popup: WPARAM,
            _: LPARAM,
            _: *mut LRESULT,
        ) -> windows::core::Result<()> {
            if message == WM_INITMENUPOPUP
                && popup.0 == self.child.0 as usize
                && unsafe { GetMenuItemCount(Some(self.child)) } == 0
            {
                unsafe {
                    AppendMenuW(
                        self.child,
                        MF_STRING,
                        (FIRST_NATIVE_ID + 3) as usize,
                        w!("Dynamic &Action\tCtrl+R"),
                    )
                }?;
            }
            Ok(())
        }
    }

    #[test]
    fn dynamic_submenu_preserves_keys_and_invokes_original_ordinal_with_owner() {
        let root = Popup(unsafe { CreatePopupMenu() }.unwrap());
        let child = unsafe { CreatePopupMenu() }.unwrap();
        let other = unsafe { CreatePopupMenu() }.unwrap();
        unsafe { AppendMenuW(root.0, MF_POPUP, child.0 as usize, w!("&Expand")) }.unwrap();
        unsafe { AppendMenuW(root.0, MF_POPUP, other.0 as usize, w!("Other")) }.unwrap();
        let invoked = Arc::new(Mutex::new(None));
        let handler: IContextMenu3 = DynamicMenu {
            child,
            invoked: invoked.clone(),
        }
        .into();
        let context = handler.cast::<IContextMenu>().unwrap();
        let target = WireTarget::Background(Vec::new());
        let mut session = Session::new(
            root.0,
            4,
            &context,
            &target,
            MenuHandlers {
                version3: Some(handler),
                version2: None,
            },
            true,
        );
        let (root_content, _) = session.content(0);
        assert_eq!(root_content.rows[0].kind, ThemedRowKind::Submenu(0));
        assert_eq!(root_content.rows[0].mnemonic, Some(0));
        assert_eq!(unsafe { GetMenuItemCount(Some(child)) }, 0);
        session.open(0, 0).unwrap();
        let (nested, _) = session.content(1);
        assert_ne!(nested.branch, root_content.branch);
        assert_eq!(nested.request, 1);
        assert_eq!(nested.ancestors, [root_content.branch]);
        assert_eq!(nested.title.as_deref(), Some("Expand"));
        assert_eq!(nested.rows[0].title, "Dynamic Action");
        assert_eq!(nested.rows[0].mnemonic, Some("Dynamic ".len()));
        assert_eq!(nested.rows[0].shortcut.as_deref(), Some("Ctrl+R"));
        let Node::Command(command) = session.node(1, 0).unwrap() else {
            panic!("expected a Windows command")
        };
        let owner = MenuWindow::new().unwrap();
        invoke(&context, owner.0, command, POINT::default()).unwrap();
        assert_eq!(*invoked.lock().unwrap(), Some((3, owner.0.0 as isize)));
        session.open(0, 1).unwrap();
        let (sibling, _) = session.content(2);
        assert_eq!(sibling.title.as_deref(), Some("Other"));
        assert_eq!(sibling.ancestors, [root_content.branch]);
        assert_ne!(sibling.branch, nested.branch);
        assert!(session.branch_index(nested.branch).is_err());
        session.truncate(1);
        let (parent, _) = session.content(3);
        assert_eq!(parent.branch, root_content.branch);
        assert!(parent.title.is_none());
        assert!(session.branch_index(sibling.branch).is_err());
    }

    #[test]
    fn bitmap_filter_keeps_sign_extended_gdi_handles() {
        use windows::Win32::UI::WindowsAndMessaging::{HBMMENU_CALLBACK, HBMMENU_SYSTEM};

        let bitmap = HBITMAP(std::ptr::without_provenance_mut(usize::MAX - 0x1000));
        assert!(is_transferable_bitmap(bitmap));
        assert!(!is_transferable_bitmap(HBMMENU_CALLBACK));
        assert!(!is_transferable_bitmap(HBMMENU_SYSTEM));
    }

    #[test]
    fn visible_rows_precede_their_bitmap_updates_on_the_wire() {
        use windows::Win32::{
            Graphics::Gdi::{CreateBitmap, DeleteObject},
            UI::WindowsAndMessaging::SetMenuItemInfoW,
        };

        let root = Popup(unsafe { CreatePopupMenu() }.unwrap());
        unsafe { AppendMenuW(root.0, MF_STRING, FIRST_NATIVE_ID as usize, w!("Windows")) }.unwrap();
        let pixels = [0xfff0b080_u32; 4];
        let bitmap = unsafe { CreateBitmap(2, 2, 1, 32, Some(pixels.as_ptr().cast())) };
        let mut item = menu_item(MIIM_BITMAP);
        item.hbmpItem = bitmap;
        unsafe { SetMenuItemInfoW(root.0, 0, true, &item) }.unwrap();
        let handler: IContextMenu3 = DynamicMenu {
            child: HMENU::default(),
            invoked: Arc::new(Mutex::new(None)),
        }
        .into();
        let context = handler.cast::<IContextMenu>().unwrap();
        let target = WireTarget::Background(Vec::new());
        let mut session = Session::new(
            root.0,
            1,
            &context,
            &target,
            MenuHandlers {
                version3: None,
                version2: None,
            },
            false,
        );
        let mut wire = Vec::new();
        send_content(&mut session, &mut wire, 9).unwrap();
        drop(session);
        drop(root);
        let _ = unsafe { DeleteObject(HGDIOBJ(bitmap.0)) };

        let mut wire = wire.as_slice();
        let Some(WireEvent::Themed(rows)) = read_message(&mut wire).unwrap() else {
            panic!("expected rows first");
        };
        assert_eq!(rows.rows.len(), 1);
        assert!(rows.rows[0].bitmap.is_none());
        let Some(WireEvent::ThemedIcons(icons)) = read_message(&mut wire).unwrap() else {
            panic!("expected deferred bitmaps");
        };
        assert_eq!(icons.branch, rows.branch);
        assert_eq!(icons.request, 9);
        assert_eq!(icons.icons.len(), 1);
        assert_eq!(icons.icons[0].row, 0);
        assert_eq!(icons.icons[0].bitmap.bgra.len(), 16);
    }
}
