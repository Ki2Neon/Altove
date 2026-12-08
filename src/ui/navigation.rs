use std::{
    collections::HashSet,
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    AnyElement, Bounds, Context, Div, ElementId, Entity, ExternalPaths, MouseButton,
    MouseDownEvent, Pixels, Point, Render, RenderImage, Stateful, Window, div, img, point,
    prelude::*, px, size,
};

use crate::{
    input::{Input, InputEvent},
    prefs::{DisplayMode, Shortcut, ShortcutDrop, ShortcutKind},
    presentation::{AssetTarget, devices},
    theme::{Role, color},
};

use super::{
    Explorer, Item, Location, TabDrag, action_style,
    icons::{Icon, action_icon, icon},
    layout::FittedText,
    scrolling::{WheelState, scrollbars},
    tab_drop,
    views::{FileDrag, workspace_blank},
    window_chrome,
};

pub(super) struct NavigationPanel {
    name: Entity<Input>,
    editing_group: Option<u64>,
    collapsed: HashSet<u64>,
    wheel: WheelState,
}

impl NavigationPanel {
    pub(super) fn new(window: &Window, cx: &mut Context<Explorer>) -> Self {
        let name = cx.new(|cx| Input::new("グループ名", cx));
        cx.subscribe_in(&name, window, |this, _, event, _, cx| {
            if this.modal_settings && matches!(event, InputEvent::Commit) {
                this.save_navigation_group(cx);
            }
        })
        .detach();
        Self {
            name,
            editing_group: None,
            collapsed: HashSet::new(),
            wheel: WheelState::default(),
        }
    }
}

#[derive(Clone, Copy)]
struct ShortcutDrag(u64);

#[derive(Clone)]
pub(super) struct QuickAccessGeometry {
    pub(super) bounds: Bounds<Pixels>,
    rows: Vec<(Bounds<Pixels>, DropRow)>,
}

#[derive(Clone, Copy)]
struct DropRow {
    id: u64,
    group: bool,
    edge: Pixels,
    indent: Pixels,
}

impl QuickAccessGeometry {
    pub(super) fn target(&self, pointer: Point<Pixels>) -> Option<ShortcutDrop> {
        if !self.bounds.contains(&pointer) {
            return None;
        }
        for (bounds, row) in &self.rows {
            if !bounds.contains(&pointer) {
                continue;
            }
            let on_insertion_line = pointer.x >= bounds.left() + row.indent;
            if on_insertion_line && pointer.y < bounds.top() + row.edge {
                return Some(ShortcutDrop::Before(row.id));
            }
            if on_insertion_line && pointer.y >= bounds.bottom() - row.edge {
                return Some(ShortcutDrop::After(row.id));
            }
            if row.group {
                return Some(ShortcutDrop::Into(row.id));
            }
            break;
        }
        Some(ShortcutDrop::End)
    }

    pub(super) fn marker(&self, target: ShortcutDrop) -> Option<Bounds<Pixels>> {
        let id = match target {
            ShortcutDrop::Before(id) | ShortcutDrop::After(id) | ShortcutDrop::Into(id) => id,
            ShortcutDrop::End => return None,
        };
        let (bounds, row) = self.rows.iter().find(|(_, row)| row.id == id)?;
        let line = |y| Bounds {
            origin: point(bounds.left() + row.indent, y),
            size: size(bounds.size.width - row.indent, px(3.)),
        };
        let marker = match target {
            ShortcutDrop::Before(_) => line(bounds.top()),
            ShortcutDrop::After(_) => line(bounds.bottom() - px(3.)),
            _ => *bounds,
        }
        .intersect(&self.bounds);
        (marker.size.height > px(0.) && marker.size.width > px(0.)).then_some(marker)
    }
}

struct NavigationLabel(String);

impl Render for NavigationLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .bg(color(Role::Panel))
            .text_color(color(Role::Ink))
            .border_1()
            .border_color(color(Role::Border))
            .rounded_md()
            .px_2()
            .py_1()
            .child(self.0.clone())
    }
}

fn fixed_destinations() -> [(&'static str, &'static str, Location, Icon); 4] {
    [
        ("nav:home", "ホーム", Location::Home, Icon::Home),
        ("nav:pc", "PC", Location::ThisPc, Icon::Computer),
        (
            "nav:network",
            "ネットワーク",
            Location::Network,
            Icon::Network,
        ),
        (
            "nav:recycle-bin",
            "ごみ箱",
            Location::RecycleBin,
            Icon::Delete,
        ),
    ]
}

fn shortcut_key(id: u64) -> String {
    format!("nav:shortcut-{id}")
}

impl Explorer {
    pub(super) fn navigation_display_items(&self) -> Vec<(String, String)> {
        fn append(this: &Explorer, entries: &[Shortcut], result: &mut Vec<(String, String)>) {
            for item in entries {
                if !matches!(item.kind, ShortcutKind::Separator) {
                    result.push((shortcut_key(item.id), this.shortcut_label(item)));
                }
                if let ShortcutKind::Group { children, .. } = &item.kind {
                    append(this, children, result);
                }
            }
        }
        let mut result = fixed_destinations()
            .into_iter()
            .map(|(key, label, _, _)| (key.into(), label.into()))
            .collect();
        append(
            self,
            &self.settings.0.0.borrow().quick_access().entries,
            &mut result,
        );
        result
    }

    fn shortcut_label(&self, item: &Shortcut) -> String {
        match &item.kind {
            ShortcutKind::Known { location } => self
                .known_folders
                .iter()
                .find(|folder| folder.kind == *location)
                .map_or_else(
                    || location.label().into(),
                    |folder| folder.name.to_string_lossy().into_owned(),
                ),
            ShortcutKind::Folder { path } => {
                let path = path.path();
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            }
            ShortcutKind::Group { name, .. } => name.clone(),
            ShortcutKind::Separator => "区切り線".into(),
        }
    }

    fn shortcut_path(&self, item: &Shortcut) -> Option<PathBuf> {
        match &item.kind {
            ShortcutKind::Known { location } => self
                .known_folders
                .iter()
                .find(|folder| folder.kind == *location)
                .map(|folder| folder.path.clone()),
            ShortcutKind::Folder { path } => Some(path.path()),
            ShortcutKind::Group { .. } | ShortcutKind::Separator => None,
        }
    }

    pub(super) fn quick_access_locations(&self) -> Vec<(PathBuf, OsString)> {
        fn append(this: &Explorer, entries: &[Shortcut], paths: &mut Vec<(PathBuf, OsString)>) {
            for item in entries {
                if let Some(path) = this.shortcut_path(item) {
                    let name = match item.kind {
                        ShortcutKind::Known { .. } => this.shortcut_label(item).into(),
                        _ => path.file_name().unwrap_or(path.as_os_str()).to_os_string(),
                    };
                    paths.push((path, name));
                }
                if let ShortcutKind::Group { children, .. } = &item.kind {
                    append(this, children, paths);
                }
            }
        }
        let mut paths = Vec::new();
        append(
            self,
            &self.settings.0.0.borrow().quick_access().entries,
            &mut paths,
        );
        paths
    }

    pub(super) fn quick_access_id(&self, path: &Path) -> Option<u64> {
        fn find(this: &Explorer, entries: &[Shortcut], path: &Path) -> Option<u64> {
            entries.iter().find_map(|item| {
                if this.shortcut_path(item).as_deref() == Some(path) {
                    Some(item.id)
                } else if let ShortcutKind::Group { children, .. } = &item.kind {
                    find(this, children, path)
                } else {
                    None
                }
            })
        }
        find(
            self,
            &self.settings.0.0.borrow().quick_access().entries,
            path,
        )
    }

    pub(super) fn add_quick_access(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.add_quick_access_paths(&[path.to_path_buf()], ShortcutDrop::End, cx);
    }

    fn add_quick_access_paths(
        &mut self,
        paths: &[PathBuf],
        mut drop: ShortcutDrop,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.settings.0.0.borrow().quick_access().can_insert(drop) {
            return false;
        }
        let paths: Vec<_> = paths
            .iter()
            .filter(|path| path.is_absolute() && self.quick_access_id(path).is_none())
            .collect();
        if paths.is_empty() {
            return false;
        }
        if let ShortcutDrop::Into(group) = drop {
            self.navigation.collapsed.remove(&group);
        }
        let mut changed = false;
        self.change_preferences(
            |prefs| {
                prefs.edit_quick_access(|access| {
                    for path in paths {
                        if let Some(id) = access.insert_folder(path, drop) {
                            changed = true;
                            if matches!(drop, ShortcutDrop::After(_)) {
                                drop = ShortcutDrop::After(id);
                            }
                        }
                    }
                });
            },
            cx,
        );
        changed
    }

    pub(super) fn pin_tab(
        &mut self,
        drag: TabDrag,
        drop: ShortcutDrop,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        tab_drop::forget_tab_drag(drag, cx);
        if !drag.pinnable {
            return false;
        }
        let find_folder = |explorer: &Explorer| {
            explorer
                .find_tab(drag.tab)
                .and_then(|index| explorer.tabs[index].folder_for_operation())
                .map(Path::to_path_buf)
        };
        let path = if drag.window == window.window_handle() {
            find_folder(self)
        } else {
            drag.window.downcast::<Self>().and_then(|source| {
                source
                    .update(cx, |explorer, _, _| find_folder(explorer))
                    .ok()
                    .flatten()
            })
        };
        path.is_some_and(|path| self.add_quick_access_paths(&[path], drop, cx))
    }

    fn pin_external_folders(
        &mut self,
        paths: Vec<PathBuf>,
        drop: ShortcutDrop,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let result = cx.background_executor().spawn(async move {
            paths
                .into_iter()
                .filter(|path| path.is_dir())
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |view, cx| {
            let paths = result.await;
            let _ = view.update_in(cx, |this, _, cx| {
                this.add_quick_access_paths(&paths, drop, cx);
            });
        })
        .detach();
    }

    fn save_navigation_group(&mut self, cx: &mut Context<Self>) {
        let label = self.navigation.name.read(cx).value().trim().to_owned();
        if label.is_empty() {
            return;
        }
        let editing = self.navigation.editing_group.take();
        self.change_preferences(
            |prefs| {
                prefs.edit_quick_access(|access| match editing {
                    Some(id) => access.rename_group(id, label),
                    None => access.add(ShortcutKind::Group {
                        name: label,
                        children: Vec::new(),
                    }),
                })
            },
            cx,
        );
        self.navigation
            .name
            .update(cx, |input, cx| input.set(String::new(), cx));
    }

    pub(super) fn remove_navigation_item(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.navigation.editing_group == Some(id) {
            self.navigation.editing_group = None;
            self.navigation
                .name
                .update(cx, |input, cx| input.set(String::new(), cx));
        }
        self.navigation.collapsed.remove(&id);
        self.change_preferences(
            |prefs| prefs.edit_quick_access(|access| access.remove(id)),
            cx,
        );
    }

    fn accept_navigation_drop(&mut self, id: u64, drop: ShortcutDrop, cx: &mut Context<Self>) {
        if !self.settings.0.0.borrow().quick_access().can_move(id, drop) {
            return;
        }
        if let ShortcutDrop::Into(group) = drop {
            self.navigation.collapsed.remove(&group);
        }
        self.change_preferences(
            |prefs| {
                prefs.edit_quick_access(|access| {
                    access.move_item(id, drop);
                })
            },
            cx,
        );
    }

    pub(in crate::ui) fn navigation_settings(&self, cx: &Context<Self>) -> AnyElement {
        let prefs = self.settings.0.0.borrow();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        nav_action("quick-add-folder", "フォルダーを追加", Icon::FolderAdd)
                            .track_focus(&self.folder_picker.launcher)
                            .focus(|button| button.bg(color(Role::Hover)))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_folder_picker(window, cx)
                            })),
                    )
                    .child(
                        nav_action("quick-add-separator", "区切り線を追加", Icon::Remove).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.change_preferences(
                                    |prefs| {
                                        prefs.edit_quick_access(|access| {
                                            access.add(ShortcutKind::Separator)
                                        })
                                    },
                                    cx,
                                )
                            }),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(self.navigation.name.clone()))
                    .child(
                        nav_action(
                            "quick-save-group",
                            if self.navigation.editing_group.is_some() {
                                "名前を保存"
                            } else {
                                "グループを追加"
                            },
                            Icon::Workspaces,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.save_navigation_group(cx))),
                    ),
            )
            .children(self.navigation_settings_rows(&prefs.quick_access().entries, 0, cx))
            .child(drop_end("quick-editor-end", cx))
            .into_any_element()
    }

    fn navigation_settings_rows(
        &self,
        items: &[Shortcut],
        depth: usize,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        for item in items {
            let id = item.id;
            let label = self.shortcut_label(item);
            let drag_label = label.clone();
            let group = matches!(item.kind, ShortcutKind::Group { .. });
            let row = div()
                .id(("quick-editor-row", id as usize))
                .flex()
                .items_center()
                .gap_1()
                .pl(indent(depth))
                .min_h(px(28.))
                .rounded_md()
                .hover(|style| style.bg(color(Role::Hover)))
                .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                .when(group, |row| {
                    row.child(
                        nav_action(
                            ("quick-rename-group", id as usize),
                            "名前を編集",
                            Icon::Edit,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.navigation.editing_group = Some(id);
                                this.navigation
                                    .name
                                    .update(cx, |input, cx| input.set(label.clone(), cx));
                                window.focus(&this.navigation.name.read(cx).focus);
                            },
                        )),
                    )
                })
                .child(
                    styled_nav_action(("quick-remove", id as usize), "削除", Icon::Close, true)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.remove_navigation_item(id, cx)),
                        ),
                )
                .on_drag(ShortcutDrag(id), move |_, _, _, app| {
                    app.new(|_| NavigationLabel(drag_label.clone()))
                });
            if let ShortcutKind::Group { children, .. } = &item.kind {
                let row = drop_target(row, ShortcutDrop::Into(id), cx);
                rows.push(shortcut_drop_row(row, id, indent(depth), px(5.), false, cx));
                rows.extend(self.navigation_settings_rows(children, depth + 1, cx));
            } else {
                rows.push(shortcut_drop_row(row, id, indent(depth), px(5.), false, cx));
            }
        }
        rows
    }

    pub(super) fn sidebar(&mut self, cx: &Context<Self>, _: &mut Window) -> impl IntoElement {
        let fit = self.layout.sidebar;
        let (items, smooth, explorer_navigation) = {
            let prefs = self.settings.0.0.borrow();
            (
                prefs.quick_access().entries.clone(),
                prefs.appearance.smooth_wheel,
                prefs.explorer_navigation,
            )
        };
        self.navigation.wheel.set_smooth(smooth);
        let wheel = self.navigation.wheel.clone();
        let scroll = self.sidebar_scroll.clone();
        let view = cx.entity_id();
        let mut panel = div()
            .id("sidebar")
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .on_scroll_wheel(move |event, window, app| {
                wheel.handle(event, Some(scroll.clone()), None, view, window, app);
            })
            .bg(color(Role::Panel))
            .px(fit.space(4., 1.))
            .py_1()
            .flex()
            .flex_col()
            .gap(px(2.))
            .text_size(px(fit.size));
        let destinations = fixed_destinations();
        let (top, places) = destinations.split_at(if explorer_navigation {
            1
        } else {
            destinations.len()
        });
        panel = self.sidebar_destinations(panel, top, None, cx);
        let edit = nav_action("quick-edit", "クイックアクセスを編集", Icon::Settings)
            .px(fit.space(4., 1.))
            .on_click(cx.listener(|this, _, window, cx| this.open_navigation_settings(window, cx)));
        let rows = self.navigation_rows(&items, 0, cx);
        let geometry_rows = rows.iter().map(|(row, _)| *row).collect::<Vec<_>>();
        let viewport = self.sidebar_scroll.clone();
        let allow_pin = !self.modal_settings && !self.explorer_migration.is_open();
        let quick_access =
            div()
                .on_children_prepainted(move |bounds, window, _| {
                    let geometry = bounds.first().zip(bounds.last()).filter(|_| allow_pin).map(
                        |(first, last)| {
                            let bounds_visible = first.union(last).intersect(&viewport.bounds());
                            let rows = bounds
                                .iter()
                                .skip(1)
                                .copied()
                                .zip(geometry_rows.iter().copied())
                                .collect();
                            QuickAccessGeometry {
                                bounds: bounds_visible,
                                rows,
                            }
                        },
                    );
                    window_chrome::set_quick_access_geometry(window, geometry);
                })
                .id("quick-access-drops")
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(section_label("クイックアクセス", fit).flex_1())
                        .child(edit),
                )
                .children(rows.into_iter().map(|(_, element)| element))
                .child(drop_end("quick-end", cx));
        panel = panel.child(pin_drop_target(
            quick_access,
            ShortcutDrop::End,
            Role::Hover,
            cx,
        ));
        panel = self.sidebar_destinations(panel, places, Some("場所"), cx);
        panel = panel.child(section_label("デバイス", fit));
        for device in devices::snapshot().iter() {
            if let Some(location) = Item::Shell(device).location() {
                let mut id = DefaultHasher::new();
                if let Some(path) = &device.path {
                    path.hash(&mut id);
                } else {
                    device.pidl.hash(&mut id);
                }
                panel = panel.child(self.destination_row(
                    ("storage-device", id.finish() as usize),
                    device.name.to_string_lossy().into_owned(),
                    (location, None),
                    Icon::Computer,
                    self.navigation_mode("nav:device"),
                    cx,
                ));
            }
        }
        div()
            .id("sidebar-region")
            .relative()
            .w(px(self.layout.sidebar_width()))
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(panel.child(workspace_blank("sidebar-empty", cx).min_h_0().flex_1()))
            .child(scrollbars(Some(self.sidebar_scroll.clone()), None))
    }

    fn sidebar_destinations(
        &mut self,
        mut panel: Stateful<Div>,
        destinations: &[(&'static str, &str, Location, Icon)],
        mut heading: Option<&'static str>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        for (key, label, location, symbol) in destinations.iter().cloned() {
            let mode = self.navigation_mode(key);
            if mode == DisplayMode::Hidden {
                continue;
            }
            if let Some(heading) = heading.take() {
                panel = panel.child(section_label(heading, self.layout.sidebar));
            }
            panel = panel.child(self.destination_row(
                key,
                label.into(),
                (location, None),
                symbol,
                mode,
                cx,
            ));
        }
        panel
    }

    fn navigation_rows(
        &mut self,
        items: &[Shortcut],
        depth: usize,
        cx: &Context<Self>,
    ) -> Vec<(DropRow, AnyElement)> {
        let mut rows = Vec::new();
        for item in items {
            let id = item.id;
            let mode = self.navigation_mode(&shortcut_key(id));
            if mode == DisplayMode::Hidden {
                continue;
            }
            let is_group = matches!(item.kind, ShortcutKind::Group { .. });
            let label = self.shortcut_label(item);
            let drag_label = label.clone();
            let icon = if is_group {
                Icon::Workspaces
            } else {
                Icon::Folder
            };
            let separator = matches!(item.kind, ShortcutKind::Separator);
            let row = if let Some(path) = self.shortcut_path(item) {
                self.destination_row(
                    ("shortcut", id as usize),
                    label,
                    (Location::Folder(path), Some(id)),
                    icon,
                    mode,
                    cx,
                )
            } else if separator {
                div()
                    .id(("shortcut-separator", id as usize))
                    .h(px(5.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .child(div().h(px(1.)).w_full().bg(color(Role::Border)))
            } else {
                nav_row(
                    ("shortcut", id as usize),
                    label,
                    icon,
                    None,
                    mode,
                    false,
                    self.layout.sidebar,
                )
            };
            let current_depth = if mode == DisplayMode::IconOnly {
                0
            } else {
                depth
            };
            let inset = indent(current_depth) - px(4.) + self.layout.sidebar.space(4., 1.);
            let row = row
                .pl(inset)
                .on_drag(ShortcutDrag(id), move |_, _, _, app| {
                    app.new(|_| NavigationLabel(drag_label.clone()))
                });
            if let ShortcutKind::Group { children, .. } = &item.kind {
                let expanded = !self.navigation.collapsed.contains(&id);
                let row = row
                    .child(super::icons::icon(
                        if expanded {
                            Icon::ExpandMore
                        } else {
                            Icon::ChevronRight
                        },
                        px(12.),
                        color(Role::Muted),
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.navigation.collapsed.insert(id) {
                            this.navigation.collapsed.remove(&id);
                        }
                        cx.notify();
                    }));
                let into = ShortcutDrop::Into(id);
                let row = pin_drop_target(drop_target(row, into, cx), into, Role::Accent, cx);
                rows.push((
                    DropRow {
                        id,
                        group: true,
                        edge: px(5.),
                        indent: inset,
                    },
                    shortcut_drop_row(row, id, inset, px(5.), true, cx),
                ));
                if expanded {
                    rows.extend(self.navigation_rows(children, depth + 1, cx));
                }
            } else {
                let edge = if separator { px(2.) } else { px(5.) };
                rows.push((
                    DropRow {
                        id,
                        group: false,
                        edge,
                        indent: inset,
                    },
                    shortcut_drop_row(row, id, inset, edge, true, cx),
                ));
            }
        }
        rows
    }

    fn destination_row(
        &mut self,
        id: impl Into<ElementId>,
        label: String,
        destination: (Location, Option<u64>),
        fallback: Icon,
        mode: DisplayMode,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let (location, shortcut_id) = destination;
        let active = self.current().destination() == Some(&location);
        let target = location
            .path()
            .map(|path| AssetTarget::Path(path.to_owned()))
            .or_else(|| match &location {
                Location::Shell { pidl, .. } => Some(AssetTarget::Shell(pidl.clone())),
                _ => location.place().map(AssetTarget::Place),
            });
        let image = if mode.icons() {
            target.and_then(|target| self.asset(target, 20, false, None))
        } else {
            None
        };
        let menu_location = location.clone();
        let background_location = location.clone();
        nav_row(
            id,
            label,
            fallback,
            image,
            mode,
            active,
            self.layout.sidebar,
        )
        .on_click(cx.listener(move |this, _, _, cx| this.visit_location(location.clone(), cx)))
        .when(background_location.path().is_some(), |row| {
            row.on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.add_background_tab(background_location.clone(), cx);
                }),
            )
        })
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                this.sidebar_menu(
                    menu_location.clone(),
                    shortcut_id,
                    event.position,
                    window,
                    cx,
                );
            }),
        )
    }
}

fn indent(depth: usize) -> gpui::Pixels {
    px(4. + 10. * depth.min(12) as f32)
}

fn section_label(label: &'static str, fit: FittedText) -> Div {
    div()
        .flex()
        .min_w_0()
        .px(fit.space(4., 1.))
        .pt_1()
        .text_size(px((fit.size - 2.).max(8.)))
        .text_color(color(Role::Muted))
        .child(div().min_w_0().truncate().child(label))
}

fn nav_row(
    id: impl Into<ElementId>,
    label: String,
    symbol: Icon,
    image: Option<Arc<RenderImage>>,
    mode: DisplayMode,
    selected: bool,
    fit: FittedText,
) -> Stateful<Div> {
    let foreground = if selected {
        Role::SelectionText
    } else {
        Role::Ink
    };
    let tooltip = label.clone();
    div()
        .id(id)
        .flex()
        .items_center()
        .min_w_0()
        .gap(fit.space(4., 1.))
        .px(fit.space(4., 1.))
        .min_h(px(32.))
        .flex_shrink_0()
        .rounded_md()
        .cursor_pointer()
        .tab_index(0)
        .bg(color(if selected {
            Role::Selected
        } else {
            Role::Panel
        }))
        .text_color(color(foreground))
        .hover(move |row| {
            row.bg(color(if selected {
                Role::Selected
            } else {
                Role::Hover
            }))
        })
        .when(mode.icons(), |row| match image {
            Some(image) => row.child(img(image).size(px(20.)).flex_shrink_0()),
            None => row.child(icon(symbol, px(20.), color(foreground))),
        })
        .when(mode.label(), |row| {
            row.child(div().min_w_0().truncate().child(label))
        })
        .tooltip(move |_, app| app.new(|_| NavigationLabel(tooltip.clone())).into())
}

fn nav_action(id: impl Into<ElementId>, title: &'static str, symbol: Icon) -> Stateful<Div> {
    styled_nav_action(id, title, symbol, false)
}

fn styled_nav_action(
    id: impl Into<ElementId>,
    title: &'static str,
    symbol: Icon,
    red: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_1()
        .px_1()
        .py_1()
        .rounded_md()
        .cursor_pointer()
        .tab_index(0)
        .text_color(color(Role::Ink))
        .when(red, |row| {
            action_style::highlight(row).child(action_icon(symbol, px(16.)))
        })
        .when(!red, |row| {
            row.hover(|row| row.bg(color(Role::Hover))).child(icon(
                symbol,
                px(16.),
                color(Role::Ink),
            ))
        })
        .when(title != "クイックアクセスを編集", |row| {
            row.child(title)
        })
        .tooltip(move |_, app| app.new(|_| NavigationLabel(title.into())).into())
}

fn shortcut_drop_row(
    row: Stateful<Div>,
    id: u64,
    inset: Pixels,
    edge: gpui::Pixels,
    sidebar: bool,
    cx: &Context<Explorer>,
) -> AnyElement {
    let insertion = |label, target, top| {
        let element = drop_target(
            div()
                .id((label, id as usize))
                .absolute()
                .left(inset)
                .right_0()
                .h(edge)
                .when(top, |line| line.top_0())
                .when(!top, |line| line.bottom_0()),
            target,
            cx,
        );
        if sidebar {
            pin_drop_target(element, target, Role::Accent, cx)
        } else {
            element
        }
    };
    div()
        .relative()
        .flex_shrink_0()
        .child(row)
        .child(insertion("shortcut-before", ShortcutDrop::Before(id), true))
        .child(insertion("shortcut-after", ShortcutDrop::After(id), false))
        .into_any_element()
}

fn drop_end(id: &'static str, cx: &Context<Explorer>) -> Stateful<Div> {
    drop_target(
        div().id(id).ml(indent(0)).h(px(4.)).flex_shrink_0(),
        ShortcutDrop::End,
        cx,
    )
}

fn drop_target(
    element: Stateful<Div>,
    drop: ShortcutDrop,
    cx: &Context<Explorer>,
) -> Stateful<Div> {
    let target = cx.entity();
    element
        .can_drop(move |drag, _, app| {
            drag.downcast_ref::<ShortcutDrag>().is_none_or(|drag| {
                target
                    .read(app)
                    .settings
                    .0
                    .0
                    .borrow()
                    .quick_access()
                    .can_move(drag.0, drop)
            })
        })
        .drag_over::<ShortcutDrag>(|style, _, _, _| style.bg(color(Role::Accent)))
        .on_drop(cx.listener(move |this, drag: &ShortcutDrag, _, cx| {
            this.accept_navigation_drop(drag.0, drop, cx);
        }))
}

fn pin_drop_target(
    element: Stateful<Div>,
    drop: ShortcutDrop,
    highlight: Role,
    cx: &Context<Explorer>,
) -> Stateful<Div> {
    element
        .drag_over::<TabDrag>(move |style, drag, _, _| {
            if drag.pinnable {
                style.bg(color(highlight))
            } else {
                style
            }
        })
        .drag_over::<FileDrag>(move |style, drag, _, _| {
            if drag.folders().is_empty() {
                style
            } else {
                style.bg(color(highlight))
            }
        })
        .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(color(highlight)))
        .on_drop(cx.listener(move |this, drag: &TabDrag, window, cx| {
            this.pin_tab(*drag, drop, window, cx);
        }))
        .on_drop(cx.listener(move |this, drag: &FileDrag, _, cx| {
            this.add_quick_access_paths(drag.folders(), drop, cx);
        }))
        .on_drop(cx.listener(move |this, drag: &ExternalPaths, window, cx| {
            this.pin_external_folders(drag.paths().to_vec(), drop, window, cx);
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_tab_pin_uses_visible_row_edges_and_group_body() {
        let geometry = QuickAccessGeometry {
            bounds: Bounds {
                origin: point(px(8.), px(10.)),
                size: size(px(120.), px(60.)),
            },
            rows: vec![(
                Bounds {
                    origin: point(px(8.), px(20.)),
                    size: size(px(120.), px(28.)),
                },
                DropRow {
                    id: 7,
                    group: true,
                    edge: px(5.),
                    indent: px(16.),
                },
            )],
        };
        let target = |x, y| geometry.target(point(px(x), px(y)));
        assert_eq!(target(60., 9.), None);
        assert_eq!(target(60., 12.), Some(ShortcutDrop::End));
        assert_eq!(target(24., 24.), Some(ShortcutDrop::Before(7)));
        assert_eq!(target(23., 24.), Some(ShortcutDrop::Into(7)));
        assert_eq!(target(60., 25.), Some(ShortcutDrop::Into(7)));
        assert_eq!(target(60., 43.), Some(ShortcutDrop::After(7)));
        assert_eq!(
            geometry.marker(ShortcutDrop::Before(7)).unwrap().left(),
            px(24.)
        );
    }
}
