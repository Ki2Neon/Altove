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
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, Weak},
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
                MF_SEPARATOR, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE,
                SW_SHOWNORMAL, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TPM_RETURNCMD,
                TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_CANCELMODE, WM_DRAWITEM, WM_INITMENUPOPUP,
                WM_MEASUREITEM, WM_MENUCHAR, WM_NULL, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
    core::{Error, Interface, PCSTR, PCWSTR, PSTR, w},
};

use crate::shell::{NativePidl, PropertyItem, ShellRoot, item_context_menu};

#[path = "native_menu/icons.rs"]
mod icons;
#[path = "native_menu/themed.rs"]
mod themed;
pub use themed::{ThemedAction, ThemedContent, ThemedIcons, ThemedRowKind};

#[cfg(feature = "ui-test-visuals")]
#[path = "native_menu/test_desktop.rs"]
mod test_desktop;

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
    pub presentation: MenuPresentation,
    pub extended: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum MenuPresentation {
    Classic { include_altove_items: bool },
    Sidebar,
    Themed { canonical_verbs: bool },
}

pub enum MenuTarget {
    Paths(Vec<PathBuf>),
    Shell(Vec<Vec<u8>>),
    Background(PathBuf),
    Root(ShellRoot),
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
    OpenParent,
}

#[derive(Debug)]
pub enum NativeOutcome {
    Dismissed,
    Selected,
    Invoked,
    AppAction(MenuAction),
    Properties(Vec<PropertyItem>),
    Themed(ThemedContent),
    ThemedIcons(ThemedIcons),
    ThemedRejected { request: u64, message: String },
}

pub struct MenuResult {
    pub token: u64,
    pub result: Result<NativeOutcome, String>,
}

struct ActiveMenu {
    token: u64,
    phase: Phase,
    themed: Option<Sender<ThemedAction>>,
    worker: Option<(isize, u32)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Opening,
    Selected,
    Confirmed,
}

type State = Arc<Mutex<Option<ActiveMenu>>>;

pub struct NativeMenu {
    requests: Sender<QueuedMenu>,
    queued: Option<Receiver<QueuedMenu>>,
    active: State,
    changed: Sender<()>,
}

struct QueuedMenu {
    request: MenuRequest,
    started: Instant,
    themed: Option<Receiver<ThemedAction>>,
}

pub fn start() -> (NativeMenu, Receiver<MenuResult>) {
    let (requests, request_rx) = flume::bounded::<QueuedMenu>(1);
    let queued = request_rx.clone();
    let (results, result_rx) = flume::bounded(8);
    let (changed, changes) = flume::bounded(1);
    let active = State::default();
    let worker_state = active.clone();
    let broker = thread::Builder::new()
        .name("altove-native-menu".into())
        .spawn(move || {
            let helpers = HelperPool::shared();
            let perf = env::var_os("ALTOVE_PERF").is_some();
            while let Ok(request) = request_rx.recv() {
                let token = request.request.token;
                let result = run_menu(request, &worker_state, &results, &helpers, &changes, perf);
                let mut state = worker_state.lock().unwrap();
                if state.as_ref().is_some_and(|menu| menu.token == token) {
                    *state = None;
                    drop(state);
                    let _ = results.send_timeout(MenuResult { token, result }, POLL);
                }
            }
        });
    let queued = broker.is_ok().then_some(queued);
    (
        NativeMenu {
            requests,
            queued,
            active,
            changed,
        },
        result_rx,
    )
}

impl NativeMenu {
    pub fn show(&self, request: MenuRequest) -> Result<(), String> {
        let mut active = self.active.lock().unwrap();
        if active.is_some() {
            return Err("Windows のメニューは処理中".into());
        }
        // A replacement can be requested before the broker has read the canceled request.
        if let Some(queued) = &self.queued {
            let _ = queued.try_recv();
        }
        let token = request.token;
        let (actions, themed) = if matches!(request.presentation, MenuPresentation::Themed { .. }) {
            let (sender, receiver) = flume::bounded(1);
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        self.requests
            .try_send(QueuedMenu {
                request,
                started: Instant::now(),
                themed,
            })
            .map_err(|_| "Windows のメニューを起動できない".to_owned())?;
        *active = Some(ActiveMenu {
            token,
            phase: Phase::Opening,
            themed: actions,
            worker: None,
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
        if let Some((owner, pid)) = menu.worker
            && unsafe { GetForegroundWindow() } == HWND(owner as *mut _)
        {
            // The menu gesture can invalidate the grant made when the helper was dispatched.
            let _ = unsafe { AllowSetForegroundWindow(pid) };
        }
        menu.phase = Phase::Confirmed;
        let _ = self.changed.try_send(());
        true
    }

    pub fn cancel(&self) {
        let mut active = self.active.lock().unwrap();
        if active
            .as_ref()
            .is_some_and(|menu| menu.phase != Phase::Confirmed)
        {
            *active = None;
            let _ = self.changed.try_send(());
        }
    }

    pub fn themed_action(&self, token: u64, action: ThemedAction) -> bool {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .filter(|menu| menu.token == token && menu.phase == Phase::Opening)
            .and_then(|menu| menu.themed.as_ref())
            .is_some_and(|actions| actions.try_send(action).is_ok())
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
    presentation: MenuPresentation,
    extended: bool,
}

#[derive(Serialize, Deserialize)]
enum WireTarget {
    Paths(Vec<Vec<u16>>),
    Shell(Vec<Vec<u8>>),
    Background(Vec<u16>),
    Root(ShellRoot),
}

impl WireTarget {
    fn property_items(self) -> Vec<PropertyItem> {
        match self {
            Self::Paths(paths) => paths
                .into_iter()
                .map(|path| PropertyItem::File(OsString::from_wide(&path).into()))
                .collect(),
            Self::Shell(ids) => ids.into_iter().map(PropertyItem::Shell).collect(),
            Self::Background(path) => vec![PropertyItem::File(OsString::from_wide(&path).into())],
            Self::Root(root) => vec![PropertyItem::Root(root)],
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum WireEvent {
    Parked,
    ContextBound,
    Prepared,
    Ready(isize),
    Choosing,
    Selected,
    Dismissed,
    Invoked,
    AppAction(MenuAction),
    Themed(ThemedContent),
    ThemedIcons(ThemedIcons),
    ThemedRejected { request: u64, message: String },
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
        .as_ref()
        .filter(|menu| menu.token == token)
        .map(|menu| menu.phase)
}

struct HelperPool {
    parked: Mutex<Option<MenuHelper>>,
    refill: Sender<()>,
}

impl HelperPool {
    fn shared() -> Arc<Self> {
        static SHARED: Mutex<Weak<HelperPool>> = Mutex::new(Weak::new());
        let mut shared = SHARED.lock().unwrap();
        if let Some(pool) = shared.upgrade() {
            return pool;
        }

        let (refill, requests) = flume::bounded(1);
        let pool = Arc::new(Self {
            parked: Mutex::new(None),
            refill,
        });
        let weak = Arc::downgrade(&pool);
        let _ = thread::Builder::new()
            .name("altove-native-menu-spare".into())
            .spawn(move || {
                while requests.recv().is_ok() {
                    if weak
                        .upgrade()
                        .is_none_or(|pool| pool.parked.lock().unwrap().is_some())
                    {
                        continue;
                    }
                    // A parked helper has initialized OLE but never loaded the selected item's
                    // Shell extensions. Once used, the helper always exits.
                    if let Ok(helper) = MenuHelper::launch()
                        && matches!(
                            helper.events.recv_timeout(STARTUP_TIMEOUT),
                            Ok(WireEvent::Parked)
                        )
                        && let Some(pool) = weak.upgrade()
                    {
                        *pool.parked.lock().unwrap() = Some(helper);
                    }
                }
            });
        let _ = pool.refill.try_send(());
        *shared = Arc::downgrade(&pool);
        pool
    }

    fn dispatch(&self, request: &WireRequest) -> Result<(MenuHelper, bool), String> {
        let candidate = self.parked.lock().unwrap().take();
        let _ = self.refill.try_send(());
        if let Some(mut helper) = candidate
            && helper.send(request).is_ok()
        {
            return Ok((helper, true));
        }
        let mut helper = MenuHelper::launch()?;
        helper.send(request)?;
        Ok((helper, false))
    }
}

struct MenuHelper {
    child: Child,
    input: Option<ChildStdin>,
    events: Receiver<WireEvent>,
}

impl MenuHelper {
    fn launch() -> Result<Self, String> {
        let mut child = Command::new(env::current_exe().map_err(|error| error.to_string())?)
            .arg(WORKER_ARG)
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        let input = child.stdin.take().expect("piped worker input");
        let output = child.stdout.take().expect("piped worker output");
        let (sender, events) = flume::bounded(2);
        let helper = Self {
            child,
            input: Some(input),
            events,
        };
        thread::Builder::new()
            .name("altove-native-menu-ipc".into())
            .spawn(move || {
                let mut output = BufReader::new(output);
                while let Ok(Some(event)) = read_message(&mut output) {
                    if sender.send(event).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(helper)
    }

    fn send(&mut self, request: &WireRequest) -> Result<(), String> {
        // Grant the launcher permission at dispatch while Altove owns the foreground.
        let _ = unsafe { AllowSetForegroundWindow(self.child.id()) };
        write_message(self.input.as_mut().expect("worker input"), request)
            .map_err(|error| error.to_string())
    }

    fn finish(&mut self, popup: Option<isize>, finished: bool) {
        drop(self.input.take());
        let cancel = popup.is_some_and(|popup| {
            let window = HWND(popup as *mut _);
            let mut process = 0;
            unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
            process == self.child.id()
                && unsafe { PostMessageW(Some(window), WM_CANCELMODE, WPARAM(0), LPARAM(0)) }
                    .is_ok()
        });
        if finished || cancel {
            // Allow the owner window to restore foreground and the STA to release its resources.
            for _ in 0..5 {
                if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                    break;
                }
                thread::sleep(POLL);
            }
        }
    }
}

impl Drop for MenuHelper {
    fn drop(&mut self) {
        drop(self.input.take());
        if !self.child.try_wait().is_ok_and(|status| status.is_some()) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[derive(Clone, Copy)]
struct MenuTiming {
    started: Instant,
    warm: bool,
}

impl MenuTiming {
    fn sample(self, stage: &str) {
        eprintln!(
            "altove_perf native_menu_{stage} {:.3} {}",
            self.started.elapsed().as_secs_f64() * 1000.,
            u8::from(self.warm)
        );
    }
}

fn run_menu(
    queued: QueuedMenu,
    state: &State,
    results: &Sender<MenuResult>,
    helpers: &HelperPool,
    changes: &Receiver<()>,
    perf: bool,
) -> Result<NativeOutcome, String> {
    let QueuedMenu {
        request,
        started,
        themed,
    } = queued;
    if menu_phase(state, request.token).is_none() {
        return Ok(NativeOutcome::Dismissed);
    }
    let wire = WireRequest {
        owner: request.owner,
        x: request.x,
        y: request.y,
        presentation: request.presentation,
        extended: request.extended,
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
            MenuTarget::Root(root) => WireTarget::Root(root),
        },
    };
    let (mut helper, warm) = helpers.dispatch(&wire)?;
    if let Some(menu) = state
        .lock()
        .unwrap()
        .as_mut()
        .filter(|menu| menu.token == request.token)
    {
        menu.worker = Some((wire.owner, helper.child.id()));
    }
    let timing = perf.then_some(MenuTiming { started, warm });
    if let Some(timing) = timing {
        timing.sample("dispatch");
    }
    let mut popup_window = None;
    let result = if let Some(actions) = themed {
        themed::wait(
            request.token,
            state,
            results,
            &mut helper,
            actions,
            changes,
            timing,
        )
    } else {
        wait_for_menu(
            request.token,
            state,
            results,
            helper.input.as_mut().expect("worker input"),
            &helper.events,
            &mut popup_window,
            timing,
        )
    };
    helper.finish(
        popup_window,
        result.is_ok() && menu_phase(state, request.token).is_some(),
    );
    match result {
        Ok(NativeOutcome::AppAction(MenuAction::Properties)) => {
            Ok(NativeOutcome::Properties(wire.target.property_items()))
        }
        other => other,
    }
}

fn wait_for_menu(
    token: u64,
    state: &State,
    results: &Sender<MenuResult>,
    input: &mut impl Write,
    events: &Receiver<WireEvent>,
    popup_window: &mut Option<isize>,
    timing: Option<MenuTiming>,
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
            Ok(WireEvent::Parked) => {
                if let Some(timing) = timing {
                    timing.sample("ole_ready");
                }
            }
            Ok(WireEvent::ContextBound) => {
                if let Some(timing) = timing {
                    timing.sample("context_bound");
                }
            }
            Ok(WireEvent::Prepared) => {
                if let Some(timing) = timing {
                    timing.sample("prepared");
                }
            }
            Ok(WireEvent::Ready(window)) => {
                if let Some(timing) = timing {
                    timing.sample("ready");
                }
                *popup_window = Some(window);
                deadline = None;
            }
            Ok(WireEvent::Choosing) => {
                *popup_window = None;
                deadline = Some(Instant::now() + STARTUP_TIMEOUT);
            }
            Ok(WireEvent::Selected) => {
                if !request_confirmation(token, state, results)? {
                    return Ok(NativeOutcome::Dismissed);
                }
                deadline = Some(Instant::now() + CONFIRM_TIMEOUT);
            }
            Ok(WireEvent::Dismissed) => return Ok(NativeOutcome::Dismissed),
            Ok(WireEvent::Invoked) => return Ok(NativeOutcome::Invoked),
            Ok(WireEvent::AppAction(action)) => return Ok(NativeOutcome::AppAction(action)),
            Ok(
                WireEvent::Themed(_) | WireEvent::ThemedIcons(_) | WireEvent::ThemedRejected { .. },
            ) => {
                return Err("Windows メニューの応答が無効".into());
            }
            Ok(WireEvent::Failed(error)) => return Err(error),
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => {
                return Err("Windows のメニューが終了した".into());
            }
        }
    }
}

fn request_confirmation(
    token: u64,
    state: &State,
    results: &Sender<MenuResult>,
) -> Result<bool, String> {
    let mut active = state.lock().unwrap();
    let Some(menu) = active
        .as_mut()
        .filter(|menu| menu.token == token && menu.phase == Phase::Opening)
    else {
        return Ok(false);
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
    Ok(true)
}

pub fn try_worker() -> bool {
    if env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(WORKER_ARG)) {
        return false;
    }
    let mut output = io::stdout().lock();
    let result = (|| {
        unsafe { OleInitialize(None) }.map_err(|error| error.to_string())?;
        let _ole = Apartment;
        write_message(&mut output, &WireEvent::Parked).map_err(|error| error.to_string())?;
        let request = read_message::<WireRequest>(&mut io::stdin().lock())
            .map_err(|error| error.to_string())?;
        match request {
            Some(request) => match request.presentation {
                MenuPresentation::Themed { canonical_verbs } => {
                    themed::worker(request, canonical_verbs, &mut output)
                }
                MenuPresentation::Classic { .. } | MenuPresentation::Sidebar => {
                    worker_menu(request, &mut io::stdin().lock(), &mut output)
                }
            },
            None => Ok(WireEvent::Dismissed),
        }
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
    let host = MenuWindow::new()?;
    let parent_window = HWND(request.owner as *mut _);
    // Menu bitmaps must remain valid until the menu is destroyed.
    let mut bitmap_items = icons::BitmapItems::new(parent_window);
    let popup = Popup(unsafe { CreatePopupMenu() }.map_err(|error| error.to_string())?);
    let (menu, items) = create_menu(host.0, &request.target)?;
    if env::var_os("ALTOVE_PERF").is_some() {
        write_message(&mut *output, &WireEvent::ContextBound).map_err(|error| error.to_string())?;
    }
    if matches!(
        request.presentation,
        MenuPresentation::Classic {
            include_altove_items: true
        }
    ) {
        use md_icons::outlined::*;
        let altove_items: &[(u32, &str, &str)] = match &request.target {
            WireTarget::Background(_) => &[
                (1, "表示…", ICON_VIEW_LIST),
                (2, "並べ替え…", ICON_SORT),
                (3, "グループ化…", ICON_CATEGORY),
                (4, "再読み込み", ICON_REFRESH),
            ],
            WireTarget::Paths(_) => &[(6, "親フォルダーを開く", ICON_DRIVE_FOLDER_UPLOAD)],
            WireTarget::Shell(_) | WireTarget::Root(_) => &[],
        };
        if !altove_items.is_empty() {
            icons::BitmapItems::share_check_and_icon_column(popup.0)?;
            for &(id, label, svg) in altove_items {
                bitmap_items.append(popup.0, id, label, svg)?;
            }
            unsafe { AppendMenuW(popup.0, MF_SEPARATOR, 0, PCWSTR::null()) }
                .map_err(|error| error.to_string())?;
        }
    }
    let before = unsafe { GetMenuItemCount(Some(popup.0)) };
    let flags = menu_flags(&request);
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
    write_message(&mut *output, &WireEvent::Prepared).map_err(|error| error.to_string())?;
    #[cfg(feature = "ui-test-visuals")]
    let private_visual_test = test_desktop::allows_background_menu(parent_window);
    #[cfg(not(feature = "ui-test-visuals"))]
    let private_visual_test = false;
    if !unsafe { IsWindow(Some(parent_window)) }.as_bool()
        || (!private_visual_test && unsafe { GetForegroundWindow() } != parent_window)
    {
        return Err("Altove のウィンドウが最前面にない".into());
    }
    let handlers = MenuHandlers {
        version3: menu.cast().ok(),
        version2: menu.cast().ok(),
    };
    let _ = unsafe { ShowWindow(host.0, SW_SHOWNOACTIVATE) };
    if !private_visual_test && !unsafe { SetForegroundWindow(host.0) }.as_bool() {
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
    ready.map_err(|error| error.to_string())?;
    let finish_menu = |outcome| {
        if unsafe { GetForegroundWindow() } == host.0 {
            let _ = unsafe { SetForegroundWindow(parent_window) };
        }
        let _ = unsafe { ShowWindow(host.0, SW_HIDE) };
        Ok(outcome)
    };
    match id {
        0 => return finish_menu(WireEvent::Dismissed),
        1 => return finish_menu(WireEvent::AppAction(MenuAction::View)),
        2 => return finish_menu(WireEvent::AppAction(MenuAction::Sort)),
        3 => return finish_menu(WireEvent::AppAction(MenuAction::Group)),
        4 => return finish_menu(WireEvent::AppAction(MenuAction::Refresh)),
        6 => return finish_menu(WireEvent::AppAction(MenuAction::OpenParent)),
        FIRST_NATIVE_ID..=LAST_NATIVE_ID => {}
        _ => return Err("Windows のメニュー項目を認識できない".into()),
    }
    let ordinal = id - FIRST_NATIVE_ID;
    if ordinal >= (query.0 as u32 & 0xffff) {
        return Err("Windows のメニュー項目が範囲外".into());
    }
    write_message(&mut *output, &WireEvent::Choosing).map_err(|error| error.to_string())?;
    if let Some(action) = command_action(&request.target, command_verb(&menu, ordinal).as_deref())
        && (!matches!(request.presentation, MenuPresentation::Sidebar)
            || action != MenuAction::Rename)
    {
        return finish_menu(WireEvent::AppAction(action));
    }
    let _ = unsafe { ShowWindow(host.0, SW_HIDE) };
    write_message(output, &WireEvent::Selected).map_err(|error| error.to_string())?;
    if read_message::<bool>(input).map_err(|error| error.to_string())? != Some(true)
        || !unsafe { IsWindow(Some(parent_window)) }.as_bool()
    {
        return Ok(WireEvent::Dismissed);
    }
    let command = CMINVOKECOMMANDINFO {
        cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
        fMask: SEE_MASK_NOASYNC,
        hwnd: parent_window,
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

fn menu_flags(request: &WireRequest) -> u32 {
    let mut flags = if request.extended {
        CMF_EXTENDEDVERBS
    } else {
        0
    };
    if !matches!(request.presentation, MenuPresentation::Sidebar)
        && matches!(&request.target, WireTarget::Paths(paths) if paths.len() == 1)
    {
        flags |= CMF_CANRENAME;
    }
    flags
}

fn command_action(target: &WireTarget, verb: Option<&str>) -> Option<MenuAction> {
    let verb = verb?.to_ascii_lowercase();
    match (target, verb.as_str()) {
        (WireTarget::Paths(_), "copy") => Some(MenuAction::Copy),
        (WireTarget::Paths(_), "cut") => Some(MenuAction::Cut),
        (WireTarget::Paths(_) | WireTarget::Background(_), "paste") => Some(MenuAction::Paste),
        (WireTarget::Paths(items), "properties") if !items.is_empty() => {
            Some(MenuAction::Properties)
        }
        (WireTarget::Shell(items), "properties") if items.len() == 1 => {
            Some(MenuAction::Properties)
        }
        (WireTarget::Background(_) | WireTarget::Root(_), "properties") => {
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
        WireTarget::Root(root) => vec![NativePidl::from_root(*root)?],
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
        let (requests, queued) = flume::bounded(1);
        let active = State::default();
        *active.lock().unwrap() = Some(ActiveMenu {
            token: 4,
            phase: Phase::Selected,
            themed: None,
            worker: None,
        });
        let menu = NativeMenu {
            requests,
            queued: Some(queued),
            active: active.clone(),
            changed: flume::bounded(1).0,
        };
        assert!(!menu.confirm(3));
        menu.cancel();
        assert!(!menu.confirm(4));
        let (_event_tx, event_rx) = flume::bounded(1);
        let (results, _result_rx) = flume::bounded(1);
        let mut pipe = Vec::new();
        let outcome = wait_for_menu(4, &active, &results, &mut pipe, &event_rx, &mut None, None);
        assert!(matches!(outcome, Ok(NativeOutcome::Dismissed)));
        assert!(pipe.is_empty());
    }

    #[test]
    fn preparing_a_helper_does_not_select_or_authorize_a_command() {
        let active = State::default();
        *active.lock().unwrap() = Some(ActiveMenu {
            token: 9,
            phase: Phase::Opening,
            themed: None,
            worker: None,
        });
        let (events, event_rx) = flume::bounded(3);
        let (results, result_rx) = flume::bounded(1);
        events.send(WireEvent::Parked).unwrap();
        events.send(WireEvent::Prepared).unwrap();
        events.send(WireEvent::Dismissed).unwrap();
        let mut input = Vec::new();
        let result = wait_for_menu(9, &active, &results, &mut input, &event_rx, &mut None, None);
        assert!(matches!(result, Ok(NativeOutcome::Dismissed)));
        assert!(matches!(menu_phase(&active, 9), Some(Phase::Opening)));
        assert!(result_rx.is_empty());
        assert!(input.is_empty());
    }

    #[test]
    fn themed_actions_require_the_current_unconfirmed_menu_token() {
        let (requests, queued) = flume::bounded(1);
        let (actions, action_rx) = flume::bounded(1);
        let active = State::default();
        *active.lock().unwrap() = Some(ActiveMenu {
            token: 10,
            phase: Phase::Opening,
            themed: Some(actions),
            worker: None,
        });
        let menu = NativeMenu {
            requests,
            queued: Some(queued),
            active: active.clone(),
            changed: flume::bounded(1).0,
        };
        let action = ThemedAction::Invoke {
            branch: 2,
            position: 5,
        };
        assert!(!menu.themed_action(9, action));
        assert!(menu.themed_action(10, action));
        assert_eq!(action_rx.try_recv(), Ok(action));
        active.lock().unwrap().as_mut().unwrap().phase = Phase::Selected;
        assert!(!menu.themed_action(10, action));
        menu.cancel();
        assert!(!menu.confirm(10));
    }

    #[test]
    fn canceled_themed_request_can_be_replaced_before_the_broker_reads_it() {
        let (requests, queued) = flume::bounded(1);
        let menu = NativeMenu {
            requests,
            queued: Some(queued.clone()),
            active: State::default(),
            changed: flume::bounded(1).0,
        };
        let request = |token, presentation| MenuRequest {
            token,
            owner: 0,
            x: 0,
            y: 0,
            target: MenuTarget::Background(PathBuf::new()),
            presentation,
            extended: false,
        };
        menu.show(request(
            1,
            MenuPresentation::Themed {
                canonical_verbs: false,
            },
        ))
        .unwrap();
        menu.cancel();
        menu.show(request(
            2,
            MenuPresentation::Classic {
                include_altove_items: false,
            },
        ))
        .unwrap();
        assert_eq!(queued.try_recv().unwrap().request.token, 2);
    }

    #[test]
    fn only_an_extended_request_loads_extended_windows_verbs() {
        let mut request = WireRequest {
            owner: 0,
            x: 0,
            y: 0,
            target: WireTarget::Paths(vec![vec![65]]),
            presentation: MenuPresentation::Themed {
                canonical_verbs: false,
            },
            extended: false,
        };
        assert_eq!(menu_flags(&request), CMF_CANRENAME);
        request.extended = true;
        assert_eq!(menu_flags(&request), CMF_CANRENAME | CMF_EXTENDEDVERBS);
        request.target = WireTarget::Background(vec![65]);
        assert_eq!(menu_flags(&request), CMF_EXTENDEDVERBS);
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

    #[test]
    fn properties_handoff_keeps_the_original_menu_targets() {
        let paths = [r"C:\資料\作業 1.txt", r"C:\資料\作業 2.txt"];
        let target = WireTarget::Paths(paths.map(|path| path.encode_utf16().collect()).to_vec());
        assert_eq!(
            command_action(&target, Some("Properties")),
            Some(MenuAction::Properties)
        );
        let items = target.property_items();
        assert_eq!(items.len(), paths.len());
        for (item, path) in items.iter().zip(paths) {
            assert!(
                matches!(item, PropertyItem::File(actual) if actual == std::path::Path::new(path))
            );
        }
        let target = WireTarget::Background(r"C:\資料".encode_utf16().collect());
        assert_eq!(
            command_action(&target, Some("properties")),
            Some(MenuAction::Properties)
        );
        assert!(
            matches!(target.property_items().as_slice(), [PropertyItem::File(path)] if path == std::path::Path::new(r"C:\資料"))
        );
        let target = WireTarget::Root(ShellRoot::ThisPc);
        assert_eq!(
            command_action(&target, Some("properties")),
            Some(MenuAction::Properties)
        );
        assert!(matches!(
            target.property_items().as_slice(),
            [PropertyItem::Root(ShellRoot::ThisPc)]
        ));
    }

    #[test]
    fn navigation_shell_roots_provide_native_context_menu_items() {
        unsafe { OleInitialize(None) }.unwrap();
        let _apartment = Apartment;
        for root in [
            ShellRoot::Home,
            ShellRoot::ThisPc,
            ShellRoot::Network,
            ShellRoot::RecycleBin,
        ] {
            let (menu, _ids) = create_menu(HWND::default(), &WireTarget::Root(root))
                .unwrap_or_else(|error| panic!("{root:?}: {error}"));
            let popup = Popup(unsafe { CreatePopupMenu() }.unwrap());
            unsafe { menu.QueryContextMenu(popup.0, 0, FIRST_NATIVE_ID, LAST_NATIVE_ID, 0) }
                .ok()
                .unwrap_or_else(|error| panic!("{root:?}: {error}"));
            assert!(unsafe { GetMenuItemCount(Some(popup.0)) } > 0, "{root:?}");
        }
    }
}
