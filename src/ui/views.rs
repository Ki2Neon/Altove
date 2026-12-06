use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, ExternalPaths, FontWeight, MouseButton,
    MouseDownEvent, ObjectFit, Pixels, Render, RenderImage, Stateful, UniformList,
    UniformListScrollHandle, Window, WindowControlArea, div, img, prelude::*, px, uniform_list,
};

use crate::input::InputEvent;
use crate::native_menu::MenuAction;
use crate::prefs::{Column, GroupBy, Layout, ViewPrefs};
use crate::presentation::{AssetTarget, Event, IconImage, ItemDetails, Preview, Request};
use crate::theme::{self, Role, color};

use super::controls::column_label;
use super::icons::{Icon, icon};
use super::{
    Command, Explorer, Item, Items, Location, NameEdit, Shortcut, TAB_LIMIT, TabDrag,
    model::ItemId, window_chrome,
};

const SIDEBAR_WIDTH: f32 = 196.;
const PANE_WIDTH: f32 = 280.;
const ASSET_LIMIT: usize = 16 * 1024 * 1024;
pub(super) const TAB_ROW_HEIGHT: Pixels = px(45.);
const TAB_HEIGHT: Pixels = px(36.);
const CAPTION_BUTTON_WIDTH: f32 = 46.;
pub(super) const CAPTION_BUTTONS_WIDTH: Pixels = px(CAPTION_BUTTON_WIDTH * 3.);

#[derive(Clone, PartialEq, Eq, Hash)]
struct AssetKey {
    target: AssetTarget,
    size: u32,
    thumbnail: bool,
    version: Option<SystemTime>,
}

#[derive(Default)]
pub(super) struct AssetCache {
    images: HashMap<AssetKey, (Option<Arc<RenderImage>>, usize)>,
    pending: HashMap<u64, AssetKey>,
    order: VecDeque<AssetKey>,
    bytes: usize,
    projection: Projection,
    retired_previews: Vec<Arc<RenderImage>>,
}

impl AssetCache {
    fn load(&mut self, token: u64, result: Result<IconImage, String>, window: &mut Window) -> bool {
        let Some(key) = self.pending.remove(&token) else {
            return false;
        };
        let byte_count = result.as_ref().map_or(0, |image| image.bgra.len());
        self.images.insert(
            key.clone(),
            (result.ok().and_then(render_image), byte_count),
        );
        self.order.push_back(key);
        self.bytes += byte_count;
        while self.bytes > ASSET_LIMIT || self.images.len() > 512 {
            if let Some(oldest) = self.order.pop_front()
                && let Some((image, bytes)) = self.images.remove(&oldest)
            {
                self.bytes -= bytes;
                if let Some(image) = image {
                    let _ = window.drop_image(image);
                }
            }
        }
        true
    }
}

fn render_image(image: IconImage) -> Option<Arc<RenderImage>> {
    let pixels = image::RgbaImage::from_raw(image.width, image.height, image.bgra)?;
    Some(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
}

#[derive(Default)]
pub(super) struct Panes {
    key: Option<(PathBuf, bool, bool)>,
    details_token: Option<u64>,
    preview_token: Option<u64>,
    details: Option<Result<ItemDetails, String>>,
    preview: Option<Result<PreviewDisplay, String>>,
    page: u32,
}

enum PreviewDisplay {
    Text(String),
    Image(Arc<RenderImage>),
    Pdf { image: Arc<RenderImage>, pages: u32 },
}

fn preview_display(value: Preview) -> Result<PreviewDisplay, String> {
    match value {
        Preview::Text(text) => Some(PreviewDisplay::Text(text)),
        Preview::Image(image) => render_image(image).map(PreviewDisplay::Image),
        Preview::Pdf { image, pages } => {
            render_image(image).map(|image| PreviewDisplay::Pdf { image, pages })
        }
    }
    .ok_or_else(|| "画像を表示できない".into())
}

struct DragLabel(String);

impl Render for DragLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(color(Role::Selected))
            .text_color(color(Role::Ink))
            .child(self.0.clone())
    }
}

struct FileDrag(OnceCell<Vec<PathBuf>>);

impl FileDrag {
    fn paths(&self) -> Vec<PathBuf> {
        self.0.get().cloned().unwrap_or_default()
    }
}

struct ColumnDrag(Column);

#[derive(Default)]
struct Projection {
    key: Option<(usize, usize, GroupBy, usize, u64, u64, u64)>,
    collapsed: std::collections::HashSet<String>,
    columns: usize,
    rows: Vec<DisplayRow>,
    inverse: Vec<usize>,
    visible: Vec<usize>,
    positions: Vec<usize>,
}

enum DisplayRow {
    Group(String, usize),
    Items(Range<usize>),
}

impl Projection {
    fn update(
        &mut self,
        items: Items<'_>,
        group: GroupBy,
        columns: usize,
        tab_key: (u64, u64, u64),
        collapsed: &std::collections::HashSet<String>,
    ) {
        let ptr = match items {
            Items::Files(rows) => rows.as_ptr().cast::<()>() as usize,
            Items::Shell(rows) => rows.as_ptr().cast::<()>() as usize,
        };
        let key = (
            ptr,
            items.len(),
            group,
            columns,
            tab_key.0,
            tab_key.1,
            tab_key.2,
        );
        if self.key == Some(key) && self.collapsed == *collapsed {
            return;
        }
        self.key = Some(key);
        self.collapsed.clone_from(collapsed);
        self.columns = columns;
        self.rows.clear();
        self.inverse.clear();
        self.visible.clear();
        self.positions.clear();
        if group == GroupBy::None {
            return;
        }
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, item) in items.iter().enumerate() {
            groups
                .entry(group_label(item, group))
                .or_default()
                .push(index);
        }
        self.inverse.resize(items.len(), 0);
        self.positions.resize(items.len(), usize::MAX);
        for (label, indices) in groups {
            let header = self.rows.len();
            let expanded = !collapsed.contains(&label);
            self.rows.push(DisplayRow::Group(label, indices.len()));
            if expanded {
                for line in indices.chunks(columns) {
                    let start = self.visible.len();
                    for &index in line {
                        self.inverse[index] = self.rows.len();
                        self.positions[index] = self.visible.len();
                        self.visible.push(index);
                    }
                    self.rows.push(DisplayRow::Items(start..self.visible.len()));
                }
            } else {
                for index in indices {
                    self.inverse[index] = header;
                }
            }
        }
    }

    fn len(&self, count: usize) -> usize {
        if self.rows.is_empty() {
            count.div_ceil(self.columns.max(1))
        } else {
            self.rows.len()
        }
    }

    fn row(&self, index: usize, count: usize) -> DisplayRow {
        match self.rows.get(index) {
            Some(DisplayRow::Group(name, len)) => DisplayRow::Group(name.clone(), *len),
            Some(DisplayRow::Items(rows)) => DisplayRow::Items(rows.clone()),
            None => {
                let start = index * self.columns;
                DisplayRow::Items(start..(start + self.columns).min(count))
            }
        }
    }

    fn indices(&self, range: Range<usize>) -> Vec<usize> {
        if self.rows.is_empty() {
            range.collect()
        } else {
            self.visible[range].to_vec()
        }
    }

    fn position(&self, index: usize) -> Option<usize> {
        self.positions
            .get(index)
            .copied()
            .filter(|position| *position != usize::MAX)
    }

    fn navigation(&self, from: Option<usize>, back: bool) -> Option<usize> {
        let Some(index) = from else {
            return (if back {
                self.visible.last()
            } else {
                self.visible.first()
            })
            .copied();
        };
        let display_row = *self.inverse.get(index)?;
        let column = self
            .position(index)
            .and_then(|position| match &self.rows[display_row] {
                DisplayRow::Items(range) => Some(position - range.start),
                _ => None,
            })
            .unwrap_or_default();
        let target = if back {
            self.rows[..display_row].iter().rev().find_map(row_items)
        } else {
            self.rows[(display_row + 1)..].iter().find_map(row_items)
        };
        target
            .map(|range| self.visible[range.start + column.min(range.len() - 1)])
            .or_else(|| self.position(index).map(|_| index))
    }
}

fn row_items(row: &DisplayRow) -> Option<&Range<usize>> {
    if let DisplayRow::Items(range) = row {
        Some(range)
    } else {
        None
    }
}

impl Explorer {
    pub(super) fn visible_selection_rows(&self) -> Vec<usize> {
        let tab = self.current();
        let items = tab.displayed();
        let group = self.view(tab).group;
        if group == GroupBy::None || self.collapsed.is_empty() {
            return (0..items.len()).collect();
        }
        items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                (!self.collapsed.contains(&group_label(item, group))).then_some(index)
            })
            .collect()
    }

    pub(super) fn is_visible_row(&self, index: usize) -> bool {
        let tab = self.current();
        let Some(item) = tab.displayed().get(index) else {
            return false;
        };
        let group = self.view(tab).group;
        group == GroupBy::None
            || self.collapsed.is_empty()
            || !self.collapsed.contains(&group_label(item, group))
    }

    pub(super) fn list_row(&self, logical_index: usize) -> usize {
        let projection = &self.assets.projection;
        projection
            .inverse
            .get(logical_index)
            .copied()
            .unwrap_or_else(|| logical_index / projection.columns.max(1))
    }

    pub(super) fn grouped_range(&self, anchor: usize, row: usize) -> Option<Vec<usize>> {
        let projection = &self.assets.projection;
        if projection.rows.is_empty() {
            return None;
        }
        let Some(end) = projection.position(row) else {
            return Some(Vec::new());
        };
        let start = projection.position(anchor).unwrap_or(end);
        Some(projection.visible[start.min(end)..=start.max(end)].to_vec())
    }

    pub(super) fn navigation_row(&self, cursor: Option<usize>, back: bool) -> Option<usize> {
        let projection = &self.assets.projection;
        if !projection.rows.is_empty() {
            return projection.navigation(cursor, back);
        }
        let last = self.current().displayed().len().checked_sub(1)?;
        let columns = projection.columns.max(1);
        Some(match cursor {
            Some(index) if back => index.checked_sub(columns).unwrap_or(index).min(last),
            Some(index) if index / columns < last / columns => {
                index.saturating_add(columns).min(last)
            }
            Some(index) => index.min(last),
            None if back => last,
            None => 0,
        })
    }

    pub(super) fn presentation_asset(
        &mut self,
        event: Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let update = match event {
            Event::Icon { token, result } => self.assets.load(token, result, window),
            Event::Details { token, result } if self.panes.details_token == Some(token) => {
                self.panes.details_token = None;
                self.panes.details = Some(result);
                true
            }
            Event::Preview { token, result } if self.panes.preview_token == Some(token) => {
                self.panes.preview_token = None;
                self.panes.preview = Some(result.and_then(preview_display));
                true
            }
            _ => false,
        };
        if update {
            cx.notify();
        }
    }

    pub(super) fn reset_selection_panes(&mut self, _: &mut Context<Self>) {
        let (details, preview) = {
            let prefs = self.settings.0.0.borrow();
            (prefs.details, prefs.preview)
        };
        let selection = self.current().selected_entry().and_then(|entry| {
            if !details && !preview {
                return None;
            }
            Some((
                entry.path()?.to_owned(),
                details,
                preview && !entry.directory(),
            ))
        });
        if selection == self.panes.key {
            return;
        }
        let (keep_details, keep_preview) = self
            .panes
            .key
            .as_ref()
            .zip(selection.as_ref())
            .filter(|(before, after)| before.0 == after.0)
            .map_or((false, false), |(before, after)| {
                (before.1 && after.1, before.2 && after.2)
            });
        if !keep_details {
            if let Some(token) = self.panes.details_token.take() {
                self.presentation.cancel(token);
            }
            self.panes.details = None;
        }
        if !keep_preview {
            if let Some(token) = self.panes.preview_token.take() {
                self.presentation.cancel(token);
            }
            self.retire_preview_image();
            self.panes.page = 0;
        }
        self.panes.key.clone_from(&selection);
        if let Some((path, details, preview)) = selection {
            if details && !keep_details {
                let token = self.request_id();
                match self.presentation.try_send(Request::Details {
                    token,
                    path: path.clone(),
                }) {
                    Ok(()) => self.panes.details_token = Some(token),
                    Err(err) => self.panes.details = Some(Err(err)),
                }
            }
            if preview && !keep_preview {
                self.preview_page(path, 0);
            }
        }
    }

    fn preview_page(&mut self, path: PathBuf, page: u32) {
        if let Some(previous) = self.panes.preview_token.take() {
            self.presentation.cancel(previous);
        }
        let token = self.request_id();
        self.panes.page = page;
        self.retire_preview_image();
        match self
            .presentation
            .try_send(Request::Preview { token, path, page })
        {
            Ok(()) => self.panes.preview_token = Some(token),
            Err(err) => self.panes.preview = Some(Err(err)),
        }
    }

    fn retire_preview_image(&mut self) {
        if let Some(Ok(PreviewDisplay::Image(image) | PreviewDisplay::Pdf { image, .. })) =
            self.panes.preview.take()
        {
            self.assets.retired_previews.push(image);
        }
    }

    fn asset(
        &mut self,
        target: AssetTarget,
        size: u32,
        thumbnail: bool,
        version: Option<SystemTime>,
    ) -> Option<Arc<RenderImage>> {
        let key = AssetKey {
            target,
            size,
            thumbnail,
            version,
        };
        if let Some((image, _)) = self.assets.images.get(&key) {
            return image.clone();
        }
        if self.assets.pending.len() < 40
            && !self.assets.pending.values().any(|pending| pending == &key)
        {
            let token = self.request_id();
            let request = Request::Icon {
                token,
                target: key.target.clone(),
                size,
                thumbnail,
            };
            if self.presentation.try_send(request).is_ok() {
                self.assets.pending.insert(token, key);
            }
        }
        None
    }

    fn control(
        &self,
        label: &'static str,
        command: Command,
        enabled: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let symbol = match command {
            Command::Back => Some(Icon::ArrowLeft),
            Command::Forward => Some(Icon::ArrowRight),
            Command::Parent => Some(Icon::ArrowUp),
            Command::Refresh => Some(Icon::Refresh),
            Command::NewTab => Some(Icon::Add),
            Command::NewFolder => Some(Icon::FolderAdd),
            _ => None,
        };
        let control = if let Some(symbol) = symbol {
            icon_button(label, symbol, enabled).child(label)
        } else {
            button(label, label, enabled)
        };
        control.on_click(cx.listener(move |this, _, window, cx| {
            if enabled {
                this.dispatch(command, window, cx);
            }
        }))
    }

    fn tab_row(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let owner = window.window_handle();
        let native_chrome = window_chrome::is_installed(window);
        let tabs = div()
            .when(native_chrome, |row| {
                let scroll = self.tab_strip.clone();
                let tab_count = self.tabs.len();
                row.on_children_prepainted(move |bounds, window, _| {
                    window_chrome::tab_controls(&bounds, &scroll, tab_count, window);
                })
            })
            .flex()
            .relative()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(
                div()
                    .id("tabs")
                    .flex()
                    .min_w_0()
                    .gap_1()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_strip)
                    .children(self.tabs.iter().enumerate().map(|(index, tab)| {
                        let id = tab.id;
                        let active = index == self.active;
                        let label = tab.destination().map_or_else(
                            || "タブ".into(),
                            |where_| where_.label().to_string_lossy().into_owned(),
                        );
                        let drag_label = label.clone();
                        div()
                            .id(("tab", id))
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .h(TAB_HEIGHT)
                            .px_1()
                            .rounded_t_md()
                            .border_1()
                            .border_b_0()
                            .border_color(color(if active { Role::Accent } else { Role::Border }))
                            .bg(color(if active { Role::Surface } else { Role::Panel }))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    this.tab_menu(id, event.position, cx)
                                }),
                            )
                            .on_drag(
                                TabDrag {
                                    window: owner,
                                    tab: id,
                                },
                                move |drag, _, _, app| {
                                    super::tab_drop::remember_tab_drag(*drag, app);
                                    app.new(|_| DragLabel(drag_label.clone()))
                                },
                            )
                            .on_drop(cx.listener(move |this, drag: &TabDrag, window, cx| {
                                this.receive_tab(*drag, Some(id), window, cx)
                            }))
                            .child(
                                button(("tab-open", id), label, true)
                                    .min_w(px(100.))
                                    .max_w(px(192.))
                                    .truncate()
                                    .text_color(color(if active {
                                        Role::Accent
                                    } else {
                                        Role::Muted
                                    }))
                                    .font_weight(if active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.switch_to(index, window, cx)
                                    })),
                            )
                            .child(icon_button(("tab-close", id), Icon::Close, true).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.close_tab(index, window, cx)
                                }),
                            ))
                    })),
            )
            .child(
                self.control("タブ", Command::NewTab, self.tabs.len() < TAB_LIMIT, cx)
                    .flex_shrink_0()
                    .on_drop(cx.listener(|this, drag: &TabDrag, window, cx| {
                        this.receive_tab(*drag, None, window, cx)
                    })),
            )
            .when(self.modal_settings, |tabs| {
                tabs.child(div().absolute().inset_0().occlude().bg(theme::scrim()))
            });
        let maximize_icon = if window.is_maximized() {
            Icon::FilterNone
        } else {
            Icon::CropSquare
        };
        let caption_ink = color(if window.is_window_active() {
            Role::Ink
        } else {
            Role::Muted
        });
        div()
            .when(native_chrome, |row| {
                row.on_children_prepainted(window_chrome::titlebar)
            })
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(TAB_ROW_HEIGHT)
            .pl_3()
            // Leave the top edge to the Windows resize frame.
            .pt(px(8.))
            .bg(color(Role::Bar))
            .border_b_1()
            .border_color(color(Role::Border))
            .child(tabs)
            .child(
                div()
                    .flex_1()
                    .min_w(px(48.))
                    .h(TAB_HEIGHT)
                    .when(!native_chrome, |gap| {
                        gap.window_control_area(WindowControlArea::Drag)
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .w(CAPTION_BUTTONS_WIDTH)
                    .children(
                        [
                            (WindowControlArea::Min, Icon::Remove),
                            (WindowControlArea::Max, maximize_icon),
                            (WindowControlArea::Close, Icon::Close),
                        ]
                        .map(|(area, symbol)| {
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(CAPTION_BUTTON_WIDTH))
                                .h(TAB_HEIGHT)
                                .when(!native_chrome, |button| button.window_control_area(area))
                                .when(window.is_window_hovered(), |button| {
                                    button.hover(|style| style.bg(color(Role::Hover)))
                                })
                                .child(icon(symbol, px(16.), caption_ink))
                        }),
                    ),
            )
    }

    fn sidebar(&mut self, cx: &Context<Self>) -> impl IntoElement {
        let mut places = vec![
            ("ホーム".to_owned(), Location::Home, Icon::Home),
            ("PC".to_owned(), Location::ThisPc, Icon::Computer),
            ("ネットワーク".to_owned(), Location::Network, Icon::Network),
            ("ごみ箱".to_owned(), Location::RecycleBin, Icon::Delete),
        ];
        places.extend(self.known_folders.iter().map(|folder| {
            (
                folder.name.to_string_lossy().into_owned(),
                Location::Folder(folder.path.clone()),
                Icon::Folder,
            )
        }));
        let pins: Vec<_> = self
            .settings
            .0
            .0
            .borrow()
            .pins
            .iter()
            .map(|path| path.path())
            .collect();
        let this_place = self.current().destination().cloned();
        let mut panel = div()
            .id("sidebar")
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .bg(color(Role::Panel))
            .border_r_1()
            .border_color(color(Role::Border))
            .p_2()
            .flex()
            .flex_col()
            .gap_1();
        for (index, (label, location, symbol)) in places.into_iter().enumerate() {
            let selected = this_place.as_ref() == Some(&location);
            let target = location
                .path()
                .map(|path| AssetTarget::Path(path.to_owned()))
                .or_else(|| location.place().map(AssetTarget::Place));
            let icon = target.and_then(|target| self.asset(target, 20, false, None));
            let menu_location = location.clone();
            panel = panel.child(
                nav_row(("place", index), label, symbol, icon, selected)
                    .on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.visit_location(location.clone(), cx)
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.sidebar_menu(menu_location.clone(), event.position, window, cx);
                        }),
                    ),
            );
        }
        panel = panel.child(
            div()
                .mt_3()
                .px_2()
                .text_xs()
                .text_color(color(Role::Muted))
                .child("ピン留め"),
        );
        for (index, path) in pins.into_iter().enumerate() {
            let location = Location::Folder(path.clone());
            let selected = this_place.as_ref() == Some(&location);
            let icon = self.asset(AssetTarget::Path(path.clone()), 20, false, None);
            let menu_location = location.clone();
            panel = panel.child(
                nav_row(
                    ("pin", index),
                    file_label(&path),
                    Icon::Folder,
                    icon,
                    selected,
                )
                .on_click(
                    cx.listener(move |this, _, _, cx| this.visit_location(location.clone(), cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.sidebar_menu(menu_location.clone(), event.position, window, cx);
                    }),
                ),
            );
        }
        let panel = panel
            .child(
                icon_button("pin-current", Icon::Pin, self.current().path().is_some())
                    .child("現在の場所をピン留め")
                    .on_click(cx.listener(|this, _, _, cx| this.pin_current(cx))),
            )
            .child(self.folder_tree(cx));
        div()
            .id("sidebar-region")
            .relative()
            .w(px(SIDEBAR_WIDTH))
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(panel)
            .child(super::scrolling::scrollbars(
                Some(self.sidebar_scroll.clone()),
                None,
            ))
    }

    fn address_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let tab = self.current();
        let location = tab.destination();
        let crumbs = location
            .and_then(Location::path)
            .map_or_else(Vec::new, |path| {
                let mut parts = path
                    .ancestors()
                    .filter(|path| !path.as_os_str().is_empty())
                    .map(Path::to_owned)
                    .collect::<Vec<_>>();
                parts.reverse();
                if parts.len() > 5 {
                    parts.drain(..parts.len() - 5);
                }
                parts
            });
        let path_field = if self.address_edit {
            self.address.clone().into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .min_w_0()
                .h(px(32.))
                .gap_1()
                .overflow_hidden()
                .when(crumbs.is_empty(), |row| {
                    row.child(
                        div().px_2().truncate().child(
                            location.map_or_else(String::new, |location| location.address()),
                        ),
                    )
                })
                .children(crumbs.into_iter().enumerate().map(|(index, path)| {
                    div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .gap_1()
                        .when(index != 0, |row| {
                            row.child(icon(Icon::ChevronRight, px(14.), color(Role::Muted)))
                        })
                        .child(
                            button(("crumb", index), file_label(&path), true)
                                .max_w(px(132.))
                                .truncate()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.visit_location(Location::Folder(path.clone()), cx)
                                })),
                        )
                }))
                .child(
                    div()
                        .id("edit-address-region")
                        .min_w(px(16.))
                        .h_full()
                        .flex_1()
                        .cursor_text()
                        .on_click(cx.listener(|this, _, window, cx| this.edit_address(window, cx))),
                )
                .child(
                    button("edit-address", "パス", true)
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, window, cx| this.edit_address(window, cx))),
                )
                .into_any_element()
        };
        div()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_2()
            .bg(color(Role::Panel))
            .child(self.control("戻る", Command::Back, tab.position > 0, cx))
            .child(self.control(
                "進む",
                Command::Forward,
                tab.position + 1 < tab.history.len(),
                cx,
            ))
            .child(self.control(
                "上へ",
                Command::Parent,
                tab.path().and_then(Path::parent).is_some(),
                cx,
            ))
            .child(self.control("更新", Command::Refresh, tab.location.is_some(), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(34.))
                    .overflow_hidden()
                    .rounded_md()
                    .border_1()
                    .border_color(color(Role::Border))
                    .bg(color(Role::Surface))
                    .child(path_field),
            )
            .child(self.control("参照", Command::ChooseFolder, true, cx))
            .child(
                div()
                    .w(px(174.))
                    .flex_shrink_0()
                    .when(tab.path().is_some(), |row| row.child(self.query.clone())),
            )
            .when(tab.path().is_some(), |row| {
                row.child(
                    button("recursive-search", "配下", true)
                        .flex()
                        .items_center()
                        .gap_1()
                        .when(tab.recursive, |row| {
                            row.child(icon(Icon::Check, px(14.), color(Role::Accent)))
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_recursive(!this.current().recursive, cx)
                        })),
                )
            })
    }

    fn command_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let tab = self.current();
        let available = self.operation.is_none();
        let folder = tab.folder_for_operation().is_some() && available;
        let files = tab
            .selected
            .iter()
            .any(|item| matches!(item, ItemId::File(_)))
            && tab.pending.is_none()
            && available;
        let one = tab.selected.len() == 1 && files;
        div()
            .id("command-bar")
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .overflow_x_scroll()
            .border_b_1()
            .border_color(color(Role::Border))
            .bg(color(Role::Surface))
            .child(self.control("新規フォルダー", Command::NewFolder, folder, cx))
            .child(self.control("切り取り", Command::Cut, files, cx))
            .child(self.control("コピー", Command::Copy, files, cx))
            .child(self.control("貼り付け", Command::Paste, folder, cx))
            .child(self.control("名前変更", Command::Rename, one, cx))
            .child(self.control("削除", Command::Delete, files, cx))
            .when(matches!(tab.location, Some(Location::RecycleBin)), |row| {
                row.child(self.control(
                    "復元",
                    Command::Restore,
                    !tab.selected.is_empty() && available,
                    cx,
                ))
                .child(self.control(
                    "ごみ箱を空にする",
                    Command::EmptyRecycleBin,
                    available,
                    cx,
                ))
            })
            .when(
                matches!(tab.location, Some(Location::ThisPc | Location::Network)),
                |row| {
                    row.child(self.control(
                        "ドライブの割り当て",
                        Command::MapNetworkDrive,
                        available,
                        cx,
                    ))
                    .child(self.control(
                        "割り当て解除",
                        Command::DisconnectNetworkDrive,
                        available,
                        cx,
                    ))
                },
            )
            .when(!tab.query.trim().is_empty(), |row| {
                row.child(self.control("ファイルの場所を開く", Command::OpenParent, one, cx))
            })
            .child(menu_button("表示", MenuAction::View, cx))
            .child(menu_button("並べ替え", MenuAction::Sort, cx))
            .child(menu_button("グループ", MenuAction::Group, cx))
            .child(div().flex_1())
            .child(
                icon_button("settings", Icon::Settings, true)
                    .child("設定")
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_settings(window, cx))),
            )
    }

    fn editor_row(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .bg(color(Role::Panel))
            .child(if matches!(self.editor, Some(NameEdit::Rename(_))) {
                "新しい名前"
            } else {
                "フォルダー名"
            })
            .child(div().w(px(280.)).child(self.name.clone()))
            .child(button("accept-name", "確定", true).on_click(cx.listener(
                |this, _, window, cx| {
                    let name = this.name.clone();
                    this.name_event(&name, &InputEvent::Commit, window, cx);
                },
            )))
            .child(button("revert-name", "取消", true).on_click(cx.listener(
                |this, _, window, cx| {
                    let name = this.name.clone();
                    this.name_event(&name, &InputEvent::Revert, window, cx);
                },
            )))
    }

    fn column_header(&self, view: &ViewPrefs, cx: &Context<Self>) -> Div {
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(31.))
            .pl_2()
            .bg(color(Role::Panel))
            .border_b_1()
            .border_color(color(Role::Border))
            .text_color(color(Role::Muted))
            .children(
                view.columns
                    .iter()
                    .filter(|column| column.visible)
                    .map(|column| {
                        let kind = column.column;
                        let label = column_label(kind);
                        button_frame(("column", kind as usize), true)
                            .flex()
                            .items_center()
                            .gap_1()
                            .w(px(f32::from(column.width)))
                            .flex_shrink_0()
                            .rounded_none()
                            .border_r_1()
                            .border_color(color(Role::Border))
                            .child(div().min_w_0().truncate().child(label))
                            .when(kind == view.sort, |button| {
                                let direction = if view.descending {
                                    Icon::ArrowDown
                                } else {
                                    Icon::ArrowUp
                                };
                                button.child(icon(direction, px(14.), color(Role::Muted)))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.column_sort(kind, cx)))
                            .on_drag(ColumnDrag(kind), move |_, _, _, app| {
                                app.new(|_| DragLabel(label.into()))
                            })
                            .on_drop(cx.listener(move |this, drag: &ColumnDrag, _, cx| {
                                let from = drag.0;
                                this.apply_view(
                                    |view| {
                                        let i = view
                                            .columns
                                            .iter()
                                            .position(|column| column.column == from);
                                        let j = view
                                            .columns
                                            .iter()
                                            .position(|column| column.column == kind);
                                        if let (Some(i), Some(j)) = (i, j) {
                                            view.columns.swap(i, j);
                                        }
                                    },
                                    cx,
                                );
                            }))
                    }),
            )
    }

    fn file_item(
        &mut self,
        index: usize,
        view: &ViewPrefs,
        metrics: Metrics,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tab = self.current();
        let Some(item) = tab.displayed().get(index) else {
            return div().into_any_element();
        };
        let id = item.id();
        let directory = item.directory();
        let path = item.path().map(Path::to_owned);
        let allow_drag =
            tab.pending.is_none() && !matches!(tab.location, Some(Location::RecycleBin));
        let can_drop = directory && path.is_some();
        let selected = tab.selected.contains(&id) && tab.pending.is_none();
        let (show_extensions, checkboxes) = {
            let prefs = self.settings.0.0.borrow();
            (prefs.show_extensions, prefs.checkboxes)
        };
        let label = item_name(item, show_extensions);
        let modified = item.modified();
        let created = item.created();
        let size = item.size();
        let kind = item_kind(item);
        let location = item
            .original()
            .map(|path| path.display().to_string())
            .or_else(|| {
                path.as_deref()
                    .and_then(Path::parent)
                    .map(|parent| parent.display().to_string())
            });
        let thumbnail = metrics.image >= 48 && !directory;
        let asset = self.asset(
            id.asset(),
            metrics.image,
            thumbnail,
            if thumbnail { modified } else { None },
        );
        let icon = visual_icon(
            if directory {
                Icon::Folder
            } else {
                Icon::Description
            },
            asset,
            metrics.image,
            if selected {
                Role::SelectionText
            } else {
                Role::Accent
            },
        );
        let mut card = div()
            .id(("file", index))
            .flex()
            .h(px(metrics.height))
            .min_w_0()
            .overflow_hidden()
            .cursor_pointer()
            .bg(color(if selected {
                Role::Selected
            } else {
                Role::Surface
            }))
            .text_color(color(if selected {
                Role::SelectionText
            } else {
                Role::Ink
            }))
            .hover(move |style| {
                style.bg(color(if selected {
                    Role::Selected
                } else {
                    Role::Hover
                }))
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if this.current().pending.is_some() {
                    return;
                }
                window.focus(&this.list_focus);
                let modifiers = event.modifiers();
                this.select_row(index, modifiers.shift, modifiers.control, cx);
                if !modifiers.shift
                    && !modifiers.control
                    && (event.click_count() == 2 || this.settings.0.0.borrow().single_click)
                {
                    this.open_entry(index, window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.context_menu(Some(index), Some(event.position), window, cx);
                }),
            );
        if allow_drag && let Some(path) = path.clone() {
            let copy = path.clone();
            let entity = cx.entity();
            let drag_label = label.clone();
            card = card.on_drag(FileDrag(OnceCell::new()), move |drag, _, window, app| {
                let paths = drag.0.get_or_init(|| {
                    if selected {
                        entity.read(app).current().selected_paths()
                    } else {
                        vec![path.clone()]
                    }
                });
                if window.modifiers().alt {
                    let entity = entity.clone();
                    let paths = paths.clone();
                    window.defer(app, move |window, app| {
                        entity.update(app, |this, cx| this.native_drag(paths, window, cx));
                    });
                }
                app.new(|_| DragLabel(drag_label.clone()))
            });
            if can_drop {
                card = card
                    .on_drop(cx.listener(move |this, dropped: &FileDrag, window, cx| {
                        cx.stop_propagation();
                        this.drop_paths(
                            dropped.paths(),
                            Some(copy.clone()),
                            window.modifiers().shift,
                            window,
                            cx,
                        );
                    }))
                    .on_drop(
                        cx.listener(move |this, dropped: &ExternalPaths, window, cx| {
                            cx.stop_propagation();
                            this.drop_paths(
                                dropped.paths().to_vec(),
                                path_for_item(this, index),
                                false,
                                window,
                                cx,
                            );
                        }),
                    );
            }
        }
        match view.layout {
            Layout::Details => {
                let mut icon = Some(icon);
                let secondary = color(if selected {
                    Role::SelectionText
                } else {
                    Role::Muted
                });
                card = card.w_full().pl_2().items_center().children(
                    view.columns
                        .iter()
                        .filter(|column| column.visible)
                        .map(|column| {
                            let cell = div()
                                .w(px(f32::from(column.width)))
                                .flex_shrink_0()
                                .px_2()
                                .truncate();
                            match column.column {
                                Column::Name => cell
                                    .flex()
                                    .gap_2()
                                    .items_center()
                                    .when(checkboxes, |cell| {
                                        cell.child(selection_checkbox(index, selected, cx))
                                    })
                                    .children(icon.take())
                                    .child(div().min_w_0().truncate().child(label.clone())),
                                Column::Kind => cell.text_color(secondary).child(kind.clone()),
                                Column::Modified => {
                                    cell.text_color(secondary).child(format_date(modified))
                                }
                                Column::Created => {
                                    cell.text_color(secondary).child(format_date(created))
                                }
                                Column::Size => cell.text_color(secondary).child(format_size(size)),
                            }
                        }),
                );
            }
            Layout::Tiles | Layout::Content => {
                let secondary = color(if selected {
                    Role::SelectionText
                } else {
                    Role::Muted
                });
                card = card
                    .w(px(metrics.width))
                    .items_center()
                    .px_2()
                    .gap_3()
                    .when(checkboxes, |cell| {
                        cell.child(selection_checkbox(index, selected, cx))
                    })
                    .child(icon)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().truncate().child(label))
                            .child(div().text_xs().text_color(secondary).truncate().child(
                                if view.layout == Layout::Content {
                                    location.unwrap_or(kind)
                                } else {
                                    kind
                                },
                            ))
                            .when(view.layout == Layout::Content, |row| {
                                row.child(div().text_xs().text_color(secondary).child(format!(
                                    "{}   {}",
                                    format_date(modified),
                                    format_size(size)
                                )))
                            }),
                    );
            }
            Layout::List => {
                card = card
                    .w(px(metrics.width))
                    .items_center()
                    .px_2()
                    .gap_2()
                    .when(checkboxes, |cell| {
                        cell.child(selection_checkbox(index, selected, cx))
                    })
                    .child(icon)
                    .child(div().min_w_0().truncate().child(label))
            }
            _ => {
                card = card
                    .w(px(metrics.width))
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .px_2()
                    .relative()
                    .when(checkboxes, |cell| {
                        cell.child(
                            div()
                                .absolute()
                                .top_1()
                                .left_1()
                                .child(selection_checkbox(index, selected, cx)),
                        )
                    })
                    .child(icon)
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_center()
                            .truncate()
                            .child(label),
                    )
            }
        }
        card.into_any_element()
    }

    fn files(&self, prefs: ViewPrefs, metrics: Metrics, cx: &Context<Self>) -> impl IntoElement {
        let tab = self.current();
        let empty = tab.displayed().is_empty();
        let pending = tab.pending.is_some();
        let message = if pending {
            "読み込み中…"
        } else if tab.search_started.is_some() {
            "検索中…"
        } else if !tab.query.trim().is_empty() {
            "該当する項目がない"
        } else {
            "項目がない"
        };
        let details = prefs.layout == Layout::Details;
        let vertical = (!empty).then(|| tab.scroll.0.borrow().base_handle.clone());
        let horizontal = details.then(|| tab.horizontal_scroll.clone());
        let wheel = tab.scroll_wheel.clone();
        let wheel_vertical = vertical.clone();
        let wheel_horizontal = horizontal.clone();
        let view = cx.entity_id();
        let content =
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .when(details, |region| {
                    let width = prefs
                        .columns
                        .iter()
                        .filter(|column| column.visible)
                        .map(|column| f32::from(column.width))
                        .sum::<f32>()
                        + 8.;
                    region
                        .min_w(px(width))
                        .child(self.column_header(&prefs, cx))
                })
                .when(empty, |region| {
                    region.child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(color(Role::Muted))
                            .child(message),
                    )
                })
                .when(!empty, |region| {
                    region.child(file_list(
                        tab.id,
                        self.assets.projection.len(tab.displayed().len()),
                        tab.scroll.clone(),
                        cx.processor(move |this, range: Range<usize>, _, cx| {
                            let count = this.current().displayed().len();
                            range
                                .map(|row| match this.assets.projection.row(row, count) {
                                    DisplayRow::Group(label, group_count) => {
                                        let collapsed = this.collapsed.contains(&label);
                                        icon_button(
                                            ("group", row),
                                            if collapsed {
                                                Icon::ChevronRight
                                            } else {
                                                Icon::ExpandMore
                                            },
                                            true,
                                        )
                                        .child(format!("{label}  ({group_count})"))
                                        .flex()
                                        .items_center()
                                        .h(px(metrics.height))
                                        .w_full()
                                        .px_3()
                                        .rounded_none()
                                        .bg(color(Role::Panel))
                                        .text_color(color(Role::Accent))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.use_group(&label, cx)
                                        }))
                                        .into_any_element()
                                    }
                                    DisplayRow::Items(items) => div()
                                        .flex()
                                        .h(px(metrics.height))
                                        .w_full()
                                        .overflow_hidden()
                                        .children(
                                            this.assets.projection.indices(items).into_iter().map(
                                                |index| this.file_item(index, &prefs, metrics, cx),
                                            ),
                                        )
                                        .into_any_element(),
                                })
                                .collect()
                        }),
                    ))
                });
        div()
            .id(("files-region", tab.id))
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .flex()
            .flex_col()
            .bg(color(Role::Surface))
            .key_context("AltoveRows")
            .track_focus(&self.list_focus)
            .on_scroll_wheel(move |event, window, app| {
                wheel.handle(
                    event,
                    wheel_vertical.clone(),
                    wheel_horizontal.clone(),
                    view,
                    window,
                    app,
                );
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.context_menu(None, Some(event.position), window, cx);
                }),
            )
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.drop_paths(paths.paths().to_vec(), None, false, window, cx);
            }))
            .on_drop(cx.listener(|this, paths: &FileDrag, window, cx| {
                this.drop_paths(paths.paths(), None, window.modifiers().shift, window, cx);
            }))
            .child(
                div()
                    .id("files-viewport")
                    .w_full()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .when_some(horizontal.clone(), |region, handle| {
                        region.track_scroll(&handle)
                    })
                    .child(content),
            )
            .child(super::scrolling::scrollbars(vertical, horizontal))
    }

    fn info_panes(
        &self,
        details: bool,
        preview: bool,
        pane_width: f32,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let title = self
            .current()
            .selected_entry()
            .map(|item| item.name().to_string_lossy().into_owned());
        let mut pane = div()
            .w(px(pane_width))
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .p_3()
            .gap_3()
            .border_l_1()
            .border_color(color(Role::Border))
            .bg(color(Role::Panel));
        pane = pane.child(
            div()
                .flex_shrink_0()
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(title.unwrap_or_else(|| "項目を選択".into())),
        );
        if details {
            let detail = match &self.panes.details {
                Some(Ok(item)) => div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(info_row("種類", item.type_name.clone().unwrap_or_default()))
                    .child(info_row("サイズ", format_size(item.size)))
                    .child(info_row("更新日時", format_date(item.modified)))
                    .child(info_row("作成日時", format_date(item.created)))
                    .child(info_row("場所", item.location.display().to_string()))
                    .when(item.readonly || item.hidden, |rows| {
                        rows.child(info_row(
                            "属性",
                            format!(
                                "{}{}",
                                if item.readonly {
                                    "読み取り専用 "
                                } else {
                                    ""
                                },
                                if item.hidden { "隠し" } else { "" }
                            ),
                        ))
                    }),
                Some(Err(err)) => div()
                    .text_xs()
                    .text_color(color(Role::Muted))
                    .child(err.clone()),
                None if self.panes.details_token.is_some() => div()
                    .text_xs()
                    .text_color(color(Role::Muted))
                    .child("詳細を読み込み中…"),
                None => self.current().selected_entry().map_or_else(div, |item| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(info_row("種類", item_kind(item)))
                        .when(item.size().is_some(), |detail| {
                            detail.child(info_row("サイズ", format_size(item.size())))
                        })
                        .when(item.modified().is_some(), |detail| {
                            detail.child(info_row("日時", format_date(item.modified())))
                        })
                        .when_some(item.original(), |detail, original| {
                            detail.child(info_row("元の場所", original.display().to_string()))
                        })
                }),
            };
            pane = pane.child(detail);
        }
        if preview {
            let scroll = div()
                .id("preview-content")
                .overflow_y_scroll()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .bg(color(Role::Surface))
                .rounded_md();
            pane = pane.child(match &self.panes.preview {
                Some(Ok(PreviewDisplay::Text(text))) => scroll
                    .p_2()
                    .text_xs()
                    .font_family("Consolas")
                    .whitespace_normal()
                    .child(text.clone()),
                Some(Ok(PreviewDisplay::Image(image))) => scroll.child(
                    img(image.clone())
                        .object_fit(ObjectFit::Contain)
                        .size_full(),
                ),
                Some(Ok(PreviewDisplay::Pdf { image, pages })) => {
                    let page = self.panes.page;
                    let pages = *pages;
                    scroll
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px_1()
                                .child(icon_button("pdf-prev", Icon::ArrowLeft, page > 0).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        if page > 0
                                            && let Some((path, _, _)) = &this.panes.key
                                        {
                                            this.preview_page(path.clone(), page - 1);
                                            cx.notify();
                                        }
                                    }),
                                ))
                                .child(format!("{} / {pages}", page + 1))
                                .child(
                                    icon_button("pdf-next", Icon::ArrowRight, page + 1 < pages)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if page + 1 < pages
                                                && let Some((path, _, _)) = &this.panes.key
                                            {
                                                this.preview_page(path.clone(), page + 1);
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                        .child(
                            img(image.clone())
                                .object_fit(ObjectFit::Contain)
                                .size_full()
                                .min_h_0()
                                .flex_1(),
                        )
                }
                Some(Err(err)) => scroll
                    .p_2()
                    .text_xs()
                    .text_color(color(Role::Muted))
                    .child(err.clone()),
                None => scroll.p_2().text_xs().text_color(color(Role::Muted)).child(
                    if self.panes.preview_token.is_some() {
                        "プレビューを読み込み中…"
                    } else {
                        "プレビュー"
                    },
                ),
            });
        }
        pane
    }
}

impl Render for Explorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        theme::update(window, self.settings.0.0.borrow().theme);
        self.sync_caption(window);
        self.reset_selection_panes(cx);
        for image in self.assets.retired_previews.drain(..) {
            let _ = window.drop_image(image);
        }
        let (sidebar, details, preview) = {
            let prefs = self.settings.0.0.borrow();
            (prefs.sidebar, prefs.details, prefs.preview)
        };
        let width = f32::from(window.viewport_size().width);
        let pane_width = PANE_WIDTH.min(width * 0.28);
        let main_width = width
            - if sidebar { SIDEBAR_WIDTH } else { 0. }
            - if details || preview { pane_width } else { 0. };
        let prefs = self.view(self.current());
        let metrics = Metrics::new(&prefs, main_width);
        let tab = &self.tabs[self.active];
        self.assets.projection.update(
            tab.displayed(),
            prefs.group,
            metrics.columns,
            (tab.id, tab.generation, tab.query_generation),
            &self.collapsed,
        );
        let status = if let Some(pending) = &tab.pending {
            format!("読み込み中 · {}", pending.location.address())
        } else if tab.search_started.is_some() {
            "検索中…".into()
        } else if let Some(warning) = &tab.warning {
            warning.clone()
        } else {
            format!(
                "{} 件 · {} 件選択",
                tab.displayed().len(),
                tab.selected.len()
            )
        };
        div()
            .id("explorer")
            .key_context("Altove")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(color(Role::Panel))
            .text_color(color(Role::Ink))
            .text_sm()
            .on_action(cx.listener(|this, shortcut: &Shortcut, window, cx| {
                this.dispatch(shortcut.0, window, cx)
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.drop_tab_across_windows(window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.drop_tab_across_windows(window, cx);
                }),
            )
            .child(self.tab_row(window, cx))
            .child(self.address_bar(cx))
            .child(self.command_bar(cx))
            .when(self.editor.is_some(), |root| {
                root.child(self.editor_row(cx))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(sidebar, |main| main.child(self.sidebar(cx)))
                    .child(self.files(prefs, metrics, cx))
                    .when(details || preview, |main| {
                        main.child(self.info_panes(details, preview, pane_width, cx))
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .h(px(31.))
                    .gap_4()
                    .px_3()
                    .text_xs()
                    .text_color(color(Role::Muted))
                    .border_t_1()
                    .border_color(color(Role::Border))
                    .child(div().flex_1().min_w_0().truncate().child(status))
                    .when_some(self.status.clone(), |row, status| {
                        row.child(div().max_w(px(520.)).truncate().child(status))
                    }),
            )
            .when(self.popup.is_some(), |root| {
                root.child(self.render_popup(cx))
            })
            .when(self.modal_settings, |root| {
                root.child(self.settings_panel(TAB_ROW_HEIGHT, cx))
            })
    }
}

#[derive(Clone, Copy)]
struct Metrics {
    width: f32,
    height: f32,
    image: u32,
    columns: usize,
}

impl Metrics {
    fn new(view: &ViewPrefs, width: f32) -> Self {
        let (item_width, height, image, grid) = match view.layout {
            Layout::Details => (width, if view.compact { 24. } else { 31. }, 18, false),
            Layout::List => (205., if view.compact { 24. } else { 32. }, 18, true),
            Layout::IconsSmall => (92., 55., 20, true),
            Layout::IconsMedium => (110., 83., 40, true),
            Layout::IconsLarge => (154., 133., 84, true),
            Layout::IconsExtraLarge => (207., 189., 140, true),
            Layout::Tiles => (230., 68., 42, true),
            Layout::Content => (width, 76., 40, false),
        };
        Self {
            width: item_width.min(width).max(48.),
            height,
            image,
            columns: if grid {
                (width / item_width).max(1.) as usize
            } else {
                1
            },
        }
    }
}

pub(super) fn file_list(
    view: u64,
    rows: usize,
    scroll: UniformListScrollHandle,
    render_rows: impl Fn(Range<usize>, &mut Window, &mut App) -> Vec<AnyElement> + 'static,
) -> UniformList {
    uniform_list(("files", view), rows, render_rows)
        .track_scroll(scroll)
        .flex_1()
        .min_h_0()
        .overflow_hidden()
}

fn path_for_item(this: &Explorer, index: usize) -> Option<PathBuf> {
    this.current()
        .displayed()
        .get(index)?
        .path()
        .map(Path::to_owned)
}

fn button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    enabled: bool,
) -> Stateful<Div> {
    button_frame(id, enabled).child(label.into())
}

fn button_frame(id: impl Into<gpui::ElementId>, enabled: bool) -> Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .text_color(color(if enabled { Role::Ink } else { Role::Muted }))
        .when(enabled, |style| {
            style
                .cursor_pointer()
                .hover(|style| style.bg(color(Role::Hover)))
        })
}

fn icon_button(id: impl Into<gpui::ElementId>, symbol: Icon, enabled: bool) -> Stateful<Div> {
    button_frame(id, enabled)
        .flex()
        .items_center()
        .gap_1()
        .child(icon(
            symbol,
            px(16.),
            color(if enabled { Role::Ink } else { Role::Muted }),
        ))
}

fn menu_button(label: &'static str, menu: MenuAction, cx: &Context<Explorer>) -> Stateful<Div> {
    button(label, label, true)
        .flex()
        .items_center()
        .gap_1()
        .child(icon(Icon::ExpandMore, px(14.), color(Role::Ink)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                window.focus(&this.list_focus);
                this.options_menu(menu, event.position, cx);
            }),
        )
}

fn nav_row(
    id: impl Into<gpui::ElementId>,
    label: String,
    fallback: Icon,
    image: Option<Arc<RenderImage>>,
    selected: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .h(px(32.))
        .flex_shrink_0()
        .rounded_md()
        .cursor_pointer()
        .bg(color(if selected {
            Role::Selected
        } else {
            Role::Panel
        }))
        .text_color(color(if selected {
            Role::SelectionText
        } else {
            Role::Ink
        }))
        .hover(move |row| {
            row.bg(color(if selected {
                Role::Selected
            } else {
                Role::Hover
            }))
        })
        .child(visual_icon(
            fallback,
            image,
            20,
            if selected {
                Role::SelectionText
            } else {
                Role::Accent
            },
        ))
        .child(div().min_w_0().truncate().child(label))
}

fn selection_checkbox(index: usize, selected: bool, cx: &Context<Explorer>) -> Stateful<Div> {
    div()
        .id(("row-select", index))
        .size(px(16.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(color(Role::Accent))
        .bg(color(if selected {
            Role::Selected
        } else {
            Role::Surface
        }))
        .when(selected, |check| {
            check.child(icon(Icon::Check, px(12.), color(Role::SelectionText)))
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if this.current().pending.is_none() {
                    window.focus(&this.list_focus);
                    this.select_row(index, false, true, cx);
                }
            }),
        )
        .on_click(|_, _, app| app.stop_propagation())
}

fn visual_icon(
    fallback: Icon,
    image: Option<Arc<RenderImage>>,
    size: u32,
    tint: Role,
) -> AnyElement {
    let side = px(size as f32);
    if let Some(image) = image {
        img(image)
            .object_fit(ObjectFit::Contain)
            .w(side)
            .h(side)
            .flex_shrink_0()
            .into_any_element()
    } else {
        div()
            .w(side)
            .h(side)
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(icon(
                fallback,
                px((size as f32 * 0.78).clamp(13., 54.)),
                color(tint),
            ))
            .into_any_element()
    }
}

fn info_row(label: &'static str, value: String) -> Div {
    div()
        .flex()
        .gap_2()
        .text_xs()
        .child(
            div()
                .w(px(70.))
                .flex_shrink_0()
                .text_color(color(Role::Muted))
                .child(label),
        )
        .child(div().flex_1().min_w_0().truncate().child(value))
}

fn item_name(item: Item<'_>, show_extensions: bool) -> String {
    let name = item.name();
    if show_extensions || item.directory() {
        name.to_string_lossy().into_owned()
    } else {
        Path::new(name)
            .file_stem()
            .unwrap_or(name)
            .to_string_lossy()
            .into_owned()
    }
}

fn item_kind(item: Item<'_>) -> String {
    if item.directory() {
        return "フォルダー".into();
    }
    Path::new(item.name())
        .extension()
        .filter(|ext| !ext.is_empty())
        .map_or_else(
            || "ファイル".into(),
            |ext| format!("{} ファイル", ext.to_string_lossy().to_uppercase()),
        )
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn format_size(size: Option<u64>) -> String {
    let Some(size) = size else {
        return String::new();
    };
    if size < 1024 {
        return format!("{size} B");
    }
    let mut value = size as f64 / 1024.;
    for suffix in ["KB", "MB", "GB", "TB", "PB"] {
        if value < 1024. || suffix == "PB" {
            return format!("{value:.1} {suffix}");
        }
        value /= 1024.;
    }
    String::new()
}

fn format_date(time: Option<SystemTime>) -> String {
    use std::time::UNIX_EPOCH;
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    const UNIX_START: u64 = 116_444_736_000_000_000;
    let Some(time) = time else {
        return String::new();
    };
    let ticks = |duration: std::time::Duration| u64::try_from(duration.as_nanos() / 100).ok();
    let encoded = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => ticks(duration).and_then(|delta| UNIX_START.checked_add(delta)),
        Err(error) => ticks(error.duration()).and_then(|delta| UNIX_START.checked_sub(delta)),
    };
    let Some(encoded) = encoded else {
        return String::new();
    };
    let filetime = FILETIME {
        dwLowDateTime: encoded as u32,
        dwHighDateTime: (encoded >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    if unsafe {
        FileTimeToSystemTime(&filetime, &mut utc)
            .and_then(|()| SystemTimeToTzSpecificLocalTime(None, &utc, &mut local))
    }
    .is_err()
    {
        return String::new();
    }
    format!(
        "{:04}/{:02}/{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}

fn group_label(item: Item<'_>, group: GroupBy) -> String {
    match group {
        GroupBy::Name => item
            .name()
            .to_string_lossy()
            .chars()
            .next()
            .map_or_else(|| "その他".into(), |first| first.to_uppercase().collect()),
        GroupBy::Kind => item_kind(item),
        GroupBy::Modified | GroupBy::Created => {
            let time = if group == GroupBy::Modified {
                item.modified()
            } else {
                item.created()
            };
            let date = format_date(time);
            date.get(..7)
                .map_or_else(|| "日時なし".into(), str::to_owned)
        }
        GroupBy::Size => match item.size() {
            None => "サイズなし",
            Some(0) => "0 B",
            Some(1..=1_048_575) => "1 MB 未満",
            Some(1_048_576..=1_073_741_823) => "1 MB ～ 1 GB",
            Some(_) => "1 GB 以上",
        }
        .into(),
        GroupBy::None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui::{Overflow, Styled, UniformListScrollHandle};

    use crate::prefs::GroupBy;
    use crate::presentation::ShellRow;

    use super::{Items, Projection, file_list};

    #[test]
    fn file_list_leaves_wheel_handling_to_the_files_region() {
        let mut list = file_list(1, 3, UniformListScrollHandle::new(), |_, _, _| Vec::new());
        assert_eq!(list.style().overflow.y, Some(Overflow::Hidden));
        assert_eq!(list.style().overflow.x, Some(Overflow::Hidden));
    }

    #[test]
    fn grouped_grid_navigation_uses_visible_order_and_skips_collapsed_items() {
        let items =
            ["Zulu", "apple", "apricot", "berry", "aardvark", "beige"].map(|name| ShellRow {
                pidl: Vec::new(),
                path: None,
                name: name.into(),
                directory: false,
                size: None,
                modified: None,
                original: None,
            });
        let mut rows = Projection::default();
        rows.update(
            Items::Shell(&items),
            GroupBy::Name,
            2,
            (1, 1, 0),
            &HashSet::from(["B".into()]),
        );
        assert_eq!(rows.visible, [1, 2, 4, 0]);
        assert_eq!(rows.navigation(None, false), Some(1));
        assert_eq!(rows.navigation(None, true), Some(0));
        assert_eq!(rows.navigation(Some(2), false), Some(4));
        assert_eq!(rows.navigation(Some(4), false), Some(0));
        assert_eq!(rows.navigation(Some(0), true), Some(4));
        assert_eq!(rows.position(3), None);
    }
}
