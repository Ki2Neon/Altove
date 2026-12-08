use std::{
    cell::Cell,
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs, io,
    mem::size_of,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use flume::{Receiver, Sender, TryRecvError, TrySendError};
use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_DROP, DV_E_FORMATETC, E_NOTIMPL, ERROR_CANCELLED, GlobalFree, HANDLE,
            HGLOBAL, HWND, NO_ERROR, S_OK, WAIT_FAILED, WIN32_ERROR,
        },
        NetworkManagement::WNet::{RESOURCETYPE_DISK, WNetConnectionDialog, WNetDisconnectDialog},
        Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY,
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, DVASPECT_CONTENT, FORMATETC,
                IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
            },
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard,
                RegisterClipboardFormatW,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE,
                OleFlushClipboard, OleGetClipboard, OleInitialize, OleSetClipboard,
                OleUninitialize, ReleaseStgMedium,
            },
            Threading::{CreateEventW, INFINITE, SetEvent},
        },
        UI::{
            Input::KeyboardAndMouse::{GetCapture, GetKeyState, ReleaseCapture, VK_LBUTTON},
            Shell::{
                CIDLData_CreateFromIDArray, CMINVOKECOMMANDINFO, COPYENGINE_E_CANCELLED,
                COPYENGINE_E_USER_CANCELLED, COPYENGINE_S_ALREADY_DONE,
                COPYENGINE_S_COLLISIONRESOLVED, COPYENGINE_S_DONT_PROCESS_CHILDREN,
                COPYENGINE_S_KEEP_BOTH, COPYENGINE_S_MERGE, Common::ITEMIDLIST, DROPFILES,
                FILEOPERATION_FLAGS, FOF_NORECURSEREPARSE, FOF_WANTNUKEWARNING, FOFX_ADDUNDORECORD,
                FOFX_RECYCLEONDELETE, FOLDERID_ComputerFolder, FOLDERID_NetworkFolder,
                FOLDERID_RecycleBinFolder, FileOperation, IContextMenu, IFileOperation,
                IFileOperationProgressSink, IFileOperationProgressSink_Impl, ILClone, ILFree,
                ILIsParent, ILRemoveLastID, IShellFolder, IShellItem, SEE_MASK_FLAG_NO_UI,
                SEE_MASK_IDLIST, SEE_MASK_INVOKEIDLIST, SEE_MASK_NOASYNC, SHBindToParent,
                SHCreateItemFromIDList, SHCreateItemFromParsingName, SHELLEXECUTEINFOW,
                SHEmptyRecycleBinW, SHGetIDListFromObject, SHGetKnownFolderIDList,
                SHMultiFileProperties, SHOpenFolderAndSelectItems, ShellExecuteExW,
            },
            WindowsAndMessaging::{
                DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
                QS_ALLINPUT, SW_SHOWNORMAL, TranslateMessage, WM_QUIT,
            },
        },
    },
    core::{Error, HRESULT, Interface, PCSTR, PCWSTR, Ref, implement, s, w},
};

const CAPACITY: usize = 16;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) enum ShellRoot {
    Home,
    ThisPc,
    Network,
    RecycleBin,
}

#[derive(Debug)]
pub(crate) enum PropertyItem {
    File(PathBuf),
    Shell(Vec<u8>),
    Root(ShellRoot),
}

pub enum Action {
    Open(PathBuf),
    OpenShell(Vec<u8>),
    Reveal(PathBuf),
    NewFolder {
        parent: PathBuf,
        name: OsString,
    },
    Rename {
        path: PathBuf,
        name: OsString,
    },
    Delete(Vec<PathBuf>),
    DeleteFilesPermanently(Vec<PathBuf>),
    Transfer {
        paths: Vec<PathBuf>,
        destination: PathBuf,
        cut: bool,
    },
    Clipboard {
        paths: Vec<PathBuf>,
        cut: bool,
    },
    Paste {
        destination: PathBuf,
        sequence: u32,
    },
    Properties(Vec<PropertyItem>),
    Restore(Vec<Vec<u8>>),
    DeletePermanently(Vec<Vec<u8>>),
    EmptyRecycleBin,
    MapNetworkDrive,
    DisconnectNetworkDrive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Success,
    Partial,
    Canceled,
    Failure,
}

pub struct Outcome {
    pub key: u64,
    pub status: Status,
    pub message: String,
    pub changed: Vec<PathBuf>,
    _slot: Slot,
}

pub struct Shell {
    requests: Option<Sender<Request>>,
    wake: Option<Arc<OwnedHandle>>,
    outstanding: Arc<AtomicUsize>,
    init_error: Option<String>,
}

struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

struct Request {
    key: u64,
    owner: isize,
    action: Action,
    slot: Slot,
}

pub fn start() -> (Shell, Receiver<Outcome>) {
    let (requests, request_rx) = flume::bounded(CAPACITY);
    let (results, result_rx) = flume::bounded(CAPACITY);
    let mut service = Shell {
        requests: Some(requests),
        wake: None,
        outstanding: Arc::default(),
        init_error: None,
    };
    let worker = (|| -> Result<_, String> {
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|error| error.to_string())?;
        // CreateEventW returned a unique handle that OwnedHandle closes after both peers finish.
        let wake = Arc::new(unsafe { OwnedHandle::from_raw_handle(handle.0) });
        let worker_wake = Arc::clone(&wake);
        thread::Builder::new()
            .name("altove-shell".into())
            .spawn(move || run(&worker_wake, request_rx, results))
            .map_err(|error| error.to_string())?;
        Ok(wake)
    })();
    match worker {
        Ok(wake) => service.wake = Some(wake),
        Err(error) => service.init_error = Some(format!("Shell を起動できない: {error}")),
    }
    (service, result_rx)
}

impl Shell {
    pub fn try_submit(&self, key: u64, owner: isize, action: Action) -> Result<(), String> {
        if let Some(error) = &self.init_error {
            return Err(error.clone());
        }
        self.outstanding
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < CAPACITY).then_some(count + 1)
            })
            .map_err(|_| "ファイル操作の待ち行列が満杯。完了後に再試行".to_owned())?;
        let request = Request {
            key,
            owner,
            action,
            slot: Slot(Arc::clone(&self.outstanding)),
        };
        let requests = self.requests.as_ref().expect("live Shell has a sender");
        requests.try_send(request).map_err(|error| match error {
            TrySendError::Full(_) => "ファイル操作の待ち行列が満杯。完了後に再試行".to_owned(),
            TrySendError::Disconnected(_) => "Shell が停止した".to_owned(),
        })?;
        self.signal();
        Ok(())
    }

    fn signal(&self) {
        if let Some(handle) = &self.wake {
            // The event stays valid while either peer holds its Arc.
            let _ = unsafe { SetEvent(HANDLE(handle.as_raw_handle())) };
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.requests.take();
        self.signal();
    }
}

pub fn clipboard_sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

struct OleApartment;

impl OleApartment {
    fn initialize() -> windows::core::Result<Self> {
        // OLE initializes a COM STA on the calling worker thread.
        unsafe { OleInitialize(None)? };
        Ok(Self)
    }
}

impl Drop for OleApartment {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

fn run(wake: &OwnedHandle, requests: Receiver<Request>, results: Sender<Outcome>) {
    let apartment = OleApartment::initialize();
    let handles = [HANDLE(wake.as_raw_handle())];
    loop {
        if !dispatch_messages() {
            return;
        }
        match requests.try_recv() {
            Ok(request) => {
                let (report, changed) = match &apartment {
                    Ok(_) => execute(HWND(request.owner as *mut _), request.action),
                    Err(error) => (Report::failure("OLE 初期化", error), Vec::new()),
                };
                let outcome = Outcome {
                    key: request.key,
                    status: report.status,
                    message: report.message,
                    changed,
                    _slot: request.slot,
                };
                // An accepted request reserves an outcome slot, so this cannot wait for the UI.
                if results.send(outcome).is_err() {
                    return;
                }
            }
            Err(TryRecvError::Disconnected) => return,
            Err(TryRecvError::Empty) => {
                let status = unsafe {
                    MsgWaitForMultipleObjects(Some(&handles), false, INFINITE, QS_ALLINPUT)
                };
                if status == WAIT_FAILED {
                    return;
                }
            }
        }
    }
}

fn dispatch_messages() -> bool {
    let mut message = MSG::default();
    // Pump the STA queue even when there are no filesystem requests.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            if message.message == WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    true
}

struct Report {
    status: Status,
    message: String,
}

impl Report {
    fn success(message: &str) -> Self {
        Self {
            status: Status::Success,
            message: message.into(),
        }
    }

    fn failure(label: &str, error: impl std::fmt::Display) -> Self {
        Self {
            status: Status::Failure,
            message: format!("{label}失敗: {error}"),
        }
    }
}

enum FileAction {
    Create {
        parent: PathBuf,
        name: OsString,
    },
    Rename {
        path: PathBuf,
        name: OsString,
    },
    Recycle(Vec<PathBuf>),
    DeleteFilesPermanently(Vec<PathBuf>),
    DeletePermanently(Vec<Vec<u8>>),
    Transfer {
        paths: Vec<PathBuf>,
        destination: PathBuf,
        cut: bool,
    },
}

impl FileAction {
    fn label(&self) -> &'static str {
        match self {
            Self::Create { .. } => "フォルダー作成",
            Self::Rename { .. } => "名前変更",
            Self::Recycle(_) => "削除",
            Self::DeleteFilesPermanently(_) | Self::DeletePermanently(_) => "完全削除",
            Self::Transfer { cut: true, .. } => "移動",
            Self::Transfer { cut: false, .. } => "コピー",
        }
    }

    fn changed_directories(&self) -> Vec<PathBuf> {
        let mut directories = BTreeSet::new();
        let parents = match self {
            Self::Create { parent, .. } => {
                directories.insert(parent.clone());
                &[][..]
            }
            Self::Rename { path, .. } => std::slice::from_ref(path),
            Self::Recycle(paths) | Self::DeleteFilesPermanently(paths) => paths.as_slice(),
            Self::DeletePermanently(_) => &[][..],
            Self::Transfer {
                paths, destination, ..
            } => {
                directories.insert(destination.clone());
                paths.as_slice()
            }
        };
        directories.extend(
            parents
                .iter()
                .filter_map(|path| path.parent().map(Path::to_owned)),
        );
        directories.into_iter().collect()
    }
}

fn execute(owner: HWND, action: Action) -> (Report, Vec<PathBuf>) {
    let action = match action {
        Action::Open(path) => {
            let report = shell_open(owner, &path).map_or_else(
                |error| Report::failure("ファイルを開く操作", error),
                |_| Report::success("ファイルを開いた"),
            );
            return (report, Vec::new());
        }
        Action::OpenShell(bytes) => {
            let result = NativePidl::from_bytes(&bytes)
                .and_then(|id| execute_pidl(owner, &id, PCWSTR::null()));
            return (
                report_at("Shell 項目を開く", "Shell 項目を開いた", result),
                Vec::new(),
            );
        }
        Action::Reveal(path) => {
            let result = NativePidl::from_path(&path).and_then(|id| {
                unsafe { SHOpenFolderAndSelectItems(id.as_ptr(), None, 0) }
                    .map_err(|error| error.to_string())
            });
            return (
                report_at("Explorer で表示", "Explorer で項目を選択した", result),
                Vec::new(),
            );
        }
        Action::Clipboard { paths, cut } => {
            let report = publish_clipboard(owner, &paths, cut).map_or_else(
                |error| Report::failure("クリップボードへの登録", error),
                |_| {
                    Report::success(if cut {
                        "切り取りをクリップボードに設定"
                    } else {
                        "クリップボードにコピーした"
                    })
                },
            );
            return (report, Vec::new());
        }
        Action::Paste {
            destination,
            sequence,
        } => return paste(owner, destination, sequence),
        Action::Properties(items) => {
            let report = show_properties(owner, &items);
            return (
                report_at("プロパティ", "プロパティを開いた", report),
                Vec::new(),
            );
        }
        Action::Restore(bytes) => {
            let report = (|| {
                let ids = bytes
                    .iter()
                    .map(|id| NativePidl::from_bytes(id))
                    .collect::<Result<Vec<_>, _>>()?;
                let menu = item_context_menu(owner, &ids)?;
                invoke_verb(owner, &menu, s!("undelete"))
            })();
            return (
                report_at("ごみ箱から復元", "Windows に復元を要求した", report),
                Vec::new(),
            );
        }
        Action::EmptyRecycleBin => {
            let result = unsafe { SHEmptyRecycleBinW(Some(owner), PCWSTR::null(), 0) };
            let report = windows_report("ごみ箱を空にする", "ごみ箱を空にした", result);
            return (report, Vec::new());
        }
        Action::MapNetworkDrive => {
            let result = unsafe { WNetConnectionDialog(owner, RESOURCETYPE_DISK.0) };
            return (
                network_report("ネットワーク ドライブの割り当て", result),
                Vec::new(),
            );
        }
        Action::DisconnectNetworkDrive => {
            let result = unsafe { WNetDisconnectDialog(Some(owner), RESOURCETYPE_DISK.0) };
            return (
                network_report("ネットワーク ドライブの切断", result),
                Vec::new(),
            );
        }
        Action::NewFolder { parent, name } => FileAction::Create { parent, name },
        Action::Rename { path, name } => FileAction::Rename { path, name },
        Action::Delete(paths) => FileAction::Recycle(paths),
        Action::DeleteFilesPermanently(paths) => FileAction::DeleteFilesPermanently(paths),
        Action::DeletePermanently(ids) => FileAction::DeletePermanently(ids),
        Action::Transfer {
            paths,
            destination,
            cut,
        } => FileAction::Transfer {
            paths,
            destination,
            cut,
        },
    };
    run_file_operation(owner, action)
}

fn wide_nul(text: &OsStr) -> Result<Vec<u16>, String> {
    let mut wide: Vec<_> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err("NUL を含むパスや名前は使用できない".into());
    }
    wide.push(0);
    Ok(wide)
}

fn report_at(label: &str, success: &str, result: Result<(), String>) -> Report {
    result.map_or_else(
        |error| Report::failure(label, error),
        |_| Report::success(success),
    )
}

fn windows_report(label: &str, success: &str, result: windows::core::Result<()>) -> Report {
    match result {
        Err(error) if is_cancellation(error.code()) => Report {
            status: Status::Canceled,
            message: format!("{label}を中断した"),
        },
        result => report_at(label, success, result.map_err(|error| error.to_string())),
    }
}

fn network_report(label: &str, result: WIN32_ERROR) -> Report {
    if result.0 == u32::MAX || result == ERROR_CANCELLED {
        return Report {
            status: Status::Canceled,
            message: format!("{label}を中断した"),
        };
    }
    if result == NO_ERROR {
        return Report::success(&format!("{label}が完了した"));
    }
    Report::failure(label, Error::from_hresult(result.to_hresult()))
}

fn file_name(name: &OsStr) -> Result<Vec<u16>, String> {
    let wide = wide_nul(name)?;
    let units = &wide[..wide.len() - 1];
    if units.is_empty()
        || units
            .iter()
            .any(|unit| *unit < 32 || "<>:\"/\\|?*".encode_utf16().any(|invalid| invalid == *unit))
        || matches!(units.last(), Some(32 | 46))
    {
        return Err("有効なファイル名を入力".into());
    }
    Ok(wide)
}

fn shell_item(path: &Path) -> Result<IShellItem, String> {
    let wide = wide_nul(path.as_os_str())?;
    // The UTF-16 buffer remains alive for this synchronous call.
    unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn shell_open(owner: HWND, path: &Path) -> Result<(), String> {
    let wide = wide_nul(path.as_os_str())?;
    let directory = path
        .parent()
        .map(|parent| wide_nul(parent.as_os_str()))
        .transpose()?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: owner,
        lpFile: PCWSTR(wide.as_ptr()),
        lpDirectory: directory
            .as_ref()
            .map_or(PCWSTR::null(), |path| PCWSTR(path.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|error| error.to_string())
}

struct Pidl(*mut ITEMIDLIST);

impl Drop for Pidl {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

pub(crate) struct NativePidl(PidlData);

enum PidlData {
    Shell(Pidl),
    Copied(Vec<u16>),
}

impl NativePidl {
    pub(crate) fn from_path(path: &Path) -> Result<Self, String> {
        Self::from_item(&shell_item(path)?)
    }

    fn from_item(item: &IShellItem) -> Result<Self, String> {
        unsafe { SHGetIDListFromObject(item) }
            .map(|id| Self(PidlData::Shell(Pidl(id))))
            .map_err(|error| error.to_string())
    }

    pub(crate) fn from_root(root: ShellRoot) -> Result<Self, String> {
        let folder = match root {
            ShellRoot::Home => {
                // Earlier Windows 11 builds expose the same destination as Quick Access.
                let item = unsafe {
                    SHCreateItemFromParsingName(
                        w!("::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}"),
                        None,
                    )
                    .or_else(|_| {
                        SHCreateItemFromParsingName(
                            w!("::{679f85cb-0220-4080-b29b-5540cc05aab6}"),
                            None,
                        )
                    })
                }
                .map_err(|error| error.to_string())?;
                return Self::from_item(&item);
            }
            ShellRoot::ThisPc => &FOLDERID_ComputerFolder,
            ShellRoot::Network => &FOLDERID_NetworkFolder,
            ShellRoot::RecycleBin => &FOLDERID_RecycleBinFolder,
        };
        unsafe { SHGetKnownFolderIDList(folder, 0, None) }
            .map(|id| Self(PidlData::Shell(Pidl(id))))
            .map_err(|error| error.to_string())
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if !valid_pidl_bytes(bytes) {
            return Err("Shell 項目の識別子が無効".into());
        }
        let mut aligned = vec![0_u16; bytes.len().div_ceil(2)];
        // Each PIDL fragment starts with a native-endian 16-bit byte count.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), aligned.as_mut_ptr().cast(), bytes.len())
        };
        Ok(Self(PidlData::Copied(aligned)))
    }

    pub(crate) fn as_ptr(&self) -> *const ITEMIDLIST {
        match &self.0 {
            PidlData::Shell(id) => id.0.cast_const(),
            PidlData::Copied(id) => id.as_ptr().cast(),
        }
    }
}

fn valid_pidl_bytes(mut bytes: &[u8]) -> bool {
    loop {
        let Some(header) = bytes.get(..2) else {
            return false;
        };
        let size = usize::from(u16::from_le_bytes([header[0], header[1]]));
        if size == 0 {
            return bytes.len() == 2;
        }
        if size < 2 || size > bytes.len() {
            return false;
        }
        bytes = &bytes[size..];
    }
}

struct ClonedPidl(*mut ITEMIDLIST);

impl Drop for ClonedPidl {
    fn drop(&mut self) {
        unsafe { ILFree(Some(self.0)) };
    }
}

pub(crate) fn item_context_menu(owner: HWND, ids: &[NativePidl]) -> Result<IContextMenu, String> {
    shell_ui_object(owner, ids)
}

fn shell_ui_object<T: Interface>(owner: HWND, ids: &[NativePidl]) -> Result<T, String> {
    let first = ids.first().ok_or("項目を選択")?;
    let parent_id = ClonedPidl(unsafe { ILClone(first.as_ptr()) });
    if parent_id.0.is_null() || !unsafe { ILRemoveLastID(Some(parent_id.0)) }.as_bool() {
        return Err("親フォルダーを取得できない".into());
    }
    if ids
        .iter()
        .any(|id| !unsafe { ILIsParent(parent_id.0, id.as_ptr(), true) }.as_bool())
    {
        return Err("同じフォルダー内の項目を選択".into());
    }
    let mut children = Vec::with_capacity(ids.len());
    let mut parent = None;
    for id in ids {
        let mut child = ptr::null_mut();
        // Each returned child points inside its live absolute PIDL.
        let folder: IShellFolder = unsafe { SHBindToParent(id.as_ptr(), Some(&mut child)) }
            .map_err(|error| error.to_string())?;
        parent.get_or_insert(folder);
        children.push(child.cast_const());
    }
    let parent = parent.ok_or("項目を選択")?;
    unsafe { parent.GetUIObjectOf(owner, &children, None) }.map_err(|error| error.to_string())
}

fn execute_pidl(owner: HWND, id: &NativePidl, verb: PCWSTR) -> Result<(), String> {
    let item_mask = if verb.is_null() {
        SEE_MASK_IDLIST
    } else {
        SEE_MASK_INVOKEIDLIST
    };
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | item_mask,
        hwnd: owner,
        lpVerb: verb,
        lpIDList: id.as_ptr().cast_mut().cast(),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|error| error.to_string())
}

fn show_properties(owner: HWND, items: &[PropertyItem]) -> Result<(), String> {
    let ids = items
        .iter()
        .map(|item| match item {
            PropertyItem::File(path) => NativePidl::from_path(path),
            PropertyItem::Shell(pidl) => NativePidl::from_bytes(pidl),
            PropertyItem::Root(root) => NativePidl::from_root(*root),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if let [id] = ids.as_slice() {
        return execute_pidl(owner, id, w!("properties"));
    }
    let data: IDataObject = shell_ui_object(owner, &ids)?;
    unsafe { SHMultiFileProperties(&data, 0) }.map_err(|error| error.to_string())
}

/// Runs the Shell drag loop on the UI thread. Returns false if the drag was canceled.
pub fn drag_files(paths: &[PathBuf], owner: isize) -> Result<bool, String> {
    let owner = HWND(owner as *mut _);
    let data = drag_file_data(owner, paths)?;
    // The Shell takes capture only while the initiating logical button is still held.
    if unsafe { GetCapture() } != owner
        || unsafe { GetKeyState(i32::from(VK_LBUTTON.0)) } >= 0
        || unsafe { ReleaseCapture() }.is_err()
    {
        return Ok(false);
    }
    let mut effect = DROPEFFECT_NONE;
    // The generated wrapper discards the success HRESULT. DRAGDROP_S_DROP also
    // covers optimized Shell moves that return DROPEFFECT_NONE to the source.
    #[link(name = "shell32")]
    unsafe extern "system" {
        #[link_name = "SHDoDragDrop"]
        fn shell_drag(
            owner: HWND,
            data: *mut std::ffi::c_void,
            source: *mut std::ffi::c_void,
            allowed: DROPEFFECT,
            effect: *mut DROPEFFECT,
        ) -> HRESULT;
    }
    let result = unsafe {
        shell_drag(
            owner,
            data.as_raw(),
            ptr::null_mut(),
            DROPEFFECT_COPY | DROPEFFECT_MOVE,
            &mut effect,
        )
    };
    result.ok().map_err(|error| error.to_string())?;
    Ok(result == DRAGDROP_S_DROP)
}

fn drag_file_data(owner: HWND, paths: &[PathBuf]) -> Result<IDataObject, String> {
    let first = paths.first().ok_or("項目を選択")?;
    let ids = paths
        .iter()
        .map(|path| NativePidl::from_path(path))
        .collect::<Result<Vec<_>, _>>()?;
    if paths.iter().any(|path| path.parent() != first.parent()) {
        return mixed_file_data(paths, &ids);
    }
    let Ok(data) = shell_ui_object::<IDataObject>(owner, &ids) else {
        return mixed_file_data(paths, &ids);
    };
    let format = clipboard_format(CF_HDROP.0);
    if unsafe { data.QueryGetData(&format) } != S_OK {
        let hdrop = serialize_hdrop(paths)?;
        if set_global_medium(&data, &format, &hdrop).is_err() {
            return mixed_file_data(paths, &ids);
        }
    }
    Ok(data)
}

fn publish_clipboard(owner: HWND, paths: &[PathBuf], cut: bool) -> Result<(), String> {
    let first = paths.first().ok_or("項目を選択")?;
    let ids = paths
        .iter()
        .map(|path| NativePidl::from_path(path))
        .collect::<Result<Vec<_>, _>>()?;
    if paths.iter().any(|path| path.parent() != first.parent()) {
        return publish_mixed_clipboard(paths, &ids, cut);
    }
    let menu = item_context_menu(owner, &ids)?;
    invoke_verb(owner, &menu, if cut { s!("cut") } else { s!("copy") })
}

fn mixed_file_data(paths: &[PathBuf], ids: &[NativePidl]) -> Result<IDataObject, String> {
    let hdrop = serialize_hdrop(paths)?;
    let absolute: Vec<_> = ids.iter().map(NativePidl::as_ptr).collect();
    // A null parent identifies Desktop and permits fully qualified PIDLs.
    let data = unsafe { CIDLData_CreateFromIDArray(ptr::null(), Some(&absolute)) }
        .map_err(|error| error.to_string())?;
    set_global_medium(&data, &clipboard_format(CF_HDROP.0), &hdrop)
        .map_err(|error| error.to_string())?;
    Ok(data)
}

fn publish_mixed_clipboard(paths: &[PathBuf], ids: &[NativePidl], cut: bool) -> Result<(), String> {
    let data = mixed_file_data(paths, ids)?;
    let preferred_format = clipboard_format(shell_format(w!("Preferred DropEffect"))?);
    let preferred = if cut {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT_COPY
    };
    set_global_medium(&data, &preferred_format, &preferred.0.to_le_bytes())
        .map_err(|error| error.to_string())?;
    // The complete object replaces the previous clipboard in one OLE call.
    unsafe { OleSetClipboard(&data) }.map_err(|error| error.to_string())?;
    // Persist the formats if this window closes before a paste. On failure OLE
    // still owns the complete live object previously published by OleSetClipboard.
    let _ = unsafe { OleFlushClipboard() };
    Ok(())
}

fn invoke_verb(owner: HWND, menu: &IContextMenu, verb: PCSTR) -> Result<(), String> {
    let command = CMINVOKECOMMANDINFO {
        cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
        fMask: SEE_MASK_NOASYNC,
        hwnd: owner,
        lpVerb: verb,
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { menu.InvokeCommand(&command) }.map_err(|error| error.to_string())
}

fn paste(owner: HWND, destination: PathBuf, sequence: u32) -> (Report, Vec<PathBuf>) {
    let (data, paths, cut) = match read_clipboard(sequence) {
        Ok(data) => data,
        Err(error) => return (Report::failure("貼り付け", error), Vec::new()),
    };
    let (mut report, changed) = run_file_operation(
        owner,
        FileAction::Transfer {
            paths,
            destination,
            cut,
        },
    );
    if cut && report.status == Status::Success {
        // The Shell already moved the originals. Sending Performed DropEffect=MOVE
        // as well would ask the source to delete them a second time.
        if let Err(error) = complete_cut(&data, owner, sequence) {
            report
                .message
                .push_str(&format!("（クリップボード通知失敗: {error}）"));
        }
    }
    (report, changed)
}

fn clipboard_format(format: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: format,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

fn shell_format(name: PCWSTR) -> Result<u16, String> {
    let format = unsafe { RegisterClipboardFormatW(name) };
    if format == 0 {
        return Err(Error::from_win32().to_string());
    }
    Ok(format as u16)
}

struct ClipboardMedium(STGMEDIUM);

impl Drop for ClipboardMedium {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

impl ClipboardMedium {
    fn bytes(&self) -> Result<GlobalBytes<'_>, String> {
        if self.0.tymed != TYMED_HGLOBAL.0 as u32 {
            return Err("Windows クリップボード形式が正しくない".into());
        }
        // The active STGMEDIUM union field is known from tymed.
        let handle = unsafe { self.0.u.hGlobal };
        let length = unsafe { GlobalSize(handle) };
        if length == 0 || length > isize::MAX as usize {
            return Err("クリップボードにデータがない".into());
        }
        let pointer = unsafe { GlobalLock(handle) }.cast::<u8>();
        if pointer.is_null() {
            return Err(Error::from_win32().to_string());
        }
        // This read-only borrow ends before the lock or owning medium is released.
        let bytes = unsafe { std::slice::from_raw_parts(pointer, length) };
        Ok(GlobalBytes { handle, bytes })
    }
}

struct GlobalBytes<'a> {
    handle: HGLOBAL,
    bytes: &'a [u8],
}

impl Drop for GlobalBytes<'_> {
    fn drop(&mut self) {
        let _ = unsafe { GlobalUnlock(self.handle) };
    }
}

fn read_clipboard(sequence: u32) -> Result<(IDataObject, Vec<PathBuf>, bool), String> {
    if clipboard_sequence() != sequence {
        return Err("クリップボードが変化した。貼り付けを再実行".into());
    }
    let data = unsafe { OleGetClipboard() }.map_err(|error| error.to_string())?;
    let medium = ClipboardMedium(
        unsafe { data.GetData(&clipboard_format(CF_HDROP.0)) }
            .map_err(|_| "クリップボードにファイルやフォルダーがない".to_owned())?,
    );
    let paths = parse_hdrop(medium.bytes()?.bytes)?;
    let preferred = clipboard_format(shell_format(w!("Preferred DropEffect"))?);
    let cut = if unsafe { data.QueryGetData(&preferred) }.is_ok() {
        let medium = ClipboardMedium(
            unsafe { data.GetData(&preferred) }.map_err(|error| error.to_string())?,
        );
        let bytes = medium.bytes()?;
        let effect = bytes
            .bytes
            .get(..4)
            .and_then(|value| value.try_into().ok())
            .map(u32::from_le_bytes)
            .ok_or("クリップボードの移動・コピー指定を読めない")?;
        effect == DROPEFFECT_MOVE.0
    } else {
        false
    };
    if clipboard_sequence() != sequence {
        return Err("クリップボードが変化した。貼り付けを再実行".into());
    }
    Ok((data, paths, cut))
}

fn parse_hdrop(bytes: &[u8]) -> Result<Vec<PathBuf>, String> {
    let malformed = "クリップボードのファイル一覧が正しくない";
    let header = bytes.get(..size_of::<DROPFILES>()).ok_or(malformed)?;
    let offset = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    let wide = u32::from_le_bytes(header[16..20].try_into().unwrap());
    if offset < header.len() || !offset.is_multiple_of(2) || wide == 0 {
        return Err(malformed.into());
    }
    let payload = bytes.get(offset..).ok_or(malformed)?;
    let mut paths = Vec::new();
    let mut name = Vec::new();
    for pair in payload.chunks_exact(2) {
        match u16::from_le_bytes([pair[0], pair[1]]) {
            0 if name.is_empty() => {
                return if paths.is_empty() {
                    Err(malformed.into())
                } else {
                    Ok(paths)
                };
            }
            0 => {
                let path = PathBuf::from(OsString::from_wide(&name));
                if !path.is_absolute() {
                    return Err(malformed.into());
                }
                paths.push(path);
                name.clear();
            }
            unit => name.push(unit),
        }
    }
    Err(malformed.into())
}

fn serialize_hdrop(paths: &[PathBuf]) -> Result<Vec<u8>, String> {
    if paths.is_empty() || paths.iter().any(|path| !path.is_absolute()) {
        return Err("ファイル転送には完全修飾されたパスが必要".into());
    }
    let header_size = size_of::<DROPFILES>();
    let mut bytes = vec![0; header_size];
    bytes[..4].copy_from_slice(&(header_size as u32).to_le_bytes());
    bytes[16..20].copy_from_slice(&1_u32.to_le_bytes());
    for path in paths {
        for unit in wide_nul(path.as_os_str())? {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    Ok(bytes)
}

fn complete_cut(data: &IDataObject, owner: HWND, sequence: u32) -> windows::core::Result<()> {
    if sequence == 0 || clipboard_sequence() != sequence {
        return Ok(());
    }
    match acknowledge_move(data) {
        Err(error) if matches!(error.code(), E_NOTIMPL | DV_E_FORMATETC) => {
            consume_clipboard(owner, sequence)
        }
        result => result,
    }
}

struct ClipboardLock;

impl Drop for ClipboardLock {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn consume_clipboard(owner: HWND, sequence: u32) -> windows::core::Result<()> {
    let owner = (!owner.0.is_null()).then_some(owner);
    if let Err(error) = unsafe { OpenClipboard(owner) } {
        return if clipboard_sequence() == sequence {
            Err(error)
        } else {
            Ok(())
        };
    }
    let _lock = ClipboardLock;
    // Explorer may supply an OLE proxy that cannot accept Paste Succeeded.
    // Recheck while holding the clipboard so a newer copy or cut is never consumed.
    if clipboard_sequence() == sequence {
        unsafe { EmptyClipboard()? };
    }
    Ok(())
}

fn acknowledge_move(data: &IDataObject) -> windows::core::Result<()> {
    let id = unsafe { RegisterClipboardFormatW(w!("Paste Succeeded")) };
    if id == 0 {
        return Err(Error::from_win32());
    }
    set_global_medium(
        data,
        &clipboard_format(id as u16),
        &DROPEFFECT_MOVE.0.to_le_bytes(),
    )
}

fn set_global_medium(
    data: &IDataObject,
    format: &FORMATETC,
    bytes: &[u8],
) -> windows::core::Result<()> {
    let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len())? };
    let pointer = unsafe { GlobalLock(handle) }.cast::<u8>();
    if pointer.is_null() {
        let error = Error::from_win32();
        let _ = unsafe { GlobalFree(Some(handle)) };
        return Err(error);
    }
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len()) };
    let _ = unsafe { GlobalUnlock(handle) };
    let medium = ClipboardMedium(STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: handle },
        ..Default::default()
    });
    unsafe { data.SetData(format, &medium.0, true)? };
    // SetData takes ownership exactly when it succeeds with fRelease set.
    std::mem::forget(medium);
    Ok(())
}

fn run_file_operation(owner: HWND, action: FileAction) -> (Report, Vec<PathBuf>) {
    let changed = action.changed_directories();
    let report = perform_file_operation(owner, &action)
        .unwrap_or_else(|error| Report::failure(action.label(), error));
    (report, changed)
}

fn perform_file_operation(owner: HWND, action: &FileAction) -> Result<Report, String> {
    let operation: IFileOperation =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|error| error.to_string())?;
    let flags = match action {
        FileAction::Recycle(_) => {
            FOFX_ADDUNDORECORD | FOF_NORECURSEREPARSE | FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING
        }
        FileAction::DeleteFilesPermanently(_) | FileAction::DeletePermanently(_) => {
            FOF_NORECURSEREPARSE | FOF_WANTNUKEWARNING
        }
        _ => FOFX_ADDUNDORECORD | FOF_NORECURSEREPARSE,
    };
    setup_operation(&operation, owner, flags)?;
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    match action {
        FileAction::Create { parent, name } => {
            let folder = shell_item(parent)?;
            let name = file_name(name)?;
            let (sink, result) = item_sink();
            unsafe {
                operation.NewItem(
                    &folder,
                    FILE_ATTRIBUTE_DIRECTORY.0,
                    PCWSTR(name.as_ptr()),
                    PCWSTR::null(),
                    &sink,
                )
            }
            .map_err(|error| error.to_string())?;
            items.push((result, None));
        }
        FileAction::Rename { path, name } => {
            let item = shell_item(path)?;
            let name = file_name(name)?;
            let (sink, result) = item_sink();
            unsafe { operation.RenameItem(&item, PCWSTR(name.as_ptr()), &sink) }
                .map_err(|error| error.to_string())?;
            items.push((result, None));
        }
        FileAction::Recycle(paths) | FileAction::DeleteFilesPermanently(paths) => {
            for path in paths {
                let queued = queue_item(path, |item, sink| unsafe {
                    operation.DeleteItem(item, sink)
                });
                match queued {
                    Ok(result) => items.push((result, None)),
                    Err(error) => skipped.push(error),
                }
            }
        }
        FileAction::DeletePermanently(ids) => {
            for bytes in ids {
                let queued = (|| {
                    let id = NativePidl::from_bytes(bytes)?;
                    let item: IShellItem = unsafe { SHCreateItemFromIDList(id.as_ptr()) }
                        .map_err(|error| error.to_string())?;
                    let (sink, result) = item_sink();
                    unsafe { operation.DeleteItem(&item, &sink) }
                        .map_err(|error| error.to_string())?;
                    Ok(result)
                })();
                match queued {
                    Ok(result) => items.push((result, None)),
                    Err(error) => skipped.push(error),
                }
            }
        }
        FileAction::Transfer {
            paths,
            destination,
            cut,
        } => {
            let folder = shell_item(destination)?;
            for path in paths {
                if *cut && path.parent() == Some(destination.as_path()) {
                    skipped.push(format!("{} はすでに移動先にある", path.display()));
                    continue;
                }
                let queued = queue_item(path, |item, sink| unsafe {
                    if *cut {
                        operation.MoveItem(item, &folder, PCWSTR::null(), sink)
                    } else {
                        operation.CopyItem(item, &folder, PCWSTR::null(), sink)
                    }
                });
                match queued {
                    Ok(result) => items.push((result, cut.then_some(path.as_path()))),
                    Err(error) => skipped.push(error),
                }
            }
        }
    }
    if items.is_empty() {
        return Err(skipped
            .into_iter()
            .next()
            .unwrap_or_else(|| "項目を選択".into()));
    }
    let completed = unsafe { operation.PerformOperations() };
    // PerformOperations can return success even if a user canceled or skipped work.
    let aborted = unsafe { operation.GetAnyOperationsAborted() };
    let output: Vec<_> = items
        .iter()
        .map(|(item, moved_source)| {
            let mut result = item.get();
            if let Some(source) = moved_source
                && result.confirmed()
            {
                // A merged directory can retain skipped children after its Shell callback.
                // Confirm the original is gone before reporting a complete cut/paste.
                result.move_unconfirmed = !fs::symlink_metadata(source)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
            }
            result
        })
        .collect();
    Ok(summarize(
        action.label(),
        &output,
        &skipped,
        completed,
        aborted,
    ))
}

fn setup_operation(
    operation: &IFileOperation,
    owner: HWND,
    flags: FILEOPERATION_FLAGS,
) -> Result<(), String> {
    unsafe {
        if !owner.0.is_null() {
            operation
                .SetOwnerWindow(owner)
                .map_err(|error| error.to_string())?;
        }
        operation
            .SetOperationFlags(flags)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn queue_item(
    path: &Path,
    queue: impl FnOnce(&IShellItem, &IFileOperationProgressSink) -> windows::core::Result<()>,
) -> Result<Rc<Cell<ItemResult>>, String> {
    let item = shell_item(path)?;
    let (sink, result) = item_sink();
    queue(&item, &sink).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(result)
}

#[derive(Clone, Copy, Default)]
struct ItemResult {
    completed: bool,
    failed: Option<HRESULT>,
    canceled: bool,
    move_unconfirmed: bool,
}

impl ItemResult {
    fn confirmed(&self) -> bool {
        self.completed && self.failed.is_none() && !self.canceled && !self.move_unconfirmed
    }
}

fn is_cancellation(status: HRESULT) -> bool {
    matches!(status, COPYENGINE_E_CANCELLED | COPYENGINE_E_USER_CANCELLED)
        || status == ERROR_CANCELLED.to_hresult()
}

fn summarize(
    label: &str,
    items: &[ItemResult],
    skipped: &[String],
    attempted: windows::core::Result<()>,
    aborted: windows::core::Result<windows_core::BOOL>,
) -> Report {
    let confirmed = items.iter().filter(|item| item.confirmed()).count();
    let total = items.len() + skipped.len();
    let canceled = aborted.as_ref().is_ok_and(|aborted| aborted.as_bool())
        || attempted
            .as_ref()
            .is_err_and(|error| is_cancellation(error.code()))
        || items.iter().any(|item| item.canceled);
    let status = if confirmed == total && !canceled && attempted.is_ok() && aborted.is_ok() {
        Status::Success
    } else if items.iter().any(|item| item.completed) {
        Status::Partial
    } else if canceled {
        Status::Canceled
    } else {
        Status::Failure
    };
    let state = match status {
        Status::Success => "完了",
        Status::Partial => "一部完了",
        Status::Canceled => "中断",
        Status::Failure => "失敗",
    };
    let diagnostic = skipped
        .first()
        .cloned()
        .or_else(|| {
            attempted
                .err()
                .or_else(|| aborted.err())
                .map(|error| error.to_string())
        })
        .or_else(|| {
            items.iter().find_map(|item| item.failed).map(|status| {
                if status.is_err() {
                    Error::from_hresult(status).to_string()
                } else {
                    format!("Shell が項目を完了しなかった (0x{:08X})", status.0 as u32)
                }
            })
        })
        .or_else(|| {
            items
                .iter()
                .any(|item| item.move_unconfirmed)
                .then(|| "移動元からすべての項目が移動したことを確認できない".into())
        });
    let mut message = format!("{label}{state} ({confirmed}/{total} 件)");
    if let Some(diagnostic) = diagnostic {
        message.push_str(": ");
        message.push_str(&diagnostic);
    }
    Report { status, message }
}

#[implement(IFileOperationProgressSink)]
struct ItemSink {
    result: Rc<Cell<ItemResult>>,
}

fn item_sink() -> (IFileOperationProgressSink, Rc<Cell<ItemResult>>) {
    let result = Rc::new(Cell::new(ItemResult::default()));
    let sink = ItemSink {
        result: Rc::clone(&result),
    }
    .into();
    (sink, result)
}

impl ItemSink_Impl {
    fn record(&self, status: HRESULT) -> windows::core::Result<()> {
        let mut result = self.result.get();
        if is_cancellation(status) {
            result.canceled = true;
        } else if matches!(
            status,
            S_OK | COPYENGINE_S_ALREADY_DONE
                | COPYENGINE_S_COLLISIONRESOLVED
                | COPYENGINE_S_DONT_PROCESS_CHILDREN
                | COPYENGINE_S_KEEP_BOTH
                | COPYENGINE_S_MERGE
        ) {
            result.completed = true;
        } else {
            result.failed.get_or_insert(status);
        }
        self.result.set(result);
        Ok(())
    }
}

impl IFileOperationProgressSink_Impl for ItemSink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> windows::core::Result<()> {
        Ok(())
    }
    fn PreRenameItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        result: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.record(result)
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        result: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.record(result)
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        result: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.record(result)
    }
    fn PreDeleteItem(&self, _: u32, _: Ref<'_, IShellItem>) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        result: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.record(result)
    }
    fn PreNewItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        result: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.record(result)
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::COPYENGINE_S_USER_IGNORED;

    #[test]
    fn drag_data_offers_drop_paths_for_file_and_mixed_parent_folder() {
        let _apartment = OleApartment::initialize().unwrap();
        let file = std::env::current_exe().unwrap();
        let folder = file.parent().unwrap().to_path_buf();
        assert_ne!(file.parent(), folder.parent());

        for paths in [vec![file.clone()], vec![file, folder]] {
            let data = drag_file_data(HWND::default(), &paths).unwrap();
            let format = clipboard_format(CF_HDROP.0);
            assert_eq!(unsafe { data.QueryGetData(&format) }, S_OK);
            let medium = ClipboardMedium(unsafe { data.GetData(&format) }.unwrap());
            let dropped = parse_hdrop(medium.bytes().unwrap().bytes).unwrap();
            if paths.len() == 1 {
                assert_eq!(dropped.len(), 1);
                assert_eq!(
                    fs::canonicalize(&dropped[0]).unwrap(),
                    fs::canonicalize(&paths[0]).unwrap()
                );
            } else {
                assert_eq!(dropped, paths);
            }
        }
    }

    #[test]
    fn shell_hdrop_roundtrips_unicode_paths_from_different_parents() {
        let first = OsString::from_wide(&[67, 58, 92, 0xd800, 46, 116, 120, 116]);
        let paths = vec![
            PathBuf::from(first),
            PathBuf::from(r"\\server\share\日本語.txt"),
        ];
        let bytes = serialize_hdrop(&paths).unwrap();
        assert_eq!(parse_hdrop(&bytes).unwrap(), paths);
        assert!(serialize_hdrop(&[]).is_err());
        assert!(serialize_hdrop(&[PathBuf::from("child.txt")]).is_err());
    }

    #[test]
    fn copied_pidl_requires_a_complete_child_sequence() {
        assert!(valid_pidl_bytes(&[0, 0]));
        assert!(valid_pidl_bytes(&[3, 0, 0x42, 0, 0]));
        assert!(!valid_pidl_bytes(&[0]));
        assert!(!valid_pidl_bytes(&[0, 0, 0]));
        assert!(!valid_pidl_bytes(&[1, 0, 0]));
        assert!(!valid_pidl_bytes(&[4, 0, 1, 2]));
        assert!(!valid_pidl_bytes(&[4, 0, 1]));
    }

    #[test]
    fn hdrop_preserves_windows_names_and_requires_a_complete_list() {
        let first = OsString::from_wide(&[67, 58, 92, 0xd800, 46, 116, 120, 116]);
        let second = OsString::from("D:\\日本語.txt");
        let mut bytes = vec![0; 20];
        bytes[0] = 20;
        bytes[16] = 1;
        for path in [&first, &second] {
            for unit in path.encode_wide().chain([0]) {
                bytes.extend(unit.to_le_bytes());
            }
        }
        assert!(parse_hdrop(&bytes).is_err());
        bytes.extend([0, 0]);
        assert_eq!(
            parse_hdrop(&bytes).unwrap(),
            [PathBuf::from(first), PathBuf::from(second)]
        );
        bytes[0] = 19;
        assert!(parse_hdrop(&bytes).is_err());
    }

    #[test]
    fn a_skip_or_abort_cannot_confirm_a_move() {
        let success = ItemResult {
            completed: true,
            ..ItemResult::default()
        };
        let skipped = ItemResult {
            failed: Some(COPYENGINE_S_USER_IGNORED),
            ..ItemResult::default()
        };
        let none = ItemResult::default();
        assert_eq!(
            summarize("移動", &[success], &[], Ok(()), Ok(false.into())).status,
            Status::Success
        );
        assert_eq!(
            summarize("移動", &[success, skipped], &[], Ok(()), Ok(false.into())).status,
            Status::Partial
        );
        assert_eq!(
            summarize("移動", &[none], &[], Ok(()), Ok(true.into())).status,
            Status::Canceled
        );
        assert_eq!(
            summarize("移動", &[none], &[], Ok(()), Ok(false.into())).status,
            Status::Failure
        );
    }

    #[test]
    fn accepted_request_finishes_even_when_there_are_no_items() {
        let (shell, outcomes) = start();
        shell.try_submit(77, 0, Action::Delete(Vec::new())).unwrap();
        let outcome = outcomes
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(outcome.key, 77);
        assert_eq!(outcome.status, Status::Failure);
        assert!(outcome.changed.is_empty());
    }
}
