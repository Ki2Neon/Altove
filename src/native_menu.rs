use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, BufReader, Write},
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use flume::{Receiver, Sender};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::{
            Com::IBindCtx,
            LibraryLoader::GetModuleHandleW,
            Ole::{OleInitialize, OleUninitialize},
            Threading::CREATE_NO_WINDOW,
        },
        UI::{
            Shell::{
                CMF_CANRENAME, CMF_EXTENDEDVERBS, CMINVOKECOMMANDINFO, GCS_VERBA, GCS_VERBW,
                IContextMenu, IContextMenu2, IContextMenu3, IShellFolder, SEE_MASK_NOASYNC,
                SHGetDesktopFolder,
            },
            WindowsAndMessaging::{
                AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW,
                DefWindowProcW, DestroyMenu, DestroyWindow, GWLP_USERDATA, GetForegroundWindow,
                GetMenuItemCount, GetWindowLongPtrW, GetWindowThreadProcessId, HMENU, IsWindow,
                MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE,
                SW_SHOWNORMAL, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TPM_RETURNCMD,
                TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_CANCELMODE, WM_DRAWITEM, WM_INITMENUPOPUP,
                WM_MEASUREITEM, WM_MENUCHAR, WM_NULL, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::{Error, Interface, PCSTR, PCWSTR, PSTR, w},
};

use crate::shell::{NativePidl, item_context_menu};

const WORKER_ARG: &str = "--altove-native-menu-worker";
const FIRST_NATIVE_ID: u32 = 32;
const LAST_NATIVE_ID: u32 = 0x7fff;
const POLL: Duration = Duration::from_millis(25);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);

pub struct MenuRequest {
    pub token: u64,
    pub owner: isize,
    pub x: i32,
    pub y: i32,
    pub target: MenuTarget,
}

pub enum MenuTarget {
    Paths(Vec<PathBuf>),
    Shell(Vec<Vec<u8>>),
    Background(PathBuf),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MenuAction {
    View,
    Sort,
    Group,
    Refresh,
    Copy,
    Cut,
    Paste,
    Properties,
    Rename,
    Altove,
    OpenParent,
}

#[derive(Debug)]
pub enum NativeOutcome {
    Dismissed,
    Selected,
    Invoked,
    AppAction(MenuAction),
}

pub struct MenuResult {
    pub token: u64,
    pub result: Result<NativeOutcome, String>,
}

#[derive(Clone, Copy)]
struct ActiveMenu {
    token: u64,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Opening,
    Selected,
    Confirmed,
}

type State = Arc<Mutex<Option<ActiveMenu>>>;

pub struct NativeMenu {
    requests: Sender<MenuRequest>,
    active: State,
}

pub fn start() -> (NativeMenu, Receiver<MenuResult>) {
    let (requests, request_rx) = flume::bounded::<MenuRequest>(1);
    let (results, result_rx) = flume::bounded(8);
    let active = State::default();
    let worker_state = active.clone();
    let _ = thread::Builder::new()
        .name("altove-native-menu".into())
        .spawn(move || {
            while let Ok(request) = request_rx.recv() {
                let token = request.token;
                let result = run_menu(request, &worker_state, &results);
                let mut state = worker_state.lock().unwrap();
                if state.is_some_and(|menu| menu.token == token) {
                    *state = None;
                    drop(state);
                    let _ = results.send_timeout(MenuResult { token, result }, POLL);
                }
            }
        });
    (NativeMenu { requests, active }, result_rx)
}

impl NativeMenu {
    pub fn show(&self, request: MenuRequest) -> Result<(), String> {
        let mut active = self.active.lock().unwrap();
        if active.is_some() {
            return Err("Windows のメニューは処理中".into());
        }
        let token = request.token;
        self.requests
            .try_send(request)
            .map_err(|_| "Windows のメニューを起動できない".to_owned())?;
        *active = Some(ActiveMenu {
            token,
            phase: Phase::Opening,
        });
        Ok(())
    }

    pub fn confirm(&self, token: u64) -> bool {
        let mut active = self.active.lock().unwrap();
        let Some(menu) = active
            .as_mut()
            .filter(|menu| menu.token == token && menu.phase == Phase::Selected)
        else {
            return false;
        };
        menu.phase = Phase::Confirmed;
        true
    }

    pub fn cancel(&self) {
        let mut active = self.active.lock().unwrap();
        if active.is_some_and(|menu| menu.phase != Phase::Confirmed) {
            *active = None;
        }
    }
}

impl Drop for NativeMenu {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Serialize, Deserialize)]
struct WireRequest {
    owner: isize,
    x: i32,
    y: i32,
    target: WireTarget,
}

#[derive(Serialize, Deserialize)]
enum WireTarget {
    Paths(Vec<Vec<u16>>),
    Shell(Vec<Vec<u8>>),
    Background(Vec<u16>),
}

#[derive(Debug, Serialize, Deserialize)]
enum WireEvent {
    Ready(isize),
    Choosing,
    Selected,
    Dismissed,
    Invoked,
    AppAction(MenuAction),
    Failed(String),
}

fn write_message(mut output: impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut output, value)?;
    output.write_all(b"\n")?;
    output.flush()
}

fn read_message<T: DeserializeOwned>(input: &mut impl BufRead) -> io::Result<Option<T>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line).map(Some).map_err(Into::into)
}

fn menu_phase(state: &State, token: u64) -> Option<Phase> {
    state
        .lock()
        .unwrap()
        .filter(|menu| menu.token == token)
        .map(|menu| menu.phase)
}

fn run_menu(
    request: MenuRequest,
    state: &State,
    results: &Sender<MenuResult>,
) -> Result<NativeOutcome, String> {
    if menu_phase(state, request.token).is_none() {
        return Ok(NativeOutcome::Dismissed);
    }
    let wire = WireRequest {
        owner: request.owner,
        x: request.x,
        y: request.y,
        target: match request.target {
            MenuTarget::Paths(paths) => WireTarget::Paths(
                paths
                    .iter()
                    .map(|path| path.as_os_str().encode_wide().collect())
                    .collect(),
            ),
            MenuTarget::Shell(ids) => WireTarget::Shell(ids),
            MenuTarget::Background(path) => {
                WireTarget::Background(path.as_os_str().encode_wide().collect())
            }
        },
    };
    let mut child = Command::new(env::current_exe().map_err(|error| error.to_string())?)
        .arg(WORKER_ARG)
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    // Windows grants foreground permission to the child while Altove owns the foreground.
    // The helper checks the effective permission before displaying any window.
    let _ = unsafe { AllowSetForegroundWindow(child.id()) };
    let mut input = child.stdin.take().expect("piped worker input");
    let output = child.stdout.take().expect("piped worker output");
    let (events, event_rx) = flume::bounded(2);
    let reader = thread::Builder::new()
        .name("altove-native-menu-ipc".into())
        .spawn(move || {
            let mut output = BufReader::new(output);
            while let Ok(Some(event)) = read_message(&mut output) {
                if events.send(event).is_err() {
                    break;
                }
            }
        });
    let mut popup_window = None;
    let result = if let Err(error) = reader {
        Err(error.to_string())
    } else if let Err(error) = write_message(&mut input, &wire) {
        Err(error.to_string())
    } else {
        wait_for_menu(
            request.token,
            state,
            results,
            &mut input,
            &event_rx,
            &mut popup_window,
        )
    };
    drop(input);
    drop(event_rx);
    if !matches!(
        result,
        Ok(NativeOutcome::AppAction(_) | NativeOutcome::Invoked)
    ) && menu_phase(state, request.token) != Some(Phase::Confirmed)
    {
        if let Some(window) = popup_window {
            let hwnd = HWND(window as *mut _);
            let mut process = 0;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) };
            if process == child.id() {
                let _ = unsafe { PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0)) };
                // Let Windows end menu tracking so the helper can restore the previous owner.
                for _ in 0..5 {
                    if child.try_wait().is_ok_and(|status| status.is_some()) {
                        return result;
                    }
                    thread::sleep(POLL);
                }
            }
        }
        let _ = child.kill();
    }
    let _ = child.wait();
    result
}

fn wait_for_menu(
    token: u64,
    state: &State,
    results: &Sender<MenuResult>,
    input: &mut impl Write,
    events: &Receiver<WireEvent>,
    popup_window: &mut Option<isize>,
) -> Result<NativeOutcome, String> {
    let mut deadline = Some(Instant::now() + STARTUP_TIMEOUT);
    let mut authorized = false;
    loop {
        match menu_phase(state, token) {
            None => return Ok(NativeOutcome::Dismissed),
            Some(Phase::Confirmed) if !authorized => {
                write_message(&mut *input, &true).map_err(|error| error.to_string())?;
                authorized = true;
                deadline = None;
            }
            _ => {}
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err("Windows のメニューから応答がない".into());
        }
        match events.recv_timeout(POLL) {
            Ok(WireEvent::Ready(window)) => {
                *popup_window = Some(window);
                deadline = None;
            }
            Ok(WireEvent::Choosing) => {
                *popup_window = None;
                deadline = Some(Instant::now() + STARTUP_TIMEOUT);
            }
            Ok(WireEvent::Selected) => {
                let mut active = state.lock().unwrap();
                let Some(menu) = active
                    .as_mut()
                    .filter(|menu| menu.token == token && menu.phase == Phase::Opening)
                else {
                    return Ok(NativeOutcome::Dismissed);
                };
                menu.phase = Phase::Selected;
                drop(active);
                results
                    .send_timeout(
                        MenuResult {
                            token,
                            result: Ok(NativeOutcome::Selected),
                        },
                        POLL,
                    )
                    .map_err(|_| "メニューの確認を要求できない".to_owned())?;
                deadline = Some(Instant::now() + CONFIRM_TIMEOUT);
            }
            Ok(WireEvent::Dismissed) => return Ok(NativeOutcome::Dismissed),
            Ok(WireEvent::Invoked) => return Ok(NativeOutcome::Invoked),
            Ok(WireEvent::AppAction(action)) => return Ok(NativeOutcome::AppAction(action)),
            Ok(WireEvent::Failed(error)) => return Err(error),
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => {
                return Err("Windows のメニューが終了した".into());
            }
        }
    }
}

pub fn try_worker() -> bool {
    if env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(WORKER_ARG)) {
        return false;
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let result = (|| {
        let request = read_message(&mut input)
            .map_err(|error| error.to_string())?
            .ok_or("メニューの要求がない")?;
        worker_menu(request, &mut input, &mut output)
    })();
    let _ = write_message(&mut output, &result.unwrap_or_else(WireEvent::Failed));
    true
}

struct Apartment;

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

struct Popup(HMENU);

impl Drop for Popup {
    fn drop(&mut self) {
        let _ = unsafe { DestroyMenu(self.0) };
    }
}

struct MenuWindow(HWND);

impl MenuWindow {
    fn new() -> Result<Self, String> {
        let class_name = w!("AltoveNativeMenuOwner");
        // The helper owns the popup and hosts Shell extensions in its STA.
        let module =
            unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(|error| error.to_string())?;
        let instance = HINSTANCE(module.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(menu_window_proc),
            hInstance: instance,
            lpszClassName: class_name,
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(Error::from_win32().to_string());
        }
        unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map(Self)
        .map_err(|error| error.to_string())
    }
}

impl Drop for MenuWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

struct MenuHandlers {
    version3: Option<IContextMenu3>,
    version2: Option<IContextMenu2>,
}

unsafe extern "system" fn menu_window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let is_menu_message = match message {
        WM_DRAWITEM | WM_MEASUREITEM => wparam.0 == 0,
        WM_INITMENUPOPUP | WM_MENUCHAR => true,
        _ => false,
    };
    if is_menu_message {
        // The pointer is installed only during TrackPopupMenuEx on this thread.
        let handlers = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const MenuHandlers;
        if let Some(handlers) = unsafe { handlers.as_ref() } {
            let mut result = LRESULT(0);
            if let Some(menu) = &handlers.version3 {
                if unsafe { menu.HandleMenuMsg2(message, wparam, lparam, Some(&mut result)) }
                    .is_ok()
                {
                    return result;
                }
            } else if message != WM_MENUCHAR
                && let Some(menu) = &handlers.version2
                && unsafe { menu.HandleMenuMsg(message, wparam, lparam) }.is_ok()
            {
                return LRESULT(isize::from(matches!(message, WM_DRAWITEM | WM_MEASUREITEM)));
            }
        }
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn worker_menu(
    request: WireRequest,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<WireEvent, String> {
    unsafe { OleInitialize(None) }.map_err(|error| error.to_string())?;
    let _ole = Apartment;
    let host = MenuWindow::new()?;
    let popup = Popup(unsafe { CreatePopupMenu() }.map_err(|error| error.to_string())?);
    let parent_window = HWND(request.owner as *mut _);
    let (menu, items) = create_menu(host.0, &request.target)?;
    unsafe { AppendMenuW(popup.0, MF_STRING, 5, w!("Altove の操作…")) }
        .map_err(|error| error.to_string())?;
    if matches!(request.target, WireTarget::Background(_)) {
        for (id, label) in [
            (1, w!("表示…")),
            (2, w!("並べ替え…")),
            (3, w!("グループ化…")),
            (4, w!("再読み込み")),
        ] {
            unsafe { AppendMenuW(popup.0, MF_STRING, id, label) }
                .map_err(|error| error.to_string())?;
        }
    } else if matches!(request.target, WireTarget::Paths(_)) {
        unsafe { AppendMenuW(popup.0, MF_STRING, 6, w!("親フォルダーを開く")) }
            .map_err(|error| error.to_string())?;
    }
    unsafe { AppendMenuW(popup.0, MF_SEPARATOR, 0, PCWSTR::null()) }
        .map_err(|error| error.to_string())?;
    let before = unsafe { GetMenuItemCount(Some(popup.0)) };
    let mut flags = CMF_EXTENDEDVERBS;
    if matches!(&request.target, WireTarget::Paths(paths) if paths.len() == 1) {
        flags |= CMF_CANRENAME;
    }
    let query = unsafe {
        menu.QueryContextMenu(
            popup.0,
            before as u32,
            FIRST_NATIVE_ID,
            LAST_NATIVE_ID,
            flags,
        )
    };
    query.ok().map_err(|error| error.to_string())?;
    if unsafe { GetMenuItemCount(Some(popup.0)) } <= before {
        return Err("Windows からメニュー項目を取得できない".into());
    }
    if !unsafe { IsWindow(Some(parent_window)) }.as_bool()
        || unsafe { GetForegroundWindow() } != parent_window
    {
        return Err("Altove のウィンドウが最前面にない".into());
    }
    let handlers = MenuHandlers {
        version3: menu.cast().ok(),
        version2: menu.cast().ok(),
    };
    let _ = unsafe { ShowWindow(host.0, SW_SHOWNOACTIVATE) };
    if !unsafe { SetForegroundWindow(host.0) }.as_bool() {
        return Err("Windows メニューにフォーカスを移せない".into());
    }
    let ready = write_message(&mut *output, &WireEvent::Ready(host.0.0 as isize));
    let id = if ready.is_ok() {
        unsafe {
            SetWindowLongPtrW(host.0, GWLP_USERDATA, (&raw const handlers) as isize);
            let id = TrackPopupMenuEx(
                popup.0,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                request.x,
                request.y,
                host.0,
                None,
            )
            .0 as u32;
            SetWindowLongPtrW(host.0, GWLP_USERDATA, 0);
            let _ = PostMessageW(Some(host.0), WM_NULL, WPARAM(0), LPARAM(0));
            id
        }
    } else {
        0
    };
    if unsafe { GetForegroundWindow() } == host.0 {
        let _ = unsafe { SetForegroundWindow(parent_window) };
    }
    let _ = unsafe { ShowWindow(host.0, SW_HIDE) };
    ready.map_err(|error| error.to_string())?;
    match id {
        0 => return Ok(WireEvent::Dismissed),
        1 => return Ok(WireEvent::AppAction(MenuAction::View)),
        2 => return Ok(WireEvent::AppAction(MenuAction::Sort)),
        3 => return Ok(WireEvent::AppAction(MenuAction::Group)),
        4 => return Ok(WireEvent::AppAction(MenuAction::Refresh)),
        5 => return Ok(WireEvent::AppAction(MenuAction::Altove)),
        6 => return Ok(WireEvent::AppAction(MenuAction::OpenParent)),
        FIRST_NATIVE_ID..=LAST_NATIVE_ID => {}
        _ => return Err("Windows のメニュー項目を認識できない".into()),
    }
    let ordinal = id - FIRST_NATIVE_ID;
    if ordinal >= (query.0 as u32 & 0xffff) {
        return Err("Windows のメニュー項目が範囲外".into());
    }
    write_message(&mut *output, &WireEvent::Choosing).map_err(|error| error.to_string())?;
    if let Some(action) = command_action(&request.target, command_verb(&menu, ordinal).as_deref()) {
        return Ok(WireEvent::AppAction(action));
    }
    write_message(output, &WireEvent::Selected).map_err(|error| error.to_string())?;
    if read_message::<bool>(input).map_err(|error| error.to_string())? != Some(true) {
        return Ok(WireEvent::Dismissed);
    }
    let command = CMINVOKECOMMANDINFO {
        cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
        fMask: SEE_MASK_NOASYNC,
        hwnd: host.0,
        lpVerb: PCSTR(ordinal as usize as *const u8),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { menu.InvokeCommand(&command) }.map_err(|error| error.to_string())?;
    drop(menu);
    drop(items);
    Ok(WireEvent::Invoked)
}

fn command_verb(menu: &IContextMenu, ordinal: u32) -> Option<String> {
    const BUFFER_SIZE: usize = 128;
    let mut wide = [0_u16; BUFFER_SIZE];
    let result = unsafe {
        menu.GetCommandString(
            ordinal as usize,
            GCS_VERBW,
            None,
            PSTR(wide.as_mut_ptr().cast()),
            BUFFER_SIZE as u32,
        )
    };
    if result.is_ok() {
        let units = wide
            .split_at(
                wide.iter()
                    .position(|unit| *unit == 0)
                    .unwrap_or(BUFFER_SIZE),
            )
            .0;
        if !units.is_empty() {
            return String::from_utf16(units).ok();
        }
    }
    let mut ansi = [0_u8; BUFFER_SIZE];
    unsafe {
        menu.GetCommandString(
            ordinal as usize,
            GCS_VERBA,
            None,
            PSTR(ansi.as_mut_ptr()),
            BUFFER_SIZE as u32,
        )
    }
    .ok()?;
    let verb = ansi.split(|byte| *byte == 0).next()?;
    String::from_utf8(verb.to_vec()).ok()
}

fn command_action(target: &WireTarget, verb: Option<&str>) -> Option<MenuAction> {
    let verb = verb?.to_ascii_lowercase();
    match (target, verb.as_str()) {
        (WireTarget::Paths(_), "copy") => Some(MenuAction::Copy),
        (WireTarget::Paths(_), "cut") => Some(MenuAction::Cut),
        (WireTarget::Paths(_) | WireTarget::Background(_), "paste") => Some(MenuAction::Paste),
        (WireTarget::Paths(items), "properties") if items.len() == 1 => {
            Some(MenuAction::Properties)
        }
        (WireTarget::Shell(items), "properties") if items.len() == 1 => {
            Some(MenuAction::Properties)
        }
        (WireTarget::Paths(items), "rename") if items.len() == 1 => Some(MenuAction::Rename),
        _ => None,
    }
}

fn create_menu(
    owner: HWND,
    target: &WireTarget,
) -> Result<(IContextMenu, Vec<NativePidl>), String> {
    let items = match target {
        WireTarget::Paths(paths) => paths
            .iter()
            .map(|path| NativePidl::from_path(&PathBuf::from(OsString::from_wide(path))))
            .collect::<Result<Vec<_>, _>>()?,
        WireTarget::Shell(ids) => ids
            .iter()
            .map(|id| NativePidl::from_bytes(id))
            .collect::<Result<Vec<_>, _>>()?,
        WireTarget::Background(path) => {
            let id = NativePidl::from_path(&PathBuf::from(OsString::from_wide(path)))?;
            let desktop = unsafe { SHGetDesktopFolder() }.map_err(|error| error.to_string())?;
            let folder: IShellFolder =
                unsafe { desktop.BindToObject(id.as_ptr(), None::<&IBindCtx>) }
                    .map_err(|error| error.to_string())?;
            let menu =
                unsafe { folder.CreateViewObject(owner) }.map_err(|error| error.to_string())?;
            return Ok((menu, vec![id]));
        }
    };
    let menu = item_context_menu(owner, &items)?;
    Ok((menu, items))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidated_native_selection_cannot_confirm_a_command() {
        let (requests, _request_rx) = flume::bounded(1);
        let active = State::default();
        *active.lock().unwrap() = Some(ActiveMenu {
            token: 4,
            phase: Phase::Selected,
        });
        let menu = NativeMenu {
            requests,
            active: active.clone(),
        };
        assert!(!menu.confirm(3));
        menu.cancel();
        assert!(!menu.confirm(4));
        let (_event_tx, event_rx) = flume::bounded(1);
        let (results, _result_rx) = flume::bounded(1);
        let mut pipe = Vec::new();
        let outcome = wait_for_menu(4, &active, &results, &mut pipe, &event_rx, &mut None);
        assert!(matches!(outcome, Ok(NativeOutcome::Dismissed)));
        assert!(pipe.is_empty());
    }

    #[test]
    fn identifies_clipboard_and_modeless_commands_for_dispatch_in_altove() {
        let item = WireTarget::Paths(vec![vec![65]]);
        let background = WireTarget::Background(vec![65]);
        assert_eq!(command_action(&item, Some("CuT")), Some(MenuAction::Cut));
        assert_eq!(
            command_action(&background, Some("paste")),
            Some(MenuAction::Paste)
        );
        assert_eq!(
            command_action(&item, Some("properties")),
            Some(MenuAction::Properties)
        );
        assert_eq!(command_action(&background, Some("copy")), None);
        assert_eq!(command_action(&item, Some("openwith")), None);
    }
}
