use std::{
    collections::HashSet,
    ffi::OsString,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    AnyElement, Context, Div, ElementId, Entity, MouseButton, MouseDownEvent, PathPromptOptions,
    Render, RenderImage, Stateful, Window, div, img, prelude::*, px,
};

use crate::{
    input::{Input, InputEvent},
    prefs::{DisplayMode, Shortcut, ShortcutDrop, ShortcutKind},
    presentation::{AssetTarget, devices},
    theme::{Role, color},
};

use super::{
    Explorer, Item, Location,
    icons::{Icon, icon},
    scrolling::{WheelState, scrollbars},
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
        if self.quick_access_id(path).is_none() {
            self.change_preferences(
                |prefs| prefs.edit_quick_access(|access| access.add_folder(path)),
                cx,
            );
        }
    }

    fn pick_navigation_folder(&self, window: &Window, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("クイックアクセスに追加するフォルダー".into()),
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = prompt.await;
            let _ = view.update_in(cx, |this, _, cx| match result {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.first() {
                        this.add_quick_access(path, cx);
                    }
                }
                Ok(Err(error)) => {
                    this.status = Some(format!("フォルダー選択に失敗 · {error}"));
                    cx.notify();
                }
                _ => {}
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
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.pick_navigation_folder(window, cx)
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
                    nav_action(("quick-remove", id as usize), "削除", Icon::Close).on_click(
                        cx.listener(move |this, _, _, cx| this.remove_navigation_item(id, cx)),
                    ),
                )
                .on_drag(ShortcutDrag(id), move |_, _, _, app| {
                    app.new(|_| NavigationLabel(drag_label.clone()))
                });
            if let ShortcutKind::Group { children, .. } = &item.kind {
                let row = drop_target(row, ShortcutDrop::Into(id), cx);
                rows.push(shortcut_drop_row(row, id, depth, px(5.), cx));
                rows.extend(self.navigation_settings_rows(children, depth + 1, cx));
            } else {
                rows.push(shortcut_drop_row(row, id, depth, px(5.), cx));
            }
        }
        rows
    }

    pub(super) fn sidebar(&mut self, cx: &Context<Self>, _: &mut Window) -> impl IntoElement {
        let (items, smooth) = {
            let prefs = self.settings.0.0.borrow();
            (
                prefs.quick_access().entries.clone(),
                prefs.appearance.smooth_wheel,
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
            .p_1()
            .flex()
            .flex_col()
            .gap(px(2.))
            .text_size(px(self.layout.sidebar_font()));
        for (key, label, location, symbol) in fixed_destinations() {
            let mode = self.navigation_mode(key);
            if mode != DisplayMode::Hidden {
                panel = panel.child(self.destination_row(
                    key,
                    label.into(),
                    (location, None),
                    symbol,
                    mode,
                    cx,
                ));
            }
        }
        let edit = nav_action("quick-edit", "クイックアクセスを編集", Icon::Settings)
            .on_click(cx.listener(|this, _, window, cx| this.open_navigation_settings(window, cx)));
        panel = panel
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_label("クイックアクセス").flex_1())
                    .child(edit),
            )
            .children(self.navigation_rows(&items, 0, cx))
            .child(drop_end("quick-end", cx))
            .child(section_label("デバイス"));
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
            .child(panel)
            .child(scrollbars(Some(self.sidebar_scroll.clone()), None))
    }

    fn navigation_rows(
        &mut self,
        items: &[Shortcut],
        depth: usize,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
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
                nav_row(("shortcut", id as usize), label, icon, None, mode, false)
            };
            let current_depth = if mode == DisplayMode::IconOnly {
                0
            } else {
                depth
            };
            let row = row
                .pl(indent(current_depth))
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
                let row = drop_target(row, ShortcutDrop::Into(id), cx);
                rows.push(shortcut_drop_row(row, id, current_depth, px(5.), cx));
                if expanded {
                    rows.extend(self.navigation_rows(children, depth + 1, cx));
                }
            } else {
                let edge = if separator { px(2.) } else { px(5.) };
                rows.push(shortcut_drop_row(row, id, current_depth, edge, cx));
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
        nav_row(id, label, fallback, image, mode, active)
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

fn section_label(label: &'static str) -> Div {
    div()
        .flex()
        .min_w_0()
        .px_1()
        .pt_1()
        .text_xs()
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
        .gap_1()
        .px_1()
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
        .hover(|row| row.bg(color(Role::Hover)))
        .child(icon(symbol, px(16.), color(Role::Ink)))
        .when(title != "クイックアクセスを編集", |row| {
            row.child(title)
        })
        .tooltip(move |_, app| app.new(|_| NavigationLabel(title.into())).into())
}

fn shortcut_drop_row(
    row: Stateful<Div>,
    id: u64,
    depth: usize,
    edge: gpui::Pixels,
    cx: &Context<Explorer>,
) -> AnyElement {
    let insertion = |label, target, top| {
        drop_target(
            div()
                .id((label, id as usize))
                .absolute()
                .left(indent(depth))
                .right_0()
                .h(edge)
                .when(top, |line| line.top_0())
                .when(!top, |line| line.bottom_0()),
            target,
            cx,
        )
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
            drag.downcast_ref::<ShortcutDrag>().is_some_and(|drag| {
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
