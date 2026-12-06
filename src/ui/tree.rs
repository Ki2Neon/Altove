use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui::{AnyElement, Context, div, prelude::*, px};

use crate::browser::{self, Entry, EntryKind, Lane, ListingOptions};
use crate::theme::{Role, color};

use super::icons::{Icon, icon};
use super::{Explorer, Location};

const PAGE: usize = 60;

pub(super) struct FolderTree {
    local: flume::Sender<Request>,
    remote: flume::Sender<Request>,
    drive: Option<u8>,
    root: Option<PathBuf>,
    branches: HashMap<PathBuf, Branch>,
    paging: HashMap<PathBuf, usize>,
    closed: HashSet<PathBuf>,
    next: u64,
}

enum Branch {
    Loading(u64, Arc<AtomicBool>),
    Ready(Vec<PathBuf>),
    Failed(String),
}

struct Request {
    path: PathBuf,
    options: ListingOptions,
    token: u64,
    canceled: Arc<AtomicBool>,
}

pub(super) struct Event {
    path: PathBuf,
    token: u64,
    children: Result<Vec<PathBuf>, String>,
}

impl FolderTree {
    pub(super) fn new() -> (Self, flume::Receiver<Event>) {
        let (events, receiver) = flume::bounded(16);
        let drive = std::env::var_os("SystemDrive")
            .and_then(|drive| drive.as_encoded_bytes().first().copied());
        let local = worker("altove-local-tree", &events);
        let remote = worker("altove-remote-tree", &events);
        (
            Self {
                local,
                remote,
                drive,
                root: None,
                branches: HashMap::new(),
                paging: HashMap::new(),
                closed: HashSet::new(),
                next: 1,
            },
            receiver,
        )
    }

    fn collapse(&mut self, path: &Path) {
        self.branches.retain(|branch, value| {
            if !branch.starts_with(path) {
                return true;
            }
            if let Branch::Loading(_, canceled) = value {
                canceled.store(true, Ordering::Relaxed);
            }
            false
        });
        self.paging.retain(|branch, _| !branch.starts_with(path));
    }

    fn request(&mut self, path: PathBuf, mut options: ListingOptions) {
        options.sort = crate::prefs::Column::Name;
        options.descending = false;
        let token = self.next;
        self.next += 1;
        let canceled = Arc::new(AtomicBool::new(false));
        let sender = match browser::route(&path, self.drive) {
            Lane::Local => &self.local,
            Lane::Remote | Lane::Classify => &self.remote,
        };
        let state = match sender.try_send(Request {
            path: path.clone(),
            options,
            token,
            canceled: canceled.clone(),
        }) {
            Ok(()) => Branch::Loading(token, canceled),
            Err(error) => Branch::Failed(
                match error {
                    flume::TrySendError::Full(_) => "読み込みが混雑中",
                    flume::TrySendError::Disconnected(_) => "読み込みを利用できない",
                }
                .into(),
            ),
        };
        self.branches.insert(path, state);
    }
}

impl Drop for FolderTree {
    fn drop(&mut self) {
        for value in self.branches.values() {
            if let Branch::Loading(_, canceled) = value {
                canceled.store(true, Ordering::Relaxed);
            }
        }
    }
}

impl Explorer {
    pub(super) fn clear_tree_branches(&mut self) {
        if let Some(root) = self.tree.root.clone() {
            self.tree.collapse(&root);
        }
    }

    pub(super) fn sync_tree(&mut self) {
        let Some(path) = self.current().path().map(Path::to_path_buf) else {
            return;
        };
        let mut ancestors: Vec<_> = path
            .ancestors()
            .filter(|path| path.has_root())
            .map(Path::to_path_buf)
            .collect();
        ancestors.reverse();
        let Some(root) = ancestors.first() else {
            return;
        };
        if self.tree.root.as_ref() != Some(root) {
            if let Some(previous) = self.tree.root.replace(root.clone()) {
                self.tree.collapse(&previous);
            }
            self.tree.closed.clear();
        }
        if !self.settings.0.0.borrow().sidebar {
            return;
        }
        let depth = ancestors.len().saturating_sub(1);
        for path in ancestors.into_iter().take(depth) {
            if !self.tree.closed.contains(&path) && !self.tree.branches.contains_key(&path) {
                self.tree.request(path.clone(), self.listing_options(&path));
            }
        }
    }

    pub(super) fn tree_event(
        &mut self,
        event: Event,
        _: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.tree.branches.get(&event.path), Some(Branch::Loading(token, _)) if *token == event.token)
        {
            let branch = match event.children {
                Ok(children) => Branch::Ready(children),
                Err(message) => Branch::Failed(message),
            };
            self.tree.branches.insert(event.path, branch);
            cx.notify();
        }
    }

    pub(super) fn folder_tree(&self, cx: &Context<Self>) -> AnyElement {
        let Some(root) = self.tree.root.as_ref() else {
            return div().into_any_element();
        };
        let mut panel = div()
            .id("folder-tree")
            .flex()
            .flex_col()
            .mt_2()
            .child(div().px_2().text_xs().child("フォルダー"));
        let mut visible = vec![(root, 0)];
        while let Some((path, depth)) = visible.pop() {
            let branch = self.tree.branches.get(path);
            let selected = self.current().path() == Some(path);
            let label = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned();
            let expand = path.clone();
            let visit = path.clone();
            let id = gpui::ElementId::Name(path.to_string_lossy().into_owned().into());
            let mark = match branch {
                Some(Branch::Ready(_)) => Icon::ExpandMore,
                Some(Branch::Loading(..)) => Icon::Hourglass,
                Some(Branch::Failed(_)) => Icon::Refresh,
                None => Icon::ChevronRight,
            };
            panel = panel.child(
                div()
                    .id(id)
                    .pl(px(5. + 10. * (depth as f32).min(10.)))
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .id("tree-expand")
                            .w(px(16.))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .child(icon(mark, px(16.), color(Role::Muted)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if matches!(
                                    this.tree.branches.get(&expand),
                                    Some(Branch::Ready(_) | Branch::Loading(..))
                                ) {
                                    this.tree.closed.insert(expand.clone());
                                    this.tree.collapse(&expand);
                                } else {
                                    this.tree.closed.remove(&expand);
                                    this.tree
                                        .request(expand.clone(), this.listing_options(&expand));
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("tree-visit")
                            .min_w_0()
                            .truncate()
                            .cursor_pointer()
                            .when(selected, |row| row.font_weight(gpui::FontWeight::SEMIBOLD))
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.visit_location(Location::Folder(visit.clone()), cx)
                            })),
                    ),
            );
            match branch {
                Some(Branch::Ready(children)) => {
                    let count = self.tree.paging.get(path).copied().unwrap_or(PAGE);
                    let current = self.current().path();
                    let active_tail = children
                        .iter()
                        .skip(count)
                        .find(|child| current.is_some_and(|current| current.starts_with(child)));
                    if let Some(active_tail) = active_tail {
                        visible.push((active_tail, depth + 1));
                    }
                    visible.extend(
                        children
                            .iter()
                            .take(count)
                            .rev()
                            .map(|child| (child, depth + 1)),
                    );
                    if children.len() > count {
                        let expand = path.clone();
                        let id =
                            gpui::ElementId::Name(format!("tree-page:{}", path.display()).into());
                        panel = panel.child(
                            div()
                                .id(id)
                                .pl_4()
                                .text_xs()
                                .cursor_pointer()
                                .child("子フォルダーを追加表示")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    *this.tree.paging.entry(expand.clone()).or_insert(PAGE) += PAGE;
                                    cx.notify();
                                })),
                        );
                    }
                }
                Some(Branch::Failed(error)) => {
                    panel = panel.child(div().pl_4().text_xs().truncate().child(error.clone()));
                }
                _ => {}
            }
        }
        panel.into_any_element()
    }
}

fn worker(name: &str, events: &flume::Sender<Event>) -> flume::Sender<Request> {
    let (queue, receiver) = flume::bounded::<Request>(16);
    let events = events.clone();
    let _ = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            for request in receiver {
                if request.canceled.load(Ordering::Relaxed) {
                    continue;
                }
                let children = read_children(&request);
                if !request.canceled.load(Ordering::Relaxed)
                    && events
                        .send(Event {
                            path: request.path,
                            token: request.token,
                            children,
                        })
                        .is_err()
                {
                    break;
                }
            }
        });
    queue
}

fn read_children(request: &Request) -> Result<Vec<PathBuf>, String> {
    let mut children = Vec::new();
    for entry in std::fs::read_dir(&request.path).map_err(|error| error.to_string())? {
        if request.canceled.load(Ordering::Relaxed) {
            break;
        }
        let entry = entry.map_err(|error| error.to_string())?;
        if let Ok(entry) = Entry::from_dir_entry(&entry)
            && entry.kind == EntryKind::Directory
            && request.options.is_visible(&entry)
        {
            children.push(entry);
        }
    }
    browser::sort_entries(&mut children, request.options);
    Ok(children.into_iter().map(|entry| entry.path).collect())
}
