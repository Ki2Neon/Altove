use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[path = "presentation/assets.rs"]
mod assets;
pub(crate) mod devices;
pub(crate) mod explorer_migration;
#[path = "presentation/namespace.rs"]
mod namespace;

const LIST_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Place {
    ThisPc,
    Network,
    RecycleBin,
    Shell(Vec<u8>),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum AssetTarget {
    Path(PathBuf),
    Shell(Vec<u8>),
    Place(Place),
}

#[derive(Clone, Debug)]
pub struct ShellRow {
    pub pidl: Vec<u8>,
    pub path: Option<PathBuf>,
    pub name: OsString,
    pub directory: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub original: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct KnownFolder {
    pub kind: crate::prefs::KnownLocation,
    pub name: OsString,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct IconImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct ItemDetails {
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub type_name: Option<String>,
    pub location: PathBuf,
    pub readonly: bool,
    pub hidden: bool,
}

#[derive(Clone, Debug)]
pub enum Preview {
    Text(String),
    Image(IconImage),
    Pdf { image: IconImage, pages: u32 },
}

pub enum Request {
    List {
        token: u64,
        place: Place,
    },
    KnownFolders,
    ExplorerMigration {
        token: u64,
    },
    Icon {
        token: u64,
        target: AssetTarget,
        size: u32,
        thumbnail: bool,
    },
    Details {
        token: u64,
        path: PathBuf,
    },
    Preview {
        token: u64,
        path: PathBuf,
        page: u32,
    },
}

pub enum Event {
    ListProgress {
        token: u64,
        processed: usize,
    },
    List {
        token: u64,
        result: Result<Vec<ShellRow>, String>,
    },
    KnownFolders {
        result: Result<Vec<KnownFolder>, String>,
    },
    ExplorerMigration {
        token: u64,
        result: Result<explorer_migration::Snapshot, String>,
    },
    Icon {
        token: u64,
        result: Result<IconImage, String>,
    },
    Details {
        token: u64,
        result: Result<ItemDetails, String>,
    },
    Preview {
        token: u64,
        result: Result<Preview, String>,
    },
}

impl Request {
    fn token(&self) -> Option<u64> {
        match self {
            Self::List { token, .. }
            | Self::ExplorerMigration { token }
            | Self::Icon { token, .. }
            | Self::Details { token, .. }
            | Self::Preview { token, .. } => Some(*token),
            Self::KnownFolders => None,
        }
    }

    fn run(
        self,
        ready: Result<(), String>,
        canceled: &AtomicBool,
        events: &flume::Sender<Event>,
    ) -> Event {
        match self {
            Self::List { token, place } => Event::List {
                token,
                result: ready.and_then(|()| {
                    let mut last_progress = Instant::now();
                    namespace::list(&place, canceled, |processed| {
                        if last_progress.elapsed() >= LIST_PROGRESS_INTERVAL
                            && !canceled.load(Ordering::Relaxed)
                        {
                            last_progress = Instant::now();
                            let _ = events.try_send(Event::ListProgress { token, processed });
                        }
                    })
                }),
            },
            Self::KnownFolders => Event::KnownFolders {
                result: ready.and_then(|()| namespace::known_folders()),
            },
            Self::ExplorerMigration { token } => Event::ExplorerMigration {
                token,
                result: ready.map(|()| explorer_migration::read(canceled)),
            },
            Self::Icon {
                token,
                target,
                size,
                thumbnail,
            } => Event::Icon {
                token,
                result: ready.and_then(|()| assets::icon(&target, size, thumbnail)),
            },
            Self::Details { token, path } => Event::Details {
                token,
                result: ready.and_then(|()| namespace::details(&path)),
            },
            Self::Preview { token, path, page } => Event::Preview {
                token,
                result: ready.and_then(|()| assets::preview(&path, page)),
            },
        }
    }
}

struct Work {
    request: Request,
    canceled: Arc<AtomicBool>,
}

type Pending = Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>;

pub struct Presentation {
    list: flume::Sender<Work>,
    remote_list: flume::Sender<Work>,
    assets: flume::Sender<Work>,
    remote_assets: flume::Sender<Work>,
    preview: flume::Sender<Work>,
    remote_preview: flume::Sender<Work>,
    pending: Pending,
    system_drive: Option<u8>,
}

impl Presentation {
    pub fn try_send(&self, request: Request) -> Result<(), String> {
        let lane = match &request {
            Request::List {
                place: Place::Network | Place::Shell(_),
                ..
            }
            | Request::ExplorerMigration { .. } => &self.remote_list,
            Request::List { .. } | Request::KnownFolders => &self.list,
            Request::Icon {
                target: AssetTarget::Shell(_) | AssetTarget::Place(Place::Network | Place::Shell(_)),
                ..
            } => &self.remote_assets,
            Request::Icon {
                target: AssetTarget::Path(path),
                ..
            }
            | Request::Details { path, .. }
                if self.is_remote(path) =>
            {
                &self.remote_assets
            }
            Request::Icon { .. } | Request::Details { .. } => &self.assets,
            Request::Preview { path, .. } if self.is_remote(path) => &self.remote_preview,
            Request::Preview { .. } => &self.preview,
        };
        let token = request.token();
        let canceled = Arc::new(AtomicBool::new(false));
        if let Some(token) = token {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pending.contains_key(&token) {
                return Err("同じ表示要求が処理中".into());
            }
            pending.insert(token, canceled.clone());
        }
        let result = lane.try_send(Work {
            request,
            canceled: canceled.clone(),
        });
        if let Err(err) = result {
            forget(&self.pending, token, &canceled);
            return Err(match err {
                flume::TrySendError::Full(_) => "表示要求が混雑中",
                flume::TrySendError::Disconnected(_) => "表示サービスが終了",
            }
            .into());
        }
        Ok(())
    }

    pub fn cancel(&self, token: u64) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(canceled) = pending.remove(&token) {
            canceled.store(true, Ordering::Relaxed);
        }
    }

    fn is_remote(&self, path: &Path) -> bool {
        use std::path::{Component, Prefix};
        match path.components().next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    self.system_drive != Some(letter.to_ascii_uppercase())
                }
                _ => true,
            },
            _ => false,
        }
    }
}

pub fn start() -> (Presentation, flume::Receiver<Event>) {
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let (events, receiver) = flume::bounded(64);
    let system_drive = std::env::var_os("SystemDrive")
        .and_then(|drive| {
            drive
                .as_encoded_bytes()
                .first()
                .copied()
                .map(|letter| letter.to_ascii_uppercase())
        })
        .or(Some(b'C'));
    let presentation = Presentation {
        list: worker("altove-shell-list", 4, false, &events, &pending),
        remote_list: worker("altove-shell-network", 4, false, &events, &pending),
        assets: worker("altove-shell-assets", 48, false, &events, &pending),
        remote_assets: worker("altove-shell-remote-assets", 24, false, &events, &pending),
        preview: worker("altove-preview", 4, true, &events, &pending),
        remote_preview: worker("altove-remote-preview", 2, true, &events, &pending),
        pending,
        system_drive,
    };
    (presentation, receiver)
}

fn forget(pending: &Pending, token: Option<u64>, canceled: &Arc<AtomicBool>) {
    if let Some(token) = token {
        let mut pending = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending
            .get(&token)
            .is_some_and(|current| Arc::ptr_eq(current, canceled))
        {
            pending.remove(&token);
        }
    }
}

fn worker(
    name: &str,
    capacity: usize,
    preview: bool,
    events: &flume::Sender<Event>,
    pending: &Pending,
) -> flume::Sender<Work> {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

    let (sender, work) = flume::bounded::<Work>(capacity);
    let events = events.clone();
    let pending = pending.clone();
    let _ = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let ready = unsafe {
                if preview {
                    RoInitialize(RO_INIT_MULTITHREADED)
                } else {
                    CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()
                }
            }
            .map_err(|err| err.to_string());
            loop {
                let work = if preview {
                    work.recv()
                        .map_err(|_| flume::RecvTimeoutError::Disconnected)
                } else {
                    pump_messages();
                    work.recv_timeout(std::time::Duration::from_millis(100))
                };
                let Work { request, canceled } = match work {
                    Ok(work) => work,
                    Err(flume::RecvTimeoutError::Timeout) => continue,
                    Err(flume::RecvTimeoutError::Disconnected) => break,
                };
                let token = request.token();
                let event = (!canceled.load(Ordering::Relaxed))
                    .then(|| request.run(ready.clone(), &canceled, &events));
                forget(&pending, token, &canceled);
                if let Some(event) = event
                    && !canceled.load(Ordering::Relaxed)
                    && events.send(event).is_err()
                {
                    break;
                }
            }
            if ready.is_ok() {
                unsafe {
                    if preview {
                        RoUninitialize();
                    } else {
                        CoUninitialize();
                    }
                }
            }
        });
    sender
}

fn pump_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let mut message = MSG::default();
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}
