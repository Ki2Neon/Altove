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
use windows::{
    Win32::{
        Foundation::{
            DV_E_FORMATETC, E_NOTIMPL, ERROR_CANCELLED, GlobalFree, HANDLE, HGLOBAL, HWND, S_OK,
            WAIT_FAILED,
        },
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
                CF_HDROP, DROPEFFECT_MOVE, OleGetClipboard, OleInitialize, OleUninitialize,
                ReleaseStgMedium,
            },
            Threading::{CreateEventW, INFINITE, SetEvent},
        },
        UI::{
            Shell::{
                CMINVOKECOMMANDINFO, COPYENGINE_E_CANCELLED, COPYENGINE_E_USER_CANCELLED,
                COPYENGINE_S_ALREADY_DONE, COPYENGINE_S_COLLISIONRESOLVED,
                COPYENGINE_S_DONT_PROCESS_CHILDREN, COPYENGINE_S_KEEP_BOTH, COPYENGINE_S_MERGE,
                Common::ITEMIDLIST, DROPFILES, FILEOPERATION_FLAGS, FOF_NORECURSEREPARSE,
                FOF_WANTNUKEWARNING, FOFX_ADDUNDORECORD, FOFX_RECYCLEONDELETE, FileOperation,
                IContextMenu, IFileOperation, IFileOperationProgressSink,
                IFileOperationProgressSink_Impl, IShellFolder, IShellItem, SEE_MASK_FLAG_NO_UI,
                SEE_MASK_NOASYNC, SHBindToParent, SHCreateItemFromParsingName, SHELLEXECUTEINFOW,
                SHGetIDListFromObject, ShellExecuteExW,
            },
            WindowsAndMessaging::{
                DispatchMessageW, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW,
                QS_ALLINPUT, SW_SHOWNORMAL, TranslateMessage, WM_QUIT,
            },
        },
    },
    core::{Error, HRESULT, PCWSTR, Ref, implement, s, w},
};

const CAPACITY: usize = 16;

pub enum Action {
    Open(PathBuf),
    NewFolder { parent: PathBuf, name: OsString },
    Rename { path: PathBuf, name: OsString },
    Delete(Vec<PathBuf>),
    Clipboard { paths: Vec<PathBuf>, cut: bool },
    Paste { destination: PathBuf, sequence: u32 },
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
    #[cfg(test)]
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
                    #[cfg(test)]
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
            Self::Recycle(paths) => paths.as_slice(),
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
        Action::NewFolder { parent, name } => FileAction::Create { parent, name },
        Action::Rename { path, name } => FileAction::Rename { path, name },
        Action::Delete(paths) => FileAction::Recycle(paths),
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

fn publish_clipboard(owner: HWND, paths: &[PathBuf], cut: bool) -> Result<(), String> {
    let first = paths.first().ok_or("項目を選択")?;
    if first.parent().is_none() || paths.iter().any(|path| path.parent() != first.parent()) {
        return Err("クリップボードに載せる項目は同じフォルダーで選択".into());
    }
    let ids = paths
        .iter()
        .map(|path| {
            let item = shell_item(path)?;
            unsafe { SHGetIDListFromObject(&item) }
                .map(Pidl)
                .map_err(|error| error.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut children = Vec::with_capacity(ids.len());
    let mut parent = None;
    for id in &ids {
        let mut child = ptr::null_mut();
        // The returned child points into id and is valid until InvokeCommand returns.
        let folder: IShellFolder =
            unsafe { SHBindToParent(id.0, Some(&mut child)) }.map_err(|error| error.to_string())?;
        parent.get_or_insert(folder);
        children.push(child.cast_const());
    }
    let parent = parent.ok_or("項目を選択")?;
    let menu: IContextMenu = unsafe { parent.GetUIObjectOf(owner, &children, None) }
        .map_err(|error| error.to_string())?;
    let command = CMINVOKECOMMANDINFO {
        cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
        fMask: SEE_MASK_NOASYNC,
        hwnd: owner,
        lpVerb: if cut { s!("cut") } else { s!("copy") },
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
    let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, size_of::<u32>())? };
    let pointer = unsafe { GlobalLock(handle) }.cast::<u32>();
    if pointer.is_null() {
        let error = Error::from_win32();
        let _ = unsafe { GlobalFree(Some(handle)) };
        return Err(error);
    }
    unsafe { pointer.write(DROPEFFECT_MOVE.0) };
    let _ = unsafe { GlobalUnlock(handle) };
    let medium = ClipboardMedium(STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: handle },
        ..Default::default()
    });
    unsafe { data.SetData(&clipboard_format(id as u16), &medium.0, true)? };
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
    let mut flags = FOFX_ADDUNDORECORD | FOF_NORECURSEREPARSE;
    if matches!(action, FileAction::Recycle(_)) {
        flags |= FOFX_RECYCLEONDELETE | FOF_WANTNUKEWARNING;
    }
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
        FileAction::Recycle(paths) => {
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
