use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, ClickEvent, Context, Div, DragMoveEvent,
    ExternalPaths, FontWeight, MouseButton, MouseDownEvent, NavigationDirection, ObjectFit, Pixels,
    Render, RenderImage, Rgba, SharedString, Stateful, TextRun, UniformList,
    UniformListScrollHandle, Window, WindowControlArea, canvas, deferred, div, fill, img, point,
    prelude::*, px, relative, size, uniform_list,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::input::InputEvent;
use crate::native_menu::MenuAction;
use crate::prefs::{Appearance, Column, DisplayMode, GroupBy, Layout, ViewPrefs};
use crate::presentation::{AssetTarget, Event, IconImage, ItemDetails, Preview, Request};
use crate::search::Coverage;
use crate::theme::{self, Role, color};

use super::columns::{CELL_PADDING, HEADER_BORDER};
use super::controls::{MenuAnchor, column_label};
use super::icons::{Icon, action_icon, icon};
use super::layout::{
    FittedText, LabelTooltip, NESTED_SEARCH, Splitter, TOOLBAR_COMMANDS, TOOLBAR_EXTRA, TextFit,
    font_family, measure_text,
};
use super::loading::{Kind as LoadingKind, ThumbnailProgress, ThumbnailView, Work};
use super::marquee::FileLayout;
use super::{
    Command, Explorer, Item, Items, Location, NameEdit, Shortcut, TabDrag, action_style,
    model::ItemId, should_start_native_drag, window_chrome,
};

const ASSET_LIMIT: usize = 16 * 1024 * 1024;
pub(super) const TAB_ROW_HEIGHT: Pixels = px(45.);
const TAB_HEIGHT: Pixels = px(36.);
const CAPTION_BUTTON_WIDTH: f32 = 46.;
const CAPTION_BUTTONS_WIDTH: Pixels = px(CAPTION_BUTTON_WIDTH * 3.);
const SEARCH_WIDTH: f32 = 174.;
const SEARCH_BUTTON_WIDTH: f32 = 28.;
const COMMAND_MENUS: [(&str, MenuAction); 3] = [
    ("view", MenuAction::View),
    ("sort", MenuAction::Sort),
    ("group", MenuAction::Group),
];
const RIGHT_COMMANDS: [Command; 3] = [
    Command::ToggleDetailsPane,
    Command::TogglePreviewPane,
    Command::Settings,
];

type ToolbarItem = (&'static str, &'static str, Icon);

fn toolbar_item(command: Command) -> ToolbarItem {
    let &(_, key, label, icon) = TOOLBAR_COMMANDS
        .iter()
        .find(|item| item.0 == command)
        .expect("toolbar command");
    (key, label, icon)
}

fn toolbar_extra(key: &str) -> ToolbarItem {
    *TOOLBAR_EXTRA
        .iter()
        .find(|item| item.0 == key)
        .expect("toolbar item")
}

fn measure_bar(
    items: impl IntoIterator<Item = (ToolbarItem, f32)>,
    appearance: &Appearance,
    window: &Window,
) -> (TextFit, usize) {
    let mut fit = TextFit {
        text: 0.,
        fixed: 0.,
        spacing: (16., 4.),
    };
    let mut count = 0;
    for ((key, label, _), indicator) in items {
        let mode = appearance.item_mode(&format!("toolbar:{key}"));
        if mode == DisplayMode::Hidden {
            continue;
        }
        let slots =
            usize::from(mode.icons()) + usize::from(mode.label()) + usize::from(indicator > 0.);
        let gaps = slots.saturating_sub(1) as f32;
        if mode.label() {
            fit.text += measure_text(window, label, appearance);
        }
        fit.fixed += 16. * f32::from(u8::from(mode.icons())) + indicator;
        fit.spacing.0 += 16. + gaps * 4.;
        fit.spacing.1 += 4. + gaps;
        count += 1;
    }
    (fit, count)
}

fn wheel_layout(layout: Layout, up: bool) -> Layout {
    use Layout::*;
    match (layout, up) {
        (Content | Tiles, false) => Content,
        (Content, true) | (Details, false) => Tiles,
        (Tiles, true) | (List, false) => Details,
        (Details, true) | (IconsSmall, false) => List,
        (List, true) | (IconsMedium, false) => IconsSmall,
        (IconsSmall, true) | (IconsLarge, false) => IconsMedium,
        (IconsMedium, true) | (IconsExtraLarge, false) => IconsLarge,
        (IconsLarge | IconsExtraLarge, true) => IconsExtraLarge,
    }
}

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
    pending: HashMap<AssetKey, (u64, Instant)>,
    order: VecDeque<AssetKey>,
    bytes: usize,
    pub(super) projection: Projection,
    retired_images: Vec<Arc<RenderImage>>,
}

impl AssetCache {
    pub(super) fn retire_images(&mut self, images: impl IntoIterator<Item = Arc<RenderImage>>) {
        self.retired_images.extend(images);
    }

    fn load(&mut self, token: u64, result: Result<IconImage, String>, window: &mut Window) -> bool {
        let Some(key) = self
            .pending
            .iter()
            .find_map(|(key, (pending, _))| (*pending == token).then(|| key.clone()))
        else {
            return false;
        };
        self.pending.remove(&key);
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

struct VisibleThumbnails {
    explorer: gpui::WeakEntity<Explorer>,
    viewport: ThumbnailView,
}

impl gpui::UniformListDecoration for VisibleThumbnails {
    fn compute(
        &self,
        rows: Range<usize>,
        _: gpui::Bounds<Pixels>,
        _: gpui::Point<Pixels>,
        _: Pixels,
        _: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        if let Ok(Some((indicator, progress))) = self.explorer.read_with(cx, |this, _| {
            (this.assets.projection.revision() == self.viewport.projection).then(|| {
                (
                    this.loading_progress.clone(),
                    this.visible_thumbnail_progress(rows, self.viewport.size),
                )
            })
        }) {
            let changed = indicator.update(cx, |indicator, _| {
                indicator.update_thumbnails(self.viewport, progress)
            });
            if changed {
                let id = indicator.entity_id();
                // The status row is already laid out when the list reveals its visible range.
                window.on_next_frame(move |_, cx| cx.notify(id));
            }
        }
        div().size_0().into_any_element()
    }
}

#[derive(Default)]
pub(super) struct Panes {
    key: Option<(PathBuf, bool, bool)>,
    details_token: Option<u64>,
    preview_work: Option<PreviewWork>,
    details: Option<Result<ItemDetails, String>>,
    preview: Option<Result<PreviewDisplay, String>>,
    page: u32,
    details_scroll: gpui::ScrollHandle,
    preview_scroll: gpui::ScrollHandle,
    details_wheel: super::scrolling::WheelState,
    preview_wheel: super::scrolling::WheelState,
}

struct PreviewWork {
    token: u64,
    progress: Work,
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

pub(super) struct FileDrag(OnceCell<DraggedPaths>);

struct DraggedPaths {
    source: AnyWindowHandle,
    paths: Vec<PathBuf>,
    folders: Vec<PathBuf>,
}

impl FileDrag {
    fn paths(&self) -> Vec<PathBuf> {
        self.0
            .get()
            .map_or_else(Vec::new, |items| items.paths.clone())
    }

    pub(super) fn folders(&self) -> &[PathBuf] {
        self.0.get().map_or(&[], |items| items.folders.as_slice())
    }
}

struct ColumnDrag {
    column: Column,
    view: u64,
    generation: u64,
    explorer: gpui::EntityId,
}

#[derive(Default)]
pub(super) struct Projection {
    key: Option<(usize, usize, (GroupBy, bool), usize, u64, u64, u64)>,
    collapsed: std::collections::HashSet<String>,
    columns: usize,
    rows: Vec<DisplayRow>,
    inverse: Vec<usize>,
    visible: Vec<usize>,
    positions: Vec<usize>,
    revision: u64,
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
        group_descending: bool,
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
            (group, group_descending),
            columns,
            tab_key.0,
            tab_key.1,
            tab_key.2,
        );
        if self.key == Some(key) && self.collapsed == *collapsed {
            return;
        }
        self.key = Some(key);
        self.revision = self.revision.wrapping_add(1);
        self.collapsed.clone_from(collapsed);
        self.columns = columns;
        self.rows.clear();
        self.inverse.clear();
        self.visible.clear();
        self.positions.clear();
        if group == GroupBy::None {
            return;
        }
        let mut groups: BTreeMap<(u8, String), Vec<usize>> = BTreeMap::new();
        for (index, item) in items.iter().enumerate() {
            groups
                .entry(group_key(item, group))
                .or_default()
                .push(index);
        }
        self.inverse.resize(items.len(), 0);
        self.positions.resize(items.len(), usize::MAX);
        let mut groups = groups.into_iter();
        while let Some(((_, label), indices)) = if group_descending {
            groups.next_back()
        } else {
            groups.next()
        } {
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

    pub(super) fn len(&self, count: usize) -> usize {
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

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn item_slots(&self, row: usize, count: usize) -> Option<Range<usize>> {
        if self.rows.is_empty() {
            let start = row * self.columns;
            return (start < count).then_some(start..(start + self.columns).min(count));
        }
        self.rows.get(row).and_then(row_items).cloned()
    }

    pub(super) fn item_index(&self, slot: usize) -> usize {
        if self.rows.is_empty() {
            slot
        } else {
            self.visible[slot]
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
    fn thumbnail_view(&self, metrics: Metrics) -> Option<ThumbnailView> {
        (metrics.image >= 48 && !self.current().displayed().is_empty()).then(|| ThumbnailView {
            projection: self.assets.projection.revision(),
            size: metrics.image,
        })
    }

    fn visible_thumbnail_progress(
        &self,
        rows: Range<usize>,
        size: u32,
    ) -> Option<ThumbnailProgress> {
        if !self.assets.pending.keys().any(|key| key.thumbnail) {
            return None;
        }
        let items = self.current().displayed();
        let projection = &self.assets.projection;
        let mut processed = 0;
        let mut total = 0;
        let mut started: Option<Instant> = None;
        for item in rows
            .clone()
            .filter_map(|row| projection.item_slots(row, items.len()))
            .flatten()
            .filter_map(|slot| items.get(projection.item_index(slot)))
            .filter(|item| !item.directory())
        {
            total += 1;
            let key = AssetKey {
                target: item.id().asset(),
                size,
                thumbnail: true,
                version: item.modified(),
            };
            if self.assets.images.contains_key(&key) {
                processed += 1;
            } else if let Some((_, queued_at)) = self.assets.pending.get(&key) {
                started = Some(started.map_or(*queued_at, |first| first.min(*queued_at)));
            }
        }
        let mut work = Work::new(LoadingKind::Thumbnails, started?, Some(total));
        work.record(processed);
        Some(ThumbnailProgress { rows, work })
    }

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

    pub(super) fn search_viewport(&self) -> Option<super::SearchViewport> {
        let tab = self.current();
        let projection = &self.assets.projection;
        let address = tab.results.as_ptr() as usize;
        if tab.pending.is_some()
            || !tab.is_searching()
            || !projection
                .key
                .is_some_and(|(ptr, count, _, _, view, _, _)| {
                    ptr == address && count == tab.results.len() && view == tab.id
                })
        {
            return None;
        }
        let scroll = tab.scroll.0.borrow();
        let rows = projection.len(tab.results.len());
        // The unpadded UniformList reports its viewport in `item`, not the row size.
        let height = scroll.last_item_size?.contents.height / rows.max(1) as f32;
        if height <= px(0.) {
            return None;
        }
        let offset = (-scroll.base_handle.offset().y).max(px(0.));
        let row = (f32::from(offset) / f32::from(height)) as usize;
        let visible = projection.item_slots(row, tab.results.len())?;
        Some(super::SearchViewport {
            path: tab
                .results
                .get(projection.item_index(visible.start))?
                .path
                .clone(),
            offset_in_row: offset - height * row,
        })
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
            Event::Preview { token, result }
                if self
                    .panes
                    .preview_work
                    .as_ref()
                    .is_some_and(|work| work.token == token) =>
            {
                self.panes.preview_work = None;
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
            if let Some(work) = self.panes.preview_work.take() {
                self.presentation.cancel(work.token);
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
        if let Some(previous) = self.panes.preview_work.take() {
            self.presentation.cancel(previous.token);
        }
        let token = self.request_id();
        let progress = Work::new(LoadingKind::Preview, Instant::now(), Some(1));
        self.panes.page = page;
        self.retire_preview_image();
        match self
            .presentation
            .try_send(Request::Preview { token, path, page })
        {
            Ok(()) => {
                self.panes.preview_work = Some(PreviewWork { token, progress });
            }
            Err(err) => self.panes.preview = Some(Err(err)),
        }
    }

    fn retire_preview_image(&mut self) {
        if let Some(Ok(PreviewDisplay::Image(image) | PreviewDisplay::Pdf { image, .. })) =
            self.panes.preview.take()
        {
            self.assets.retire_images([image]);
        }
    }

    pub(super) fn asset(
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
        if self.assets.pending.len() < 40 && !self.assets.pending.contains_key(&key) {
            let token = self.request_id();
            let request = Request::Icon {
                token,
                target: key.target.clone(),
                size,
                thumbnail,
            };
            if self.presentation.try_send(request).is_ok() {
                self.assets.pending.insert(key, (token, Instant::now()));
            }
        }
        None
    }

    fn control(
        &self,
        command: Command,
        enabled: bool,
        fit: FittedText,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let red = action_style::for_command(command);
        let state = if enabled {
            match command {
                Command::ToggleNavigationPane => {
                    ButtonState::toggle(self.settings.0.0.borrow().sidebar)
                }
                Command::ToggleDetailsPane => {
                    ButtonState::toggle(self.settings.0.0.borrow().details)
                }
                Command::TogglePreviewPane => {
                    ButtonState::toggle(self.settings.0.0.borrow().preview)
                }
                _ => ButtonState::Off,
            }
        } else {
            ButtonState::Disabled
        };
        self.toolbar_button(toolbar_item(command), state, red, fit)
            .on_click(cx.listener(move |this, _, window, cx| {
                if enabled {
                    this.dispatch(command, window, cx);
                }
            }))
    }

    fn visible_control(
        &self,
        command: Command,
        enabled: bool,
        fit: FittedText,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let (key, _, _) = toolbar_item(command);
        (self.bar_mode(key, fit) != DisplayMode::Hidden)
            .then(|| self.control(command, enabled, fit, cx))
    }

    fn address_commands(&self) -> [(Command, bool); 5] {
        let tab = self.current();
        [
            (Command::Back, tab.position > 0),
            (Command::Forward, tab.position + 1 < tab.history.len()),
            (Command::Parent, tab.path().and_then(Path::parent).is_some()),
            (Command::Refresh, tab.location.is_some()),
            (Command::ChooseFolder, true),
        ]
    }

    fn operation_commands(&self) -> impl Iterator<Item = (Command, bool)> + use<> {
        let tab = self.current();
        let available = self.operation.is_none();
        let folder = tab.folder_for_operation().is_some() && available;
        let files = tab.selected.iter().any(|id| matches!(id, ItemId::File(_)))
            && tab.pending.is_none()
            && available;
        let one = tab.selected.len() == 1 && files;
        let recycle_bin = matches!(tab.location, Some(Location::RecycleBin));
        let network = matches!(tab.location, Some(Location::ThisPc | Location::Network));
        [
            Some((Command::NewFolder, folder)),
            Some((Command::Cut, files)),
            Some((Command::Copy, files)),
            Some((Command::Paste, folder)),
            Some((Command::Rename, one)),
            Some((Command::Delete, files)),
            recycle_bin.then_some((Command::Restore, !tab.selected.is_empty() && available)),
            recycle_bin.then_some((Command::EmptyRecycleBin, available)),
            network.then_some((Command::MapNetworkDrive, available)),
            network.then_some((Command::DisconnectNetworkDrive, available)),
            tab.is_searching().then_some((Command::OpenParent, one)),
        ]
        .into_iter()
        .flatten()
    }

    fn address_fit(&self, appearance: &Appearance, window: &Window) -> FittedText {
        let search = self.current().path().is_some();
        let edit_button = !self.address_edit
            && appearance.item_mode("toolbar:edit-address") != DisplayMode::Hidden;
        let items = self
            .address_commands()
            .map(|(command, _)| (toolbar_item(command), 0.));
        let (mut fit, buttons) = measure_bar(
            items
                .into_iter()
                .chain(search.then_some((NESTED_SEARCH, 0.)))
                .chain(edit_button.then(|| (toolbar_extra("edit-address"), 0.))),
            appearance,
            window,
        );
        // Give the flexible breadcrumb field room to show the current location.
        fit.fixed += 96.;
        let mut gaps = buttons - usize::from(edit_button);
        if search {
            fit.fixed += SEARCH_WIDTH + 3. * SEARCH_BUTTON_WIDTH;
            gaps += 4;
        }
        fit.spacing.0 += gaps as f32 * 2. + f32::from(u8::from(edit_button)) * 4.;
        fit.spacing.1 += f32::from(u8::from(edit_button));
        fit.fit(f32::from(window.viewport_size().width), appearance)
    }

    fn command_fit(&self, appearance: &Appearance, window: &Window) -> FittedText {
        let commands = self
            .operation_commands()
            .map(|(command, _)| command)
            .chain(RIGHT_COMMANDS)
            .chain([Command::ToggleNavigationPane]);
        let (mut fit, buttons) = measure_bar(
            commands
                .map(|command| (toolbar_item(command), 0.))
                .chain(COMMAND_MENUS.map(|(key, _)| (toolbar_extra(key), 14.))),
            appearance,
            window,
        );
        fit.spacing.0 += buttons as f32 * 2.;
        if appearance.item_mode("toolbar:navigation-pane") != DisplayMode::Hidden {
            fit.fixed += 1.;
            fit.spacing.0 += 10.;
            fit.spacing.1 += 4.;
        }
        fit.fit(f32::from(window.viewport_size().width), appearance)
    }

    fn tab_row(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let owner = window.window_handle();
        let native_chrome = window_chrome::is_installed(window);
        let multiple_tabs = self.tabs.len() > 1;
        let sole_tab = (!multiple_tabs && !self.modal_settings).then(|| self.current().id);
        let sole_tab_pinnable =
            sole_tab.is_some() && self.current().folder_for_operation().is_some();
        let tabs = div()
            .when(native_chrome, |row| {
                let scroll = self.tab_strip.clone();
                let tab_count = self.tabs.len();
                row.on_children_prepainted(move |bounds, window, _| {
                    window_chrome::tab_controls(
                        &bounds,
                        &scroll,
                        tab_count,
                        sole_tab,
                        sole_tab_pinnable,
                        window,
                    );
                })
            })
            .flex()
            .flex_1()
            .relative()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(
                div()
                    .id("tabs")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_strip)
                    .on_drop(cx.listener(|this, drag: &TabDrag, window, cx| {
                        let target = this.tab_insertion(window.mouse_position());
                        this.receive_tab(*drag, target, window, cx);
                    }))
                    .children(self.tabs.iter().enumerate().map(|(index, tab)| {
                        let id = tab.id;
                        let active = index == self.active;
                        let pinnable = tab.folder_for_operation().is_some();
                        let label = tab.destination().map_or_else(
                            || "タブ".into(),
                            |where_| where_.label().to_string_lossy().into_owned(),
                        );
                        let drag_label = label.clone();
                        div()
                            .when(sole_tab == Some(id) && native_chrome, |tab| {
                                tab.on_children_prepainted(window_chrome::sole_tab_control)
                            })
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
                                MouseButton::Middle,
                                cx.listener(move |this, _, window, cx| {
                                    if let Some(index) = this.find_tab(id) {
                                        this.close_tab(index, window, cx);
                                    }
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    this.tab_menu(id, event.position, cx)
                                }),
                            )
                            .when(multiple_tabs, |tab| {
                                tab.on_drag(
                                    TabDrag {
                                        window: owner,
                                        tab: id,
                                        pinnable,
                                    },
                                    move |drag, _, _, app| {
                                        super::tab_drop::remember_tab_drag(*drag, app);
                                        app.new(|_| DragLabel(drag_label.clone()))
                                    },
                                )
                            })
                            .on_drop(cx.listener(move |this, drag: &TabDrag, window, cx| {
                                let target = this.tab_insertion(window.mouse_position());
                                this.receive_tab(*drag, target, window, cx)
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
                            .child(
                                button_frame(("tab-close", id), ButtonState::Off, true)
                                    .flex()
                                    .items_center()
                                    .child(action_icon(Icon::Close, px(16.)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.close_tab(index, window, cx)
                                    })),
                            )
                    })),
            )
            .child(
                self.control(Command::NewTab, true, self.layout.toolbar, cx)
                    .px_2()
                    .gap_1()
                    .flex_shrink_0()
                    .on_drop(cx.listener(|this, drag: &TabDrag, window, cx| {
                        this.receive_tab(*drag, None, window, cx)
                    })),
            )
            .child(
                self.control(Command::MergeWindows, true, self.layout.toolbar, cx)
                    .px_2()
                    .gap_1(),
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
            .gap_2()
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
                    .flex_shrink_0()
                    .w(px(48.))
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
                            ("caption-minimize", WindowControlArea::Min, Icon::Remove),
                            ("caption-maximize", WindowControlArea::Max, maximize_icon),
                            ("caption-close", WindowControlArea::Close, Icon::Close),
                        ]
                        .map(|(id, area, symbol)| {
                            let close = area == WindowControlArea::Close;
                            div()
                                .id(id)
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(CAPTION_BUTTON_WIDTH))
                                .h(TAB_HEIGHT)
                                .when(!native_chrome, |button| button.window_control_area(area))
                                .when(close, |button| {
                                    action_style::highlight(button.text_color(caption_ink))
                                        .child(action_icon(symbol, px(16.)))
                                })
                                .when(!close && window.is_window_hovered(), |button| {
                                    button.hover(|style| style.bg(color(Role::Hover)))
                                })
                                .when(!close, |button| {
                                    button.child(icon(symbol, px(16.), caption_ink))
                                })
                        }),
                    ),
            )
    }

    fn address_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let tab = self.current();
        let fit = self.layout.address;
        let [back, forward, parent, refresh, browse] = self.address_commands();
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
                .gap(fit.space(4., 1.))
                .overflow_hidden()
                .when(crumbs.is_empty(), |row| {
                    row.child(
                        div().px(fit.space(8., 2.)).truncate().child(
                            location.map_or_else(String::new, |location| location.address()),
                        ),
                    )
                })
                .children(crumbs.into_iter().enumerate().map(|(index, path)| {
                    div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .gap(fit.space(4., 1.))
                        .when(index != 0, |row| {
                            row.child(icon(Icon::ChevronRight, px(14.), color(Role::Muted)))
                        })
                        .child(
                            button(("crumb", index), file_label(&path), true)
                                .px(fit.space(8., 2.))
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
                        .on_click(
                            cx.listener(|this, _, window, cx| this.click_address(window, cx)),
                        ),
                )
                .when(
                    self.bar_mode("edit-address", fit) != DisplayMode::Hidden,
                    |row| {
                        row.child(
                            self.toolbar_button(
                                toolbar_extra("edit-address"),
                                ButtonState::Off,
                                false,
                                fit,
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| this.click_address(window, cx)),
                            ),
                        )
                    },
                )
                .into_any_element()
        };
        div()
            .flex()
            .items_center()
            .gap(fit.space(2., 0.))
            .text_size(px(fit.size))
            .px(fit.space(8., 2.))
            .py_2()
            .bg(color(Role::Panel))
            .children(
                [back, forward, parent, refresh]
                    .into_iter()
                    .filter_map(|(command, enabled)| {
                        self.visible_control(command, enabled, fit, cx)
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .relative()
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                        if !event.keystroke.modifiers.modified() {
                            this.address_key(&event.keystroke.key, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .h(px(34.))
                            .overflow_hidden()
                            .rounded_md()
                            .border_1()
                            .border_color(color(Role::Border))
                            .bg(color(Role::Surface))
                            .child(path_field),
                    )
                    .when(
                        self.address_edit && !self.completion.candidates.is_empty(),
                        |region| region.child(self.address_suggestions(cx)),
                    ),
            )
            .children(self.visible_control(browse.0, browse.1, fit, cx))
            .when(tab.path().is_some(), |row| {
                row.child(self.search_field(px(SEARCH_WIDTH), cx))
                    .child(search_option_button(
                        "match-case",
                        "Aa",
                        "大文字と小文字を区別",
                        tab.search_options.match_case,
                        |options| options.match_case = !options.match_case,
                        cx,
                    ))
                    .child(search_option_button(
                        "whole-word",
                        "ab",
                        "単語単位で一致",
                        tab.search_options.whole_word,
                        |options| options.whole_word = !options.whole_word,
                        cx,
                    ))
                    .child(search_option_button(
                        "search-regex",
                        ".*",
                        "正規表現",
                        tab.search_options.regex,
                        |options| options.regex = !options.regex,
                        cx,
                    ))
                    .when(
                        self.bar_mode(NESTED_SEARCH.0, fit) != DisplayMode::Hidden,
                        |row| {
                            row.child(
                                self.toolbar_button(
                                    NESTED_SEARCH,
                                    ButtonState::toggle(tab.recursive),
                                    false,
                                    fit,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.set_recursive(!this.current().recursive, cx)
                                    },
                                )),
                            )
                        },
                    )
            })
    }

    fn address_suggestions(&self, cx: &Context<Self>) -> impl IntoElement {
        deferred(
            div()
                .id("address-suggestions")
                .absolute()
                .top(px(35.))
                .left_0()
                .w_full()
                .occlude()
                .p_1()
                .rounded_md()
                .shadow_lg()
                .border_1()
                .border_color(color(Role::Border))
                .bg(color(Role::Surface))
                .children(self.completion.candidates.iter().enumerate().map(
                    |(index, candidate)| {
                        let selected = self.completion.selected == Some(index);
                        let symbol = if candidate.directory {
                            Icon::Folder
                        } else {
                            Icon::Description
                        };
                        div()
                            .id(("address-suggestion", index))
                            .h(px(27.))
                            .px_2()
                            .rounded_sm()
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .hover(|row| row.bg(color(Role::Hover)))
                            .when(selected, |row| {
                                row.bg(color(Role::Selected))
                                    .text_color(color(Role::SelectionText))
                            })
                            .child(icon(symbol, px(16.), color(Role::Ink)))
                            .child(div().min_w_0().truncate().child(candidate.name()))
                            .when_some(candidate.relative_parent(), |row, parent| {
                                row.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(if selected {
                                            Role::SelectionText
                                        } else {
                                            Role::Muted
                                        }))
                                        .child(parent),
                                )
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.choose_address_completion(index, window, cx);
                                }),
                            )
                    },
                )),
        )
    }

    fn command_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let fit = self.layout.toolbar;
        let mut empty = workspace_blank("toolbar-empty", cx).flex_1().min_w_0();
        empty.style().align_self = Some(gpui::AlignSelf::Stretch);
        let operations =
            div()
                .id("command-bar-operations")
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap(fit.space(2., 0.))
                .overflow_x_scroll()
                .children(self.operation_commands().filter_map(|(command, enabled)| {
                    self.visible_control(command, enabled, fit, cx)
                }))
                .children(COMMAND_MENUS.into_iter().filter_map(|(key, action)| {
                    (self.bar_mode(key, fit) != DisplayMode::Hidden)
                        .then(|| self.menu_button(key, action, fit, cx))
                }))
                .child(empty);
        let navigation = self.visible_control(Command::ToggleNavigationPane, true, fit, cx);
        let right_controls =
            RIGHT_COMMANDS.map(|command| self.visible_control(command, true, fit, cx));
        div()
            .id("command-bar")
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(fit.space(2., 0.))
            .text_size(px(fit.size))
            .px(fit.space(8., 2.))
            .py_1()
            .border_b_1()
            .border_color(color(Role::Border))
            .bg(color(Role::Surface))
            .when_some(navigation, |bar, navigation| {
                bar.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .child(navigation)
                        .child(
                            div()
                                .w(px(1.))
                                .h(px(16.))
                                .mx(fit.space(5., 2.))
                                .bg(color(Role::Border)),
                        ),
                )
            })
            .child(operations)
            .when(right_controls.iter().any(Option::is_some), |bar| {
                bar.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(fit.space(2., 0.))
                        .children(right_controls.into_iter().flatten()),
                )
            })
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
        let tab = self.current();
        let order = self.item_sort();
        let view_id = tab.id;
        let generation = tab.generation;
        let explorer = cx.entity_id();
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
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.column_menu(event.position, cx);
                    cx.stop_propagation();
                }),
            )
            .children(
                view.columns
                    .iter()
                    .filter(|column| column.visible)
                    .map(|column| {
                        let kind = column.column;
                        let label = column_label(kind);
                        let insertion = |after: bool| {
                            div()
                                .id(("column-drop", usize::from(after)))
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .w(relative(0.5))
                                .when(after, |zone| zone.right_0())
                                .when(!after, |zone| zone.left_0())
                                .drag_over::<ColumnDrag>(move |style, source, _, _| {
                                    if source.column == kind
                                        || source.view != view_id
                                        || source.generation != generation
                                        || source.explorer != explorer
                                    {
                                        return style;
                                    }
                                    let style = style.border_color(color(Role::Accent));
                                    if after {
                                        style.border_r_2()
                                    } else {
                                        style.border_l_2()
                                    }
                                })
                                .on_drop(cx.listener(move |this, drag: &ColumnDrag, _, cx| {
                                    if drag.explorer == cx.entity_id()
                                        && drag.view == this.current().id
                                        && drag.generation == this.current().generation
                                        && drag.column != kind
                                    {
                                        this.apply_view(
                                            |view| {
                                                view.move_column(drag.column, kind, after);
                                            },
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    }
                                }))
                        };
                        div()
                            .relative()
                            .w(px(f32::from(column.width)))
                            .h_full()
                            .flex_shrink_0()
                            .child(
                                button_frame(("column", kind as usize), ButtonState::Off, false)
                                    .relative()
                                    .size_full()
                                    .flex()
                                    .items_center()
                                    .gap(self.layout.list.space(4., 1.))
                                    .px(self.layout.list.space(CELL_PADDING, 1.))
                                    .rounded_none()
                                    .border_r(px(HEADER_BORDER))
                                    .border_color(color(Role::Border))
                                    .child(div().min_w_0().truncate().child(label))
                                    .when_some(
                                        order.filter(|(column, _)| *column == kind),
                                        |button, (_, descending)| {
                                            let direction = if descending {
                                                Icon::ArrowDown
                                            } else {
                                                Icon::ArrowUp
                                            };
                                            button.child(icon(
                                                direction,
                                                px(14.),
                                                color(Role::Muted),
                                            ))
                                        },
                                    )
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| {
                                            this.column_sort(kind, cx)
                                        }),
                                    )
                                    .on_drag(
                                        ColumnDrag {
                                            column: kind,
                                            view: view_id,
                                            generation,
                                            explorer,
                                        },
                                        move |_, _, _, app| app.new(|_| DragLabel(label.into())),
                                    )
                                    .child(insertion(false))
                                    .child(insertion(true)),
                            )
                            .child(self.column_grip(view, kind, cx))
                    }),
            )
    }

    fn file_item(
        &mut self,
        index: usize,
        view: &ViewPrefs,
        metrics: Metrics,
        details_borders: Option<&DetailsBorders>,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tab = self.current();
        let Some(item) = tab.displayed().get(index) else {
            return div().into_any_element();
        };
        let id = item.id();
        let directory = item.directory();
        let path = item.path().map(Path::to_owned);
        let search_hit = item
            .path()
            .and_then(|path| tab.search_previews.get(path))
            .map(|preview| format!("{} · {}", preview.location, preview.snippet))
            .or_else(|| {
                if tab.search_spec.target != crate::search::Target::Path || !tab.is_searching() {
                    return None;
                }
                let relative = item.path()?.strip_prefix(tab.path()?).ok()?;
                (relative.as_os_str() != item.name()).then(|| relative.display().to_string())
            });
        let allow_drag =
            tab.pending.is_none() && !matches!(tab.location, Some(Location::RecycleBin));
        let can_drop = directory && path.is_some();
        let selected = tab.selected.contains(&id) && tab.pending.is_none();
        let (show_extensions, checkboxes) = {
            let prefs = self.settings.0.0.borrow();
            (prefs.show_extensions, prefs.checkboxes)
        };
        let label = item_name(item, show_extensions);
        let hit_tooltip = search_hit.as_ref().map(|hit| format!("{label} · {hit}"));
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
            metrics.caption.is_some(),
            if selected {
                Role::SelectionText
            } else {
                Role::Accent
            },
        );
        let mut card = div()
            .id(("file", index))
            .flex()
            .h(px(metrics.card_height))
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
                    && this
                        .settings
                        .0
                        .0
                        .borrow()
                        .open_click(directory)
                        .accepts(event.click_count())
                {
                    this.open_entry(index, window, cx);
                }
            }))
            .when(directory && allow_drag, |card| {
                card.on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, _, cx| {
                        if this.current().pending.is_none()
                            && this.current().location != Some(Location::RecycleBin)
                            && this.is_visible_row(index)
                            && let Some(location) = this
                                .current()
                                .displayed()
                                .get(index)
                                .and_then(Item::location)
                        {
                            cx.stop_propagation();
                            this.add_background_tab(location, cx);
                        }
                    }),
                )
            })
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
                    let (paths, folders) = if selected {
                        let explorer = entity.read(app);
                        let tab = explorer.current();
                        let paths = tab.selected_paths();
                        let selected = paths
                            .iter()
                            .map(PathBuf::as_path)
                            .collect::<std::collections::HashSet<_>>();
                        let folders = tab
                            .displayed()
                            .iter()
                            .filter(|item| item.directory())
                            .filter_map(Item::path)
                            .filter(|path| selected.contains(path))
                            .map(Path::to_path_buf)
                            .collect();
                        (paths, folders)
                    } else {
                        (
                            vec![path.clone()],
                            directory.then(|| path.clone()).into_iter().collect(),
                        )
                    };
                    DraggedPaths {
                        source: window.window_handle(),
                        paths,
                        folders,
                    }
                });
                if should_start_native_drag(window) {
                    let entity = entity.clone();
                    let paths = paths.paths.clone();
                    // GPUI registers the active drag after this callback returns.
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
        if self.layout.list.icons_only && metrics.caption.is_none() {
            return card
                .w(px(metrics.width))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .when(checkboxes, |cell| {
                    cell.child(selection_checkbox(index, selected, cx))
                })
                .child(icon)
                .tooltip(move |_, app| {
                    app.new(|_| {
                        LabelTooltip(hit_tooltip.clone().unwrap_or_else(|| label.clone()).into())
                    })
                    .into()
                })
                .into_any_element();
        }
        match view.layout {
            Layout::Details => {
                let mut icon = Some(icon);
                let secondary = color(if selected {
                    Role::SelectionText
                } else {
                    Role::Muted
                });
                card =
                    card.w(px(metrics.columns_width))
                        .flex_shrink_0()
                        .items_center()
                        .children(view.columns.iter().filter(|column| column.visible).map(
                            |column| {
                                let cell = div()
                                    .w(px(f32::from(column.width)))
                                    .flex_shrink_0()
                                    .px(self.layout.list.space(CELL_PADDING, 1.))
                                    .truncate();
                                match column.column {
                                    Column::Name => cell
                                        .flex()
                                        .gap(self.layout.list.space(8., 2.))
                                        .items_center()
                                        .when(checkboxes, |cell| {
                                            cell.child(selection_checkbox(index, selected, cx))
                                        })
                                        .children(icon.take())
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .when(search_hit.is_some(), |name| {
                                                    name.max_w(relative(0.55))
                                                })
                                                .child(label.clone()),
                                        )
                                        .when_some(search_hit.clone(), |cell, hit| {
                                            cell.child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .truncate()
                                                    .text_color(secondary)
                                                    .child(hit),
                                            )
                                        }),
                                    Column::Kind => cell.text_color(secondary).child(kind.clone()),
                                    Column::Modified => {
                                        cell.text_color(secondary).child(format_date(modified))
                                    }
                                    Column::Created => {
                                        cell.text_color(secondary).child(format_date(created))
                                    }
                                    Column::Size => {
                                        cell.text_color(secondary).child(format_size(size))
                                    }
                                }
                            },
                        ));
                if let Some(borders) = details_borders {
                    card = card.relative().child(borders.clone().overlay());
                }
            }
            Layout::Tiles | Layout::Content => {
                let fit = self.layout.list;
                let secondary_size = px((fit.size - 2.).max(8.));
                let secondary = color(if selected {
                    Role::SelectionText
                } else {
                    Role::Muted
                });
                card = card
                    .w(px(metrics.width))
                    .flex_shrink_0()
                    .items_center()
                    .px(fit.space(8., 2.))
                    .gap(fit.space(12., 3.))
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
                            .child(
                                div()
                                    .text_size(secondary_size)
                                    .text_color(secondary)
                                    .truncate()
                                    .child(search_hit.clone().unwrap_or_else(|| {
                                        if view.layout == Layout::Content {
                                            location.unwrap_or(kind)
                                        } else {
                                            kind
                                        }
                                    })),
                            )
                            .when(view.layout == Layout::Content, |row| {
                                row.child(
                                    div().text_size(secondary_size).text_color(secondary).child(
                                        format!(
                                            "{}   {}",
                                            format_date(modified),
                                            format_size(size)
                                        ),
                                    ),
                                )
                            }),
                    );
            }
            Layout::List => {
                let fit = self.layout.list;
                card = card
                    .w(px(metrics.width))
                    .flex_shrink_0()
                    .items_center()
                    .px(fit.space(8., 2.))
                    .gap(fit.space(8., 2.))
                    .when(checkboxes, |cell| {
                        cell.child(selection_checkbox(index, selected, cx))
                    })
                    .child(icon)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .when(search_hit.is_some(), |name| name.max_w(relative(0.55)))
                            .child(label),
                    )
                    .when_some(search_hit, |card, hit| {
                        let secondary = color(if selected {
                            Role::SelectionText
                        } else {
                            Role::Muted
                        });
                        card.child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_color(secondary)
                                .child(hit),
                        )
                    })
            }
            _ => {
                let caption = metrics.caption.expect("an icon layout has a caption");
                let lines = caption_lines(window, &label, caption);
                card = card
                    .w(px(metrics.width))
                    .flex_shrink_0()
                    .flex_col()
                    .items_center()
                    .gap(px(ICON_GAP))
                    .px(metrics.icon_padding)
                    .py(px(ICON_PADDING))
                    .relative()
                    .when(checkboxes, |cell| {
                        cell.child(
                            div()
                                .absolute()
                                .top(px(ICON_PADDING))
                                .left(metrics.icon_padding)
                                .child(selection_checkbox(index, selected, cx)),
                        )
                    })
                    .child(icon)
                    .child(
                        div()
                            .w_full()
                            .h(px(caption.line_height * caption.lines as f32))
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .line_height(px(caption.line_height))
                            .children(lines.into_iter().map(|line| {
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .h(px(caption.line_height))
                                    .flex_shrink_0()
                                    .text_center()
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .child(line)
                            })),
                    )
                    .tooltip(move |_, app| app.new(|_| LabelTooltip(label.clone().into())).into())
            }
        }
        card.when_some(hit_tooltip, |card, hit| {
            card.tooltip(move |_, app| app.new(|_| LabelTooltip(hit.clone().into())).into())
        })
        .into_any_element()
    }

    fn files(&self, prefs: ViewPrefs, metrics: Metrics, cx: &Context<Self>) -> impl IntoElement {
        let tab = self.current();
        let empty = tab.displayed().is_empty();
        let pending = tab.pending.is_some();
        let message = if pending {
            "読み込み中…"
        } else if tab.search_run.is_some() {
            "検索中…"
        } else if tab.search_error.is_some() {
            "正規表現が無効"
        } else if tab.is_searching() {
            "該当する項目がない"
        } else {
            "項目がない"
        };
        let details = metrics.details;
        let vertical = (!empty).then(|| tab.scroll.0.borrow().base_handle.clone());
        let horizontal = details.then(|| tab.horizontal_scroll.clone());
        let wheel = tab.scroll_wheel.clone();
        let details_borders = {
            let settings = self.settings.0.0.borrow();
            wheel.set_smooth(settings.appearance.smooth_wheel);
            details
                .then(|| DetailsBorders::new(&prefs, &settings.appearance))
                .flatten()
        };
        let direct_wheel = wheel.clone();
        let bar_wheel = wheel.clone();
        let wheel_vertical = vertical.clone();
        let wheel_horizontal = horizontal.clone();
        let view = cx.entity_id();
        let marquee_viewport = self.marquee.viewport.clone();
        let content = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .when(details, |region| {
                region
                    .min_w(px(metrics.columns_width) + metrics.details_gutter)
                    .child(self.column_header(&prefs, cx))
            })
            .when(empty, |region| {
                region.child(
                    workspace_blank("files-empty", cx)
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(color(Role::Muted))
                        .child(message),
                )
            })
            .when(!empty, |region| {
                let list =
                    file_list(
                        tab.id,
                        self.assets.projection.len(tab.displayed().len()),
                        tab.scroll.clone(),
                        cx.processor(move |this, range: Range<usize>, window, cx| {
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
                                        .when(details, |row| row.pl(metrics.details_gutter))
                                        .gap(px(metrics.gap))
                                        .children(
                                            this.assets.projection.indices(items).into_iter().map(
                                                |index| {
                                                    this.file_item(
                                                        index,
                                                        &prefs,
                                                        metrics,
                                                        details_borders.as_ref(),
                                                        window,
                                                        cx,
                                                    )
                                                },
                                            ),
                                        )
                                        .into_any_element(),
                                })
                                .collect()
                        }),
                    );
                region.child(
                    list.when_some(self.thumbnail_view(metrics), |list, viewport| {
                        list.with_decoration(VisibleThumbnails {
                            explorer: cx.weak_entity(),
                            viewport,
                        })
                    }),
                )
            });
        div()
            .on_children_prepainted(move |bounds, _, _| {
                marquee_viewport.set(bounds.first().copied());
            })
            .id(("files-region", tab.id))
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .flex()
            .flex_col()
            .bg(color(Role::Surface))
            .key_context("AltoveRows")
            .text_size(px(self.layout.list.size))
            .track_focus(&self.list_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    direct_wheel.cancel_animation();
                    this.begin_marquee(event, window, cx);
                }),
            )
            .on_scroll_wheel(cx.listener(
                move |this, event: &gpui::ScrollWheelEvent, window, cx| {
                    if event.modifiers.control && !event.modifiers.shift {
                        let vertical = event.delta.pixel_delta(window.line_height()).y;
                        if vertical != px(0.) {
                            wheel.cancel_animation();
                            this.apply_view(
                                |view| view.layout = wheel_layout(view.layout, vertical > px(0.)),
                                cx,
                            );
                        }
                        cx.stop_propagation();
                        return;
                    }
                    wheel.handle(
                        event,
                        wheel_vertical.clone(),
                        wheel_horizontal.clone(),
                        view,
                        window,
                        cx,
                    );
                },
            ))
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
            .children(self.marquee_overlay())
            .child(super::scrolling::scrollbars_with_wheel(
                vertical,
                horizontal,
                Some(bar_wheel),
            ))
    }

    fn info_panes(&self, details: bool, preview: bool, cx: &Context<Self>) -> impl IntoElement {
        let fit = self.layout.info;
        let secondary_size = px((fit.size - 2.).max(8.));
        let title = self
            .current()
            .selected_entry()
            .map(|item| item.name().to_string_lossy().into_owned());
        let search_preview = self
            .current()
            .selected_entry()
            .and_then(Item::path)
            .and_then(|path| self.current().search_previews.get(path));
        let mut pane = div()
            .w(px(self.layout.info_width()))
            .text_size(px(fit.size))
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .px(fit.space(8., 2.))
            .py_2()
            .gap_2()
            .border_l_1()
            .border_color(color(Role::Border))
            .bg(color(Role::Panel));
        let title: gpui::SharedString = title.unwrap_or_else(|| "項目を選択".into()).into();
        pane = pane
            .child(
                div()
                    .id("info-title")
                    .flex_shrink_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .truncate()
                    .when(self.layout.info.icons_only, |row| {
                        row.child(icon(Icon::Info, px(16.), color(Role::Muted)))
                    })
                    .when(!self.layout.info.icons_only, |row| row.child(title.clone()))
                    .tooltip(move |_, app| app.new(|_| LabelTooltip(title.clone())).into()),
            )
            .when_some(search_preview, |pane, matched| {
                pane.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .text_size(secondary_size)
                        .child(matched.location.clone())
                        .child(
                            div()
                                .text_color(color(Role::Muted))
                                .child(matched.snippet.clone()),
                        ),
                )
            });
        let smooth = self.settings.0.0.borrow().appearance.smooth_wheel;
        let view = cx.entity_id();
        if details {
            let label_width = self.layout.info_label_width();
            let info_row = |label, value| detail_info_row(label, value, fit, label_width);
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
                    .text_size(secondary_size)
                    .text_color(color(Role::Muted))
                    .child(err.clone()),
                None if self.panes.details_token.is_some() => div()
                    .text_size(secondary_size)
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
            let details_scroll = self.panes.details_scroll.clone();
            let wheel = self.panes.details_wheel.clone();
            wheel.set_smooth(smooth);
            pane = pane.child(
                div()
                    .id("detail-content")
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(&details_scroll)
                    .when(preview, |rows| {
                        rows.h(px(self.layout.details_height())).flex_shrink_0()
                    })
                    .when(!preview, |rows| rows.flex_1())
                    .on_scroll_wheel(move |event, window, app| {
                        wheel.handle(event, Some(details_scroll.clone()), None, view, window, app);
                    })
                    .when(self.layout.info.icons_only, |rows| {
                        rows.child(icon(Icon::Description, px(16.), color(Role::Muted)))
                    })
                    .when(!self.layout.info.icons_only, |rows| rows.child(detail))
                    .child(workspace_blank("details-empty", cx).min_h_0().flex_1()),
            );
        }
        pane = pane.when(details && preview, |pane| {
            pane.child(self.pane_divider(Splitter::Details, cx))
        });
        if preview {
            let preview_scroll = self.panes.preview_scroll.clone();
            let wheel = self.panes.preview_wheel.clone();
            wheel.set_smooth(smooth);
            let scroll = div()
                .id("preview-content")
                .overflow_y_scroll()
                .track_scroll(&preview_scroll)
                .on_scroll_wheel(move |event, window, app| {
                    wheel.handle(event, Some(preview_scroll.clone()), None, view, window, app);
                })
                .flex_1()
                .min_h_0()
                .min_w_0()
                .bg(color(Role::Surface))
                .rounded_md();
            pane = pane.child(match &self.panes.preview {
                Some(Ok(PreviewDisplay::Text(text))) => scroll
                    .px(fit.space(8., 2.))
                    .py_2()
                    .text_size(px((fit.size - 1.).max(8.)))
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
                                .gap(fit.space(8., 2.))
                                .px(fit.space(4., 1.))
                                .child(
                                    icon_button("pdf-prev", Icon::ArrowLeft, page > 0)
                                        .px(fit.space(8., 2.))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if page > 0
                                                && let Some((path, _, _)) = &this.panes.key
                                            {
                                                this.preview_page(path.clone(), page - 1);
                                                cx.notify();
                                            }
                                        })),
                                )
                                .child(format!("{} / {pages}", page + 1))
                                .child(
                                    icon_button("pdf-next", Icon::ArrowRight, page + 1 < pages)
                                        .px(fit.space(8., 2.))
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
                    .px(fit.space(8., 2.))
                    .py_2()
                    .text_size(secondary_size)
                    .text_color(color(Role::Muted))
                    .child(err.clone()),
                None => scroll
                    .flex()
                    .flex_col()
                    .px(fit.space(8., 2.))
                    .py_2()
                    .text_size(secondary_size)
                    .text_color(color(Role::Muted))
                    .child(if self.panes.preview_work.is_some() {
                        "プレビューを読み込み中…"
                    } else {
                        "プレビュー"
                    })
                    .child(workspace_blank("preview-empty", cx).min_h_0().flex_1()),
            });
        }
        pane
    }
}

fn search_status(results: usize, selected: usize, skipped: usize, coverage: &Coverage) -> String {
    if results == 0
        && skipped == 0
        && coverage.denied == 0
        && let Some(warning) = &coverage.warning
    {
        return warning.clone();
    }
    let mut status = if results == 100 {
        format!("上位100件 · {selected} 件選択")
    } else {
        format!("{results} 件 · {selected} 件選択")
    };
    if skipped > 0 {
        status.push_str(&format!(" · 未検索 {skipped} 件"));
    }
    if coverage.denied > 0 {
        status.push_str(&format!(" · アクセス権で除外 {} 件", coverage.denied));
    }
    if let Some(warning) = &coverage.warning {
        status.push_str(" · ");
        status.push_str(warning);
    }
    status
}

impl Render for Explorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        theme::set_active(self.resolved_theme(window));
        let icon_colors = self.settings.0.0.borrow().appearance.app_icon.resolve();
        window_chrome::refresh_app_icon(window, icon_colors, cx);
        self.sync_caption(window);
        self.reset_selection_panes(cx);
        for image in self.assets.retired_images.drain(..) {
            let _ = window.drop_image(image);
        }
        let mut prefs = self.view(self.current());
        let (sidebar, details, preview, family, text_size) = {
            let settings = self.settings.0.0.borrow();
            let appearance = &settings.appearance;
            self.layout.resolve(&settings, prefs.layout, window);
            self.layout.address = self.address_fit(appearance, window);
            self.layout.toolbar = self.command_fit(appearance, window);
            (
                settings.sidebar,
                settings.details,
                settings.preview,
                font_family(appearance).to_owned(),
                f32::from(appearance.text_size),
            )
        };
        if !sidebar {
            window_chrome::set_quick_access_geometry(window, None);
        }
        self.resolve_detail_columns(&mut prefs, &family, window);
        let metrics = Metrics::new(&prefs, self.layout.list_width(), self.layout.list);
        let tab = &self.tabs[self.active];
        self.assets.projection.update(
            tab.displayed(),
            prefs.group,
            prefs.group_descending,
            metrics.columns,
            (tab.id, tab.generation, tab.query_generation),
            &self.collapsed,
        );
        let tab = &mut self.tabs[self.active];
        if tab.pending.is_none()
            && std::mem::take(&mut tab.scroll_to_cursor)
            && let Some(index) = tab.cursor
        {
            self.current()
                .scroll
                .scroll_to_item(self.list_row(index), gpui::ScrollStrategy::Center);
        }
        if let Some(viewport) = self.tabs[self.active].search_viewport.take()
            && let Some(index) = self
                .current()
                .results
                .iter()
                .position(|entry| entry.path == viewport.path)
        {
            let row = self.list_row(index);
            let scroll = self.current().scroll.0.borrow();
            let mut offset = scroll.base_handle.offset();
            offset.y =
                -(px(metrics.height) * row + viewport.offset_in_row.min(px(metrics.height - 1.)));
            scroll.base_handle.set_offset(offset);
        }
        self.update_marquee_layout(metrics.file_layout(), window, cx);
        let tab = &self.tabs[self.active];
        let loading = tab
            .pending
            .as_ref()
            .map(|pending| pending.progress)
            .or(tab.search_run)
            .or_else(|| self.panes.preview_work.as_ref().map(|work| work.progress));
        self.loading_progress.update(cx, |progress, cx| {
            progress.update(loading, self.thumbnail_view(metrics), cx);
        });
        let status = if let Some(pending) = &tab.pending {
            format!("読み込み中 · {}", pending.location.address())
        } else if tab.search_run.is_some() && tab.search_disk_preview {
            format!("照合中 · 確認済み {} 件", tab.results.len())
        } else if tab.search_run.is_some() {
            "検索中…".into()
        } else if let Some(error) = &tab.search_error {
            format!("正規表現が無効 · {error}")
        } else if tab.is_searching() {
            search_status(
                tab.results.len(),
                tab.selected.len(),
                tab.search_skipped,
                &tab.search_coverage,
            )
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
            .font_family(family)
            .text_size(px(text_size))
            .on_action(cx.listener(|this, shortcut: &Shortcut, window, cx| {
                this.dispatch(shortcut.0, window, cx)
            }))
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && (this.dismiss_search_options(window, cx)
                        || this.finish_column_resize(true, window, cx)
                        || this.cancel_marquee(window, cx))
                {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && (this.finish_splitter(true, cx) || this.cancel_tab_drag(window, cx))
                {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<FileDrag>, window, cx| {
                    let drag = event.drag(cx);
                    if let Some(items) = drag.0.get()
                        && items.source == window.window_handle()
                        && event.event.pressed_button == Some(MouseButton::Left)
                        && should_start_native_drag(window)
                    {
                        this.native_drag(drag.paths(), window, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if event.dragging() && this.layout.move_splitter(event.position) {
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, window, cx| {
                    if !this.finish_splitter(false, cx) {
                        this.drop_tab_across_windows(event.position, window, cx);
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseUpEvent, window, cx| {
                    if !this.finish_splitter(false, cx) {
                        this.drop_tab_across_windows(event.position, window, cx);
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _, window, cx| this.dispatch(Command::Back, window, cx)),
            )
            .on_mouse_up(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _, window, cx| this.dispatch(Command::Forward, window, cx)),
            )
            .child(
                div()
                    .absolute()
                    .size_0()
                    .child(super::marquee::Input(cx.weak_entity())),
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
                    .when(sidebar, |main| {
                        main.child(self.sidebar(cx, window))
                            .child(self.pane_divider(Splitter::Sidebar, cx))
                    })
                    .child(self.files(prefs, metrics, cx))
                    .when(details || preview, |main| {
                        main.child(self.pane_divider(Splitter::Info, cx))
                            .child(self.info_panes(details, preview, cx))
                    }),
            )
            .child(
                workspace_blank("status-bar", cx)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .h(px(31.))
                    .px_3()
                    .text_xs()
                    .text_color(color(Role::Muted))
                    .border_t_1()
                    .border_color(color(Role::Border))
                    .child(div().flex_1().min_w_0().truncate().child(status))
                    .when_some(self.status.clone(), |row, status| {
                        row.child(
                            div()
                                .min_w_0()
                                .max_w(px(520.))
                                .pl_4()
                                .truncate()
                                .child(status),
                        )
                    })
                    .child(self.loading_progress.clone()),
            )
            .when(self.popup.is_some(), |root| {
                root.child(self.render_popup(window, cx))
            })
            .when(self.modal_settings, |root| {
                root.child(self.settings_panel(TAB_ROW_HEIGHT, cx))
            })
            .when(self.folder_picker.is_open(), |root| {
                root.child(self.render_folder_picker(cx))
            })
            .when(self.explorer_migration.is_open(), |root| {
                root.child(self.render_explorer_migration(cx))
            })
    }
}

pub(super) fn workspace_blank(id: &'static str, cx: &Context<Explorer>) -> Stateful<Div> {
    div()
        .id(id)
        .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
            if super::marquee::blank_click(event, window) {
                this.clear_workspace_click(window, cx);
            }
        }))
}

pub(super) const DETAILS_GUTTER: f32 = 8.;
const ICON_PADDING: f32 = 2.;
const ICON_GAP: f32 = 2.;

#[derive(Clone)]
struct DetailsBorders {
    horizontal: Option<Rgba>,
    vertical: Option<(Rgba, Rc<[Pixels]>)>,
}

impl DetailsBorders {
    fn new(view: &ViewPrefs, appearance: &Appearance) -> Option<Self> {
        let stroke = |opacity| {
            (opacity > 0).then(|| Rgba {
                a: f32::from(opacity) / 100.,
                ..color(Role::Border)
            })
        };
        let horizontal = stroke(appearance.details_horizontal_border_opacity);
        let vertical = stroke(appearance.details_vertical_border_opacity).and_then(|color| {
            let mut edges = view
                .columns
                .iter()
                .filter(|column| column.visible)
                .scan(px(0.), |edge, column| {
                    *edge += px(f32::from(column.width));
                    Some(*edge)
                })
                .collect::<Vec<_>>();
            edges.pop();
            (!edges.is_empty()).then(|| (color, Rc::from(edges)))
        });
        (horizontal.is_some() || vertical.is_some()).then_some(Self {
            horizontal,
            vertical,
        })
    }

    fn overlay(self) -> impl IntoElement {
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                let stroke = px(1.);
                let vertical_height = if self.horizontal.is_some() {
                    bounds.size.height - stroke
                } else {
                    bounds.size.height
                };
                if let Some((color, edges)) = self.vertical {
                    for edge in edges.iter() {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(bounds.left() + *edge - stroke, bounds.top()),
                                size(stroke, vertical_height),
                            ),
                            color,
                        ));
                    }
                }
                if let Some(color) = self.horizontal {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.left(), bounds.bottom() - stroke),
                            size(bounds.size.width, stroke),
                        ),
                        color,
                    ));
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

#[derive(Clone, Copy)]
struct Caption {
    font_size: f32,
    line_height: f32,
    lines: usize,
    width: f32,
}

#[derive(Clone, Copy)]
struct Metrics {
    width: f32,
    height: f32,
    card_height: f32,
    image: u32,
    columns: usize,
    columns_width: f32,
    gap: f32,
    details_gutter: Pixels,
    icon_padding: Pixels,
    details: bool,
    caption: Option<Caption>,
}

impl Metrics {
    fn new(view: &ViewPrefs, width: f32, fit: FittedText) -> Self {
        let font_size = fit.size;
        let icon_grid = match view.layout {
            Layout::IconsSmall => Some((20, 1)),
            Layout::IconsMedium => Some((40, 2)),
            Layout::IconsLarge => Some((84, 2)),
            Layout::IconsExtraLarge => Some((140, 2)),
            _ => None,
        };
        if let Some((image, lines)) = icon_grid {
            let icon_padding = fit.space(ICON_PADDING, 1.);
            let horizontal_inset = 2. * f32::from(icon_padding);
            let cell = (image as f32 + horizontal_inset)
                .max((font_size * 4.5).ceil())
                .min(width.max(1.));
            let image = image.min((cell - horizontal_inset).max(1.) as u32);
            let line_height = (font_size * 1.2).ceil();
            let card_height =
                (image as f32) + 2. * ICON_PADDING + ICON_GAP + line_height * lines as f32;
            return Self {
                width: cell,
                height: card_height + ICON_GAP,
                card_height,
                image,
                columns: ((width + ICON_GAP) / (cell + ICON_GAP)).floor().max(1.) as usize,
                columns_width: 0.,
                gap: ICON_GAP,
                details_gutter: px(0.),
                icon_padding,
                details: false,
                caption: Some(Caption {
                    font_size,
                    line_height,
                    lines,
                    width: (cell - horizontal_inset).max(1.),
                }),
            };
        }
        let (item_width, height, image, grid) = match view.layout {
            Layout::Details => (width, if view.compact { 24. } else { 31. }, 18, false),
            Layout::List => (205., if view.compact { 24. } else { 32. }, 18, true),
            Layout::Tiles => (230., 68., 42, true),
            Layout::Content => (width, 76., 40, false),
            _ => unreachable!("icon grids have separate metrics"),
        };
        let height = height + (font_size - 14.).max(0.) * 1.4;
        let details = view.layout == Layout::Details && !fit.icons_only;
        Self {
            width: item_width.min(width).max(48.),
            height,
            card_height: height,
            image,
            columns: if grid {
                (width / item_width).max(1.) as usize
            } else {
                1
            },
            columns_width: view
                .columns
                .iter()
                .filter(|column| column.visible)
                .map(|column| f32::from(column.width))
                .sum(),
            gap: 0.,
            details_gutter: if details {
                fit.space(DETAILS_GUTTER, 2.)
            } else {
                px(0.)
            },
            icon_padding: px(0.),
            details,
            caption: None,
        }
    }

    fn file_layout(self) -> FileLayout {
        let width = if self.details {
            self.columns_width
        } else {
            self.width
        };
        FileLayout {
            left: self.details_gutter,
            width: px(width),
            height: px(self.card_height),
            column_pitch: px(width + self.gap),
            row_pitch: px(self.height),
            columns: self.columns,
            horizontal: self.details,
        }
    }
}

fn caption_lines(window: &Window, label: &str, caption: Caption) -> Vec<String> {
    let style = window.text_style();
    let measure = |text: &str| {
        let text: SharedString = text.to_owned().into();
        window
            .text_system()
            .shape_line(
                text.clone(),
                px(caption.font_size),
                &[TextRun {
                    len: text.len(),
                    font: style.font(),
                    color: style.color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                None,
            )
            .width
            <= px(caption.width)
    };
    fit_caption(label, caption.lines, measure)
}

fn fit_caption(
    mut remaining: &str,
    lines: usize,
    mut fits: impl FnMut(&str) -> bool,
) -> Vec<String> {
    let mut output = Vec::with_capacity(lines);
    for row in 0..lines {
        if remaining.is_empty() {
            break;
        }
        if fits(remaining) {
            output.push(remaining.to_owned());
            break;
        }
        let is_last = row + 1 == lines;
        let mut boundaries = remaining
            .grapheme_indices(true)
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if !is_last {
            boundaries.push(remaining.len());
        }
        let split = boundaries.partition_point(|&end| {
            if is_last {
                fits(&format!("{}…", &remaining[..end]))
            } else {
                fits(&remaining[..end])
            }
        });
        let end = boundaries
            .get(split.saturating_sub(1))
            .copied()
            .unwrap_or_default();
        if is_last || end == 0 {
            output.push(format!("{}…", &remaining[..end]));
            break;
        }
        let (head, tail) = remaining.split_at(end);
        output.push(head.to_owned());
        remaining = tail;
    }
    output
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
    button_frame(id, ButtonState::from_enabled(enabled), false).child(label.into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonState {
    Disabled,
    Off,
    On,
}

impl ButtonState {
    pub(super) fn from_enabled(enabled: bool) -> Self {
        if enabled { Self::Off } else { Self::Disabled }
    }

    pub(super) fn toggle(on: bool) -> Self {
        if on { Self::On } else { Self::Off }
    }

    fn ink(self) -> Role {
        match self {
            Self::Disabled => Role::Muted,
            Self::Off => Role::Ink,
            Self::On => Role::SelectionText,
        }
    }
}

fn search_option_button(
    id: &'static str,
    label: &'static str,
    description: &'static str,
    on: bool,
    toggle: fn(&mut crate::search::Options),
    cx: &Context<Explorer>,
) -> Stateful<Div> {
    button_frame(id, ButtonState::toggle(on), false)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .px_0()
        .w(px(SEARCH_BUTTON_WIDTH))
        .whitespace_nowrap()
        .when(id == "whole-word", |button| button.underline())
        .child(label)
        .tooltip(move |_, app| app.new(|_| LabelTooltip(description.into())).into())
        .on_click(cx.listener(move |this, _, _, cx| {
            toggle(&mut this.current_mut().search_options);
            this.restart_search(cx);
        }))
}

pub(super) fn button_frame(
    id: impl Into<gpui::ElementId>,
    state: ButtonState,
    red: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .text_color(color(state.ink()))
        .when(state == ButtonState::On, |style| {
            style.bg(color(Role::Selected))
        })
        .when(state != ButtonState::Disabled, |style| {
            style
                .cursor_pointer()
                .when(red, action_style::highlight)
                .when(!red && state == ButtonState::Off, |style| {
                    style.hover(|style| style.bg(color(Role::Hover)))
                })
        })
}

fn icon_button(id: impl Into<gpui::ElementId>, symbol: Icon, enabled: bool) -> Stateful<Div> {
    let state = ButtonState::from_enabled(enabled);
    button_frame(id, state, false)
        .flex()
        .items_center()
        .gap_1()
        .child(icon(symbol, px(16.), color(state.ink())))
}

impl Explorer {
    fn bar_mode(&self, key: &str, fit: FittedText) -> DisplayMode {
        fit.mode(
            self.settings
                .0
                .0
                .borrow()
                .appearance
                .item_mode(&format!("toolbar:{key}")),
        )
    }

    fn toolbar_button(
        &self,
        (key, label, symbol): ToolbarItem,
        state: ButtonState,
        red: bool,
        fit: FittedText,
    ) -> Stateful<Div> {
        let mode = self.bar_mode(key, fit);
        let foreground = color(state.ink());
        button_frame(key, state, red)
            .flex()
            .items_center()
            .gap(fit.space(4., 1.))
            .px(fit.space(8., 2.))
            .flex_shrink_0()
            .whitespace_nowrap()
            .when(mode == DisplayMode::Hidden, |row| row.hidden())
            .when(mode.icons(), |row| {
                if red {
                    row.child(action_icon(symbol, px(16.)))
                } else {
                    row.child(icon(symbol, px(16.), foreground))
                }
            })
            .when(mode.label(), |row| row.child(label))
            .when(mode == DisplayMode::IconOnly, |row| {
                row.tooltip(move |_, app| app.new(|_| LabelTooltip(label.into())).into())
            })
    }

    fn menu_button(
        &self,
        key: &'static str,
        menu: MenuAction,
        fit: FittedText,
        cx: &Context<Explorer>,
    ) -> Div {
        let button_bounds = Rc::new(Cell::new(None));
        let painted = Rc::clone(&button_bounds);
        div()
            .flex_shrink_0()
            .on_children_prepainted(move |children, _, _| painted.set(children.first().copied()))
            .child(
                self.toolbar_button(toolbar_extra(key), ButtonState::Off, false, fit)
                    .child(icon(Icon::ExpandMore, px(14.), color(Role::Ink)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            if let Some(button) = button_bounds.get() {
                                window.focus(&this.list_focus);
                                this.options_menu(menu, MenuAnchor::Dropdown(button), cx);
                            }
                        }),
                    ),
            )
    }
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
    full_size: bool,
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
                if full_size {
                    side
                } else {
                    px((size as f32 * 0.78).clamp(13., 54.))
                },
                color(tint),
            ))
            .into_any_element()
    }
}

fn detail_info_row(
    label: &'static str,
    value: String,
    fit: FittedText,
    label_width: Pixels,
) -> Div {
    div()
        .flex()
        .gap(fit.space(8., 2.))
        .text_size(px((fit.size - 2.).max(8.)))
        .child(
            div()
                .w(label_width)
                .flex_shrink_0()
                .truncate()
                .text_color(color(Role::Muted))
                .child(label),
        )
        .child(div().flex_1().min_w_0().truncate().child(value))
}

pub(super) fn item_name(item: Item<'_>, show_extensions: bool) -> String {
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

pub(super) fn item_kind(item: Item<'_>) -> String {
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

pub(super) fn format_size(size: Option<u64>) -> String {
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

pub(super) fn format_date(time: Option<SystemTime>) -> String {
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
    group_key(item, group).1
}

fn group_key(item: Item<'_>, group: GroupBy) -> (u8, String) {
    let label = match group {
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
        GroupBy::Size => {
            let (order, label) = match item.size() {
                Some(0) => (0, "0 B"),
                Some(1..=1_048_575) => (1, "1 MB 未満"),
                Some(1_048_576..=1_073_741_823) => (2, "1 MB ～ 1 GB"),
                Some(_) => (3, "1 GB 以上"),
                None => (4, "サイズなし"),
            };
            return (order, label.into());
        }
        GroupBy::None => String::new(),
    };
    (0, label)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui::{Overflow, Styled, UniformListScrollHandle};

    use crate::prefs::{GroupBy, Layout, ViewPrefs};
    use crate::presentation::ShellRow;
    use crate::search::Coverage;
    use unicode_segmentation::UnicodeSegmentation;

    use super::{
        DisplayRow, FittedText, Items, Metrics, Projection, file_list, fit_caption, search_status,
        wheel_layout,
    };

    #[test]
    fn search_status_with_denied_descendants_keeps_zero_and_nonzero_result_counts() {
        let coverage = Coverage {
            denied: 48,
            warning: None,
        };
        assert_eq!(
            search_status(0, 0, 0, &coverage),
            "0 件 · 0 件選択 · アクセス権で除外 48 件"
        );
        assert_eq!(
            search_status(8, 1, 0, &coverage),
            "8 件 · 1 件選択 · アクセス権で除外 48 件"
        );
        assert_eq!(
            search_status(0, 0, 0, &Coverage::default()),
            "0 件 · 0 件選択"
        );
    }

    #[test]
    fn search_status_keeps_root_errors_and_combines_partial_warning_counts() {
        let warning = "検索範囲を開けません";
        assert_eq!(
            search_status(
                0,
                0,
                0,
                &Coverage {
                    denied: 0,
                    warning: Some(warning.into())
                }
            ),
            warning,
        );
        assert_eq!(
            search_status(
                100,
                2,
                3,
                &Coverage {
                    denied: 4,
                    warning: Some("入出力エラー".into())
                }
            ),
            "上位100件 · 2 件選択 · 未検索 3 件 · アクセス権で除外 4 件 · 入出力エラー",
        );
    }

    #[test]
    fn icon_captions_keep_graphemes_and_fit_the_last_line() {
        let result = fit_caption("か\u{3099}集合👩‍💻日本語", 2, |text| {
            text.graphemes(true).count() <= 3
        });
        assert_eq!(result, ["か\u{3099}集合", "👩‍💻日…"]);
        assert_eq!(
            fit_caption("ＡＢＣＤ", 1, |text| text.chars().count() <= 3),
            ["ＡＢ…"]
        );
        assert_eq!(fit_caption("短い", 2, |_| true), ["短い"]);
    }

    #[test]
    fn icon_grid_density_retains_the_label_slot_in_narrow_mode() {
        let layouts = [
            (Layout::IconsSmall, 20, 1, 92., 55.),
            (Layout::IconsMedium, 40, 2, 110., 83.),
            (Layout::IconsLarge, 84, 2, 154., 133.),
            (Layout::IconsExtraLarge, 140, 2, 207., 189.),
        ];
        for (layout, image, lines, previous_width, previous_height) in layouts {
            let view = ViewPrefs {
                layout,
                ..ViewPrefs::default()
            };
            let regular = Metrics::new(&view, 800., FittedText::normal(14.));
            assert_eq!(regular.image, image);
            assert!(regular.width < previous_width && regular.height < previous_height);

            let mut fit = FittedText::normal(22.);
            fit.icons_only = true;
            let narrow = Metrics::new(&view, 56., fit);
            let caption = narrow.caption.unwrap();
            assert_eq!(caption.lines, lines);
            assert!(narrow.width <= 56.);
            assert!(narrow.card_height >= narrow.image as f32 + caption.line_height * lines as f32);
        }
    }

    #[test]
    fn file_list_leaves_wheel_handling_to_the_files_region() {
        let mut list = file_list(1, 3, UniformListScrollHandle::new(), |_, _, _| Vec::new());
        assert_eq!(list.style().overflow.y, Some(Overflow::Hidden));
        assert_eq!(list.style().overflow.x, Some(Overflow::Hidden));
    }

    #[test]
    fn control_wheel_switches_one_layout_and_clamps_at_both_ends() {
        let layouts = [
            Layout::Content,
            Layout::Tiles,
            Layout::Details,
            Layout::List,
            Layout::IconsSmall,
            Layout::IconsMedium,
            Layout::IconsLarge,
            Layout::IconsExtraLarge,
        ];
        for adjacent in layouts.windows(2) {
            assert_eq!(wheel_layout(adjacent[0], true), adjacent[1]);
            assert_eq!(wheel_layout(adjacent[1], false), adjacent[0]);
        }
        assert_eq!(wheel_layout(Layout::Content, false), Layout::Content);
        assert_eq!(
            wheel_layout(Layout::IconsExtraLarge, true),
            Layout::IconsExtraLarge
        );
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
            false,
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

    #[test]
    fn group_direction_reorders_headers_without_reordering_their_items() {
        let items = [
            Some(1 << 24),
            Some(0),
            Some(1 << 31),
            Some(7),
            Some(1 << 25),
            None,
        ]
        .map(|size| ShellRow {
            pidl: Vec::new(),
            path: None,
            name: "item".into(),
            directory: false,
            size,
            modified: None,
            original: None,
        });
        let mut rows = Projection::default();
        let collapsed = HashSet::from(["1 MB 未満".into()]);
        let headers = |rows: &Projection| {
            rows.rows
                .iter()
                .filter_map(|row| match row {
                    DisplayRow::Group(label, _) => Some(label.clone()),
                    DisplayRow::Items(_) => None,
                })
                .collect::<Vec<_>>()
        };
        rows.update(
            Items::Shell(&items),
            GroupBy::Size,
            false,
            1,
            (1, 1, 0),
            &collapsed,
        );
        let ascending = headers(&rows);
        assert_eq!(
            ascending,
            [
                "0 B",
                "1 MB 未満",
                "1 MB ～ 1 GB",
                "1 GB 以上",
                "サイズなし"
            ]
        );
        assert_eq!(rows.visible, [1, 0, 4, 2, 5]);
        let previous = rows.revision();

        rows.update(
            Items::Shell(&items),
            GroupBy::Size,
            true,
            1,
            (1, 1, 0),
            &collapsed,
        );
        assert_ne!(rows.revision(), previous);
        assert_eq!(
            headers(&rows),
            ascending.into_iter().rev().collect::<Vec<_>>()
        );
        assert_eq!(rows.visible, [5, 2, 0, 4, 1]);
        assert_eq!(rows.position(3), None);
    }
}
