use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use gpui::{Context, RenderImage, Task, Window, point, px};
use windows::Win32::{
    Foundation::{POINT, RECT},
    UI::WindowsAndMessaging::{SPI_GETMENUSHOWDELAY, SystemParametersInfoW},
};

use crate::native_menu::{ThemedAction, ThemedContent, ThemedIcons};

use super::{
    Choice, Control, Explorer, Options, Popup, PopupKind, ShellChoice, ShellContent, menu_window,
};

pub(super) struct Pane {
    pub id: u64,
    pub host: menu_window::Host,
    pub focused: Option<usize>,
    pub page: usize,
}

impl Pane {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            host: menu_window::Host::new(),
            focused: None,
            page: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Local(Options),
    Shell { branch: u64, position: u32 },
}

impl Target {
    pub fn for_control(control: &Control) -> Option<Self> {
        match control {
            Control::Show(options, _) => Some(Self::Local(*options)),
            Control::ShellChoice(ShellChoice::Action {
                action:
                    ThemedAction::Open {
                        branch, position, ..
                    },
                ..
            }) => Some(Self::Shell {
                branch: *branch,
                position: *position,
            }),
            _ => None,
        }
    }
}

pub(super) struct Child {
    pub pane: Pane,
    pub target: Target,
    pub content: Option<ShellContent>,
    parent_request: Option<u64>,
    failed: bool,
    focus_first: bool,
}

pub(super) struct Cascade {
    pub root: Pane,
    pub children: Vec<Child>,
    pub active: usize,
    hover: Option<(u64, usize)>,
    hover_task: Option<Task<()>>,
    toward_child: Option<(u64, POINT)>,
}

impl Cascade {
    pub fn new() -> Self {
        Self {
            root: Pane::new(),
            children: Vec::new(),
            active: 0,
            hover: None,
            hover_task: None,
            toward_child: None,
        }
    }

    pub fn pane(&self, depth: usize) -> &Pane {
        depth
            .checked_sub(1)
            .map_or(&self.root, |index| &self.children[index].pane)
    }

    pub fn pane_mut(&mut self, depth: usize) -> &mut Pane {
        match depth.checked_sub(1) {
            None => &mut self.root,
            Some(index) => &mut self.children[index].pane,
        }
    }

    fn depth(&self, id: u64) -> Option<usize> {
        if self.root.id == id {
            Some(0)
        } else {
            self.children
                .iter()
                .position(|child| child.pane.id == id)
                .map(|index| index + 1)
        }
    }

    fn close_after(&mut self, depth: usize) -> impl Iterator<Item = Arc<RenderImage>> + '_ {
        self.active = depth;
        self.hover = None;
        self.hover_task = None;
        self.toward_child = None;
        self.children.drain(depth..).flat_map(|child| {
            child
                .content
                .into_iter()
                .flat_map(|content| content.rows.into_iter().filter_map(|row| row.image))
        })
    }

    pub fn take_images(&mut self) -> impl Iterator<Item = Arc<RenderImage>> + '_ {
        self.close_after(0)
    }
}

#[derive(Default)]
pub(super) struct ShellNavigation {
    // Includes the root, followed by the native branches in their live order.
    path: Vec<u64>,
    next_request: u64,
    in_flight: Option<Pending>,
    invoke: Option<(ThemedAction, u64)>,
    invoking: bool,
}

struct Pending {
    request: u64,
    work: Work,
}

#[derive(Clone, Copy)]
enum Work {
    Open { id: u64, branch: u64, position: u32 },
    Close { branch: u64 },
}

impl Work {
    fn action(self, request: u64) -> ThemedAction {
        match self {
            Self::Open {
                branch, position, ..
            } => ThemedAction::Open {
                branch,
                position,
                request,
            },
            Self::Close { branch } => ThemedAction::Back { branch, request },
        }
    }
}

impl Popup {
    fn shell_content(&self, branch: u64) -> Option<&ShellContent> {
        self.windows
            .as_ref()
            .and_then(|windows| windows.content.as_ref())
            .into_iter()
            .chain(
                self.cascade
                    .children
                    .iter()
                    .filter_map(|child| child.content.as_ref()),
            )
            .find(|content| content.branch == branch)
    }

    fn shell_content_mut(&mut self, branch: u64) -> Option<&mut ShellContent> {
        if let Some(root) = self
            .windows
            .as_mut()
            .and_then(|windows| windows.content.as_mut())
            && root.branch == branch
        {
            return Some(root);
        }
        self.cascade
            .children
            .iter_mut()
            .filter_map(|child| child.content.as_mut())
            .find(|content| content.branch == branch)
    }
}

#[derive(PartialEq)]
enum FocusKey {
    Shell(ThemedAction, gpui::SharedString),
    Local(gpui::SharedString),
}

impl FocusKey {
    fn of(choice: &Choice) -> Self {
        match &choice.control {
            Control::ShellChoice(ShellChoice::Action { action, .. }) => {
                Self::Shell(*action, choice.title.clone())
            }
            _ => Self::Local(choice.title.clone()),
        }
    }
}

impl Explorer {
    pub(super) fn shell_action_is_current(&self, token: u64, branch: u64, request: u64) -> bool {
        self.popup.as_ref().is_some_and(|popup| {
            popup
                .windows
                .as_ref()
                .is_some_and(|windows| windows.token == token)
                && popup
                    .shell_content(branch)
                    .is_some_and(|content| content.request == request)
        })
    }

    pub(super) fn child_choices(&self, popup: &Popup, child: &Child) -> Vec<Choice> {
        match child.target {
            Target::Local(options) => self.option_choices(options, point(px(0.), px(0.))),
            Target::Shell { .. } => {
                let Some(windows) = &popup.windows else {
                    return Vec::new();
                };
                if let Some(content) = &child.content {
                    let mut choices = Vec::new();
                    Self::append_shell_rows(&mut choices, content, windows.token, &[], &[]);
                    choices
                } else {
                    vec![
                        Choice::new(
                            if child.failed {
                                "Windows の項目を読み込めない"
                            } else {
                                "Windows の項目を読み込み中…"
                            },
                            Control::ShellChoice(ShellChoice::Label),
                        )
                        .if_enabled(false),
                    ]
                }
            }
        }
    }

    pub(super) fn cascade_choices(&self, popup: &Popup, depth: usize) -> Vec<Choice> {
        if depth == 0 {
            self.popup_choices(popup).1
        } else {
            self.child_choices(popup, &popup.cascade.children[depth - 1])
        }
    }

    pub(super) fn close_submenus(&mut self, depth: usize, cx: &mut Context<Self>) {
        if let Some(popup) = &mut self.popup {
            self.assets.retire_images(popup.cascade.close_after(depth));
        }
        self.sync_shell_path();
        cx.notify();
    }

    pub(super) fn open_submenu(
        &mut self,
        depth: usize,
        target: Target,
        keyboard: bool,
        cx: &mut Context<Self>,
    ) {
        if self.popup.as_ref().is_some_and(
            |popup| matches!(&popup.kind, PopupKind::Context(fallback) if !fallback.accepts(self)),
        ) {
            self.dismiss_menu();
            cx.notify();
            return;
        }
        let Some(popup) = &mut self.popup else { return };
        let parent_request = match target {
            Target::Shell { branch, .. } => {
                let Some(content) = popup.shell_content(branch) else {
                    return;
                };
                Some(content.request)
            }
            Target::Local(_) => None,
        };
        let cascade = &mut popup.cascade;
        cascade.hover_task = None;
        if cascade
            .children
            .get(depth)
            .is_some_and(|child| child.target == target)
        {
            cascade.active = depth + 1;
        } else {
            let last_pointer = cascade.toward_child;
            self.assets.retire_images(cascade.close_after(depth));
            cascade.toward_child = last_pointer;
            cascade.children.push(Child {
                pane: Pane::new(),
                target,
                content: None,
                parent_request,
                failed: false,
                focus_first: keyboard,
            });
            cascade.active = depth + 1;
        }
        if keyboard {
            self.focus_first_child(depth + 1);
        }
        self.sync_shell_path();
        cx.notify();
    }

    fn focus_first_child(&mut self, depth: usize) {
        let Some(popup) = &self.popup else { return };
        let focus = self
            .cascade_choices(popup, depth)
            .iter()
            .position(|choice| choice.enabled);
        let child = &mut self.popup.as_mut().unwrap().cascade.children[depth - 1];
        child.pane.focused = focus;
        child.focus_first = focus.is_none() && child.content.is_none() && !child.failed;
    }

    pub(super) fn popup_window_action(
        &mut self,
        id: u64,
        row: Option<usize>,
        control: Control,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(depth) = self
            .popup
            .as_ref()
            .and_then(|popup| popup.cascade.depth(id))
        else {
            return;
        };
        if let Control::MenuPage(page) = control {
            self.close_submenus(depth, cx);
            let pane = self.popup.as_mut().unwrap().cascade.pane_mut(depth);
            pane.page = page;
            pane.focused = None;
        } else {
            if let Some(row) = row {
                self.popup.as_mut().unwrap().cascade.pane_mut(depth).focused = Some(row);
            }
            self.activate_cascade_choice(depth, control, false, window, cx);
        }
    }

    pub(super) fn activate_cascade_choice(
        &mut self,
        depth: usize,
        control: Control,
        keyboard: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Control::ShellChoice(ShellChoice::Action {
            token,
            action,
            request,
            ..
        }) = &control
            && !self.shell_action_is_current(*token, action.branch(), *request)
        {
            return;
        }
        if let Some(target) = Target::for_control(&control) {
            self.open_submenu(depth, target, keyboard, cx);
        } else {
            self.use_control(control, window, cx);
        }
    }

    pub(super) fn popup_window_hover(
        &mut self,
        id: u64,
        row: usize,
        position: POINT,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = &self.popup else { return };
        let Some(depth) = popup.cascade.depth(id) else {
            return;
        };
        let choices = self.cascade_choices(popup, depth);
        let choice = choices.get(row).filter(|choice| choice.enabled);
        let target = choice.map(|choice| Target::for_control(&choice.control));
        let shell_snapshot = choice.and_then(|choice| match &choice.control {
            Control::ShellChoice(ShellChoice::Action {
                token,
                action,
                request,
                ..
            }) => Some((*token, action.branch(), *request)),
            _ => None,
        });
        let cascade = &mut self.popup.as_mut().unwrap().cascade;
        // Keep the old child open while the pointer is headed diagonally toward its near edge.
        let mut toward_child = false;
        if let Some(child) = cascade.children.get(depth) {
            if Some(Some(child.target)) == target {
                cascade.toward_child = Some((id, position));
            } else if let Some((pane, from)) = cascade.toward_child
                && pane == id
            {
                toward_child = in_corridor(from, position, child.pane.host.bounds());
            }
        } else {
            cascade.toward_child = Some((id, position));
        }
        if cascade.hover == Some((id, row)) {
            return;
        }
        cascade.hover = Some((id, row));
        cascade.hover_task = None;
        if !toward_child {
            cascade.active = depth;
            cascade.pane_mut(depth).focused = target.map(|_| row);
        }
        let already_open = cascade
            .children
            .get(depth)
            .is_some_and(|child| Some(Some(child.target)) == target);
        if already_open || (target.flatten().is_none() && cascade.children.len() == depth) {
            cx.notify();
            return;
        }
        let delay = windows_hover_delay();
        let delay = if toward_child {
            delay.max(Duration::from_millis(200))
        } else {
            delay
        };
        cascade.hover_task = Some(cx.spawn_in(window, async move |view, cx| {
            cx.background_executor().timer(delay).await;
            let _ = view.update_in(cx, |this, _, cx| {
                let active = this
                    .popup
                    .as_ref()
                    .is_some_and(|popup| popup.cascade.hover == Some((id, row)));
                if !active {
                    return;
                }
                if let Some(target) = target.flatten() {
                    if shell_snapshot.is_none_or(|(token, branch, request)| {
                        this.shell_action_is_current(token, branch, request)
                    }) {
                        this.open_submenu(depth, target, false, cx);
                    }
                } else {
                    this.close_submenus(depth, cx);
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn update_windows_choices(
        &mut self,
        token: u64,
        content: ThemedContent,
        cx: &mut Context<Self>,
    ) {
        let previous_focus = self.popup.as_ref().and_then(|popup| {
            let depth = if content.ancestors.is_empty() {
                0
            } else {
                popup.cascade.children.iter().position(|child| {
                    child
                        .content
                        .as_ref()
                        .is_some_and(|visible| visible.branch == content.branch)
                })? + 1
            };
            let row = popup.cascade.pane(depth).focused?;
            Some((
                depth,
                FocusKey::of(self.cascade_choices(popup, depth).get(row)?),
            ))
        });
        let Some(popup) = &mut self.popup else { return };
        let Some(windows) = popup
            .windows
            .as_mut()
            .filter(|windows| windows.token == token)
        else {
            return;
        };
        let mut path = content.ancestors.clone();
        path.push(content.branch);
        if content.request == 0 && content.ancestors.is_empty() && windows.pending {
            windows.navigation.path = path;
            windows.pending = false;
            windows.content = Some(content.into());
            if self.perf {
                let count = self
                    .popup_choices(self.popup.as_ref().unwrap())
                    .1
                    .iter()
                    .filter(|choice| {
                        matches!(
                            choice.control,
                            Control::ShellChoice(ShellChoice::Action { .. })
                        )
                    })
                    .count();
                eprintln!("altove_perf themed_menu_rows {count}");
            }
        } else {
            let Some(flight) = windows.navigation.in_flight.take() else {
                return;
            };
            if flight.request != content.request {
                windows.navigation.in_flight = Some(flight);
                return;
            }
            windows.navigation.path = path;
            match flight.work {
                Work::Open { id, branch, .. } if content.ancestors.last() == Some(&branch) => {
                    if let Some(index) = popup
                        .cascade
                        .children
                        .iter()
                        .position(|child| child.pane.id == id)
                    {
                        popup.cascade.children[index].content = Some(content.into());
                        if popup.cascade.children[index].focus_first {
                            self.focus_first_child(index + 1);
                        }
                    }
                }
                Work::Close { .. } => {
                    if let Some(pane) = popup.shell_content_mut(content.branch) {
                        self.assets
                            .retire_images(pane.rows.iter_mut().filter_map(|row| row.image.take()));
                        *pane = content.into();
                    }
                }
                Work::Open { id, .. } => {
                    if let Some(child) = popup
                        .cascade
                        .children
                        .iter_mut()
                        .find(|child| child.pane.id == id)
                    {
                        child.failed = true;
                    }
                }
            }
        }
        if let Some((depth, key)) = previous_focus {
            let popup = self.popup.as_ref().unwrap();
            let focus = self
                .cascade_choices(popup, depth)
                .iter()
                .position(|choice| choice.enabled && FocusKey::of(choice) == key);
            self.popup.as_mut().unwrap().cascade.pane_mut(depth).focused = focus;
        }
        self.sync_shell_path();
        cx.notify();
    }

    pub(super) fn update_windows_icons(
        &mut self,
        token: u64,
        icons: ThemedIcons,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = self.popup.as_mut().filter(|popup| {
            popup
                .windows
                .as_ref()
                .is_some_and(|windows| windows.token == token)
        }) else {
            return;
        };
        let Some(content) = popup
            .shell_content_mut(icons.branch)
            .filter(|content| content.request == icons.request)
        else {
            return;
        };
        let mut updated = false;
        for icon in icons.icons {
            if let Some(row) = content.rows.get_mut(icon.row)
                && let Some(pixels) = image::RgbaImage::from_raw(
                    icon.bitmap.width,
                    icon.bitmap.height,
                    icon.bitmap.bgra,
                )
            {
                let image = Arc::new(RenderImage::new([image::Frame::new(pixels)]));
                self.assets.retire_images(row.image.replace(image));
                updated = true;
            }
        }
        if updated {
            cx.notify();
        }
    }

    pub(super) fn reject_windows_branch(
        &mut self,
        token: u64,
        request: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(popup) = &mut self.popup else { return };
        let Some(windows) = popup
            .windows
            .as_mut()
            .filter(|windows| windows.token == token)
        else {
            return;
        };
        let Some(flight) = windows.navigation.in_flight.take() else {
            return;
        };
        if flight.request != request {
            windows.navigation.in_flight = Some(flight);
            return;
        }
        match flight.work {
            Work::Open { id, .. } => {
                if let Some(child) = popup
                    .cascade
                    .children
                    .iter_mut()
                    .find(|child| child.pane.id == id)
                {
                    child.failed = true;
                }
            }
            Work::Close { branch } => {
                if let Some(depth) = windows
                    .navigation
                    .path
                    .iter()
                    .position(|item| *item == branch)
                {
                    windows.navigation.path.truncate(depth);
                }
            }
        }
        self.sync_shell_path();
        cx.notify();
    }

    pub(super) fn activate_windows_choice(
        &mut self,
        token: u64,
        action: ThemedAction,
        request: u64,
    ) {
        let ThemedAction::Invoke { branch, .. } = action else {
            return;
        };
        if let Some(popup) = &mut self.popup
            && popup
                .shell_content(branch)
                .is_some_and(|content| content.request == request)
            && let Some(windows) = popup
                .windows
                .as_mut()
                .filter(|windows| windows.token == token && !windows.navigation.invoking)
        {
            windows.navigation.invoke = Some((action, request));
            self.sync_shell_path();
        }
    }

    fn sync_shell_path(&mut self) {
        let Some(popup) = &mut self.popup else { return };
        let Some(windows) = popup
            .windows
            .as_mut()
            .filter(|windows| !windows.pending && !windows.failed)
        else {
            return;
        };
        let root = windows.content.as_ref();
        let current_requests: Vec<_> = root
            .into_iter()
            .chain(
                popup
                    .cascade
                    .children
                    .iter()
                    .filter_map(|child| child.content.as_ref()),
            )
            .map(|content| (content.branch, content.request))
            .collect();
        let navigation = &mut windows.navigation;
        if navigation.in_flight.is_some() || navigation.invoking {
            return;
        }
        if let Some((action, request)) = navigation.invoke.take()
            && navigation.path.contains(&action.branch())
            && current_requests.contains(&(action.branch(), request))
            && self.native.themed_action(windows.token, action)
        {
            navigation.invoking = true;
            return;
        }
        let mut desired_depth = usize::from(windows.content.is_some());
        let mut work = None;
        for child in &mut popup.cascade.children {
            if let Target::Shell { branch, position } = child.target {
                if child.content.is_some() {
                    desired_depth += 1;
                } else if !child.failed {
                    if child
                        .parent_request
                        .is_some_and(|request| current_requests.contains(&(branch, request)))
                        && navigation.path.contains(&branch)
                    {
                        work = Some(Work::Open {
                            id: child.pane.id,
                            branch,
                            position,
                        });
                        break;
                    }
                    child.failed = true;
                }
            }
        }
        if let Some(work) = work.or_else(|| {
            navigation
                .path
                .get(desired_depth)
                .copied()
                .map(|branch| Work::Close { branch })
        }) {
            navigation.next_request += 1;
            let request = navigation.next_request;
            if self
                .native
                .themed_action(windows.token, work.action(request))
            {
                navigation.in_flight = Some(Pending { request, work });
            }
        }
    }
}

fn windows_hover_delay() -> Duration {
    let mut delay = 400_u32;
    // The SPI call writes a DWORD into the supplied buffer.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETMENUSHOWDELAY,
            0,
            Some((&mut delay as *mut u32).cast()),
            Default::default(),
        )
    };
    Duration::from_millis(delay.into())
}

fn in_corridor(from: POINT, pointer: POINT, child: RECT) -> bool {
    if child.left >= child.right || child.top >= child.bottom {
        return false;
    }
    let edge = if from.x < child.left {
        child.left
    } else {
        child.right
    };
    let span = f64::from(edge) - f64::from(from.x);
    if span == 0. {
        return false;
    }
    let progress = (f64::from(pointer.x) - f64::from(from.x)) / span;
    if !(0. ..=1.).contains(&progress) {
        return false;
    }
    let start = f64::from(from.y);
    let interpolate = |end: i32| start + (f64::from(end) - start) * progress;
    f64::from(pointer.y) >= interpolate(child.top) - 3.
        && f64::from(pointer.y) <= interpolate(child.bottom) + 3.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagonal_hover_protects_both_cascade_directions() {
        let right = RECT {
            left: 100,
            top: 20,
            right: 240,
            bottom: 140,
        };
        let from = POINT { x: 20, y: 30 };
        assert!(in_corridor(from, POINT { x: 80, y: 94 }, right));
        assert!(!in_corridor(from, POINT { x: 30, y: 100 }, right));
        let left = RECT {
            left: -240,
            top: 20,
            right: -100,
            bottom: 140,
        };
        let from = POINT { x: -20, y: 30 };
        assert!(in_corridor(from, POINT { x: -80, y: 94 }, left));
        assert!(!in_corridor(from, POINT { x: -10, y: 30 }, left));
    }
}
