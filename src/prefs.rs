use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Write},
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION},
        Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    },
    core::{HRESULT, PCWSTR},
};

use crate::{
    app_icon_art::Colors,
    search::SearchBackend,
    theme::{CustomPalette, CustomTheme, Role, ThemeChoice, color_value},
};

mod navigation;
pub(crate) use navigation::{KnownLocation, QuickAccess, Shortcut, ShortcutDrop, ShortcutKind};

const VERSION: u32 = 1;
const RECENT_LIMIT: usize = 32;
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Startup {
    #[default]
    Home,
    ThisPc,
    Last,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenClick {
    Single,
    #[default]
    #[serde(other)]
    Double,
}

impl OpenClick {
    pub fn accepts(self, count: usize) -> bool {
        count
            == match self {
                Self::Single => 1,
                Self::Double => 2,
            }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressClick {
    End,
    #[default]
    #[serde(other)]
    SelectAll,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextMenuStyle {
    WindowsClassic,
    AltoveWindows,
    WindowsThemed,
    #[default]
    #[serde(other)]
    Altove,
}

#[path = "prefs/context_layouts.rs"]
pub(crate) mod context_layouts;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct ExplorerMigrationPrefs {
    pub(crate) last_version: Option<String>,
    pub(crate) never_show: bool,
}

impl ExplorerMigrationPrefs {
    pub(crate) fn should_offer(&self, version: &str) -> bool {
        !self.never_show && self.last_version.as_deref() != Some(version)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    #[default]
    Details,
    List,
    IconsSmall,
    IconsMedium,
    IconsLarge,
    IconsExtraLarge,
    Tiles,
    Content,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Column {
    Name,
    Kind,
    Modified,
    Created,
    Size,
}

impl Column {
    pub(crate) const fn legacy_width(self) -> u16 {
        match self {
            Self::Name => 380,
            Self::Modified | Self::Created => 166,
            Self::Kind => 125,
            Self::Size => 102,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    #[default]
    None,
    Name,
    Kind,
    Modified,
    Created,
    Size,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(from = "StoredColumnPrefs")]
pub struct ColumnPrefs {
    pub column: Column,
    pub width: u16,
    pub visible: bool,
    pub automatic: bool,
}

#[derive(Deserialize)]
struct StoredColumnPrefs {
    column: Column,
    width: u16,
    visible: bool,
    automatic: Option<bool>,
}

impl From<StoredColumnPrefs> for ColumnPrefs {
    fn from(saved: StoredColumnPrefs) -> Self {
        Self {
            column: saved.column,
            width: saved.width,
            visible: saved.visible,
            automatic: saved
                .automatic
                .unwrap_or_else(|| saved.width == saved.column.legacy_width()),
        }
    }
}

impl ColumnPrefs {
    pub(crate) const MIN_MANUAL_WIDTH: u16 = 24;
    pub(crate) const MAX_WIDTH: u16 = 2048;

    fn automatic(column: Column, visible: bool) -> Self {
        Self {
            column,
            width: column.legacy_width(),
            visible,
            automatic: true,
        }
    }

    pub(crate) fn set_manual_width(&mut self, width: u16) {
        self.automatic = false;
        self.width = width.clamp(Self::MIN_MANUAL_WIDTH, Self::MAX_WIDTH);
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct ViewPrefs {
    pub layout: Layout,
    pub columns: Vec<ColumnPrefs>,
    pub sort: Column,
    pub descending: bool,
    pub group: GroupBy,
    pub group_descending: bool,
    pub compact: bool,
}

impl Default for ViewPrefs {
    fn default() -> Self {
        Self {
            layout: Layout::Details,
            columns: vec![
                ColumnPrefs::automatic(Column::Name, true),
                ColumnPrefs::automatic(Column::Modified, true),
                ColumnPrefs::automatic(Column::Kind, true),
                ColumnPrefs::automatic(Column::Size, true),
                ColumnPrefs::automatic(Column::Created, false),
            ],
            sort: Column::Name,
            descending: false,
            group: GroupBy::None,
            group_descending: false,
            compact: false,
        }
    }
}

impl ViewPrefs {
    pub fn move_column(&mut self, source: Column, target: Column, after: bool) -> bool {
        if source == target {
            return false;
        }
        let Some(from) = self.columns.iter().position(|prefs| prefs.column == source) else {
            return false;
        };
        let Some(to) = self.columns.iter().position(|prefs| prefs.column == target) else {
            return false;
        };
        let to = to + usize::from(after) - usize::from(from < to);
        if from == to {
            return false;
        }
        let column = self.columns.remove(from);
        self.columns.insert(to, column);
        true
    }

    fn normalize(&mut self) {
        let mut existing = Vec::with_capacity(5);
        self.columns.retain(|prefs| {
            if existing.contains(&prefs.column) {
                false
            } else {
                existing.push(prefs.column);
                true
            }
        });
        self.columns.extend(
            Self::default()
                .columns
                .into_iter()
                .filter(|prefs| !existing.contains(&prefs.column)),
        );
        for prefs in &mut self.columns {
            prefs.width = prefs
                .width
                .clamp(ColumnPrefs::MIN_MANUAL_WIDTH, ColumnPrefs::MAX_WIDTH);
            if prefs.column == Column::Name {
                prefs.visible = true;
            }
        }
    }
}

/// The exact Windows path, including code units that cannot be represented as UTF-8.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct StoredPath(Vec<u16>);

impl StoredPath {
    pub fn from_path(path: &Path) -> Self {
        Self(path.as_os_str().encode_wide().collect())
    }

    pub fn path(&self) -> PathBuf {
        std::ffi::OsString::from_wide(&self.0).into()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct FolderView {
    path: StoredPath,
    view: ViewPrefs,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    IconOnly,
    TextOnly,
    Hidden,
    #[default]
    #[serde(other)]
    Both,
}

impl DisplayMode {
    pub fn icons(self) -> bool {
        matches!(self, Self::Both | Self::IconOnly)
    }

    pub fn label(self) -> bool {
        matches!(self, Self::Both | Self::TextOnly)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NarrowMode {
    Free,
    Icons,
    #[default]
    #[serde(other)]
    Stop,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct PaneWidths {
    pub sidebar: u16,
    pub info: u16,
    pub details: u16,
}

impl Default for PaneWidths {
    fn default() -> Self {
        Self {
            sidebar: 196,
            info: 280,
            details: 184,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct AppIconPrefs {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fill: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outline: Option<u32>,
}

impl AppIconPrefs {
    fn is_default(&self) -> bool {
        self.fill.is_none() && self.outline.is_none()
    }

    pub(crate) fn resolve(self) -> Colors {
        Colors {
            fill: self.fill.unwrap_or_else(|| color_value(Role::Accent)),
            outline: self.outline.unwrap_or_else(|| color_value(Role::Ink)),
        }
    }
}

impl<'de> Deserialize<'de> for AppIconPrefs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let read = |field| {
            value
                .get(field)
                .and_then(serde_json::Value::as_u64)
                .filter(|rgb| *rgb <= 0xffffff)
                .map(|rgb| rgb as u32)
        };
        Ok(Self {
            fill: read("fill"),
            outline: read("outline"),
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Appearance {
    pub font_family: Option<String>,
    pub text_size: u8,
    pub min_text_size: u8,
    pub details_horizontal_border_opacity: u8,
    pub details_vertical_border_opacity: u8,
    pub narrow: NarrowMode,
    pub smooth_wheel: bool,
    pub pane_widths: PaneWidths,
    pub items: BTreeMap<String, DisplayMode>,
    #[serde(skip_serializing_if = "AppIconPrefs::is_default")]
    pub app_icon: AppIconPrefs,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            font_family: None,
            text_size: 14,
            min_text_size: 10,
            details_horizontal_border_opacity: 0,
            details_vertical_border_opacity: 0,
            narrow: NarrowMode::Stop,
            smooth_wheel: false,
            pane_widths: PaneWidths::default(),
            items: BTreeMap::new(),
            app_icon: AppIconPrefs::default(),
        }
    }
}

impl Appearance {
    pub fn normalize_font(&mut self) {
        self.text_size = self.text_size.clamp(10, 28);
        self.min_text_size = self.min_text_size.clamp(8, self.text_size);
    }

    pub fn item_mode(&self, key: &str) -> DisplayMode {
        self.items
            .get(key)
            .copied()
            .unwrap_or_else(|| Self::default_item_mode(key))
    }

    pub fn default_item_mode(key: &str) -> DisplayMode {
        if key == "toolbar:choose-folder" {
            DisplayMode::Hidden
        } else if key.starts_with("toolbar:") {
            DisplayMode::IconOnly
        } else {
            DisplayMode::Both
        }
    }

    pub fn set_item_mode(&mut self, key: &str, mode: DisplayMode) {
        if mode == Self::default_item_mode(key) {
            self.items.remove(key);
        } else {
            self.items.insert(key.to_owned(), mode);
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    #[serde(deserialize_with = "read_theme")]
    pub(crate) theme: ThemeChoice,
    #[serde(
        default,
        deserialize_with = "read_custom_themes",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub(crate) custom_themes: Vec<CustomTheme>,
    next_custom_theme_id: u64,
    pub appearance: Appearance,
    pub context_menu: ContextMenuStyle,
    pub context_layouts: context_layouts::ContextLayouts,
    #[serde(skip_serializing_if = "crate::shortcuts::KeyboardShortcuts::is_default")]
    pub(crate) keyboard_shortcuts: crate::shortcuts::KeyboardShortcuts,
    pub startup: Startup,
    pub last_folder: Option<StoredPath>,
    pub default_view: ViewPrefs,
    #[serde(rename = "single_click", skip_serializing)]
    legacy_single_click: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_open_click: Option<OpenClick>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folder_open_click: Option<OpenClick>,
    pub address_click: AddressClick,
    pub checkboxes: bool,
    pub right_drag_window: bool,
    pub show_extensions: bool,
    pub show_hidden: bool,
    pub show_system: bool,
    pub cache_search_content: bool,
    #[serde(deserialize_with = "read_search_backend")]
    pub(crate) search_backend: SearchBackend,
    #[serde(deserialize_with = "read_search_index_memory_mib")]
    pub search_index_memory_mib: u32,
    #[serde(deserialize_with = "read_search_index_disk_gib")]
    pub search_index_disk_gib: u32,
    #[serde(deserialize_with = "read_watch_search_after_exit")]
    pub watch_search_after_exit: bool,
    pub sidebar: bool,
    pub details: bool,
    pub preview: bool,
    pub show_recents: bool,
    pub(crate) explorer_migration: ExplorerMigrationPrefs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quick_access: Option<QuickAccess>,
    #[serde(rename = "pins", skip_serializing)]
    legacy_pins: Vec<StoredPath>,
    pub recents: Vec<StoredPath>,
    folder_views: Vec<FolderView>,
}

fn read_theme<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<ThemeChoice, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn read_custom_themes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<CustomTheme>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Array(entries) = value else {
        return Ok(Vec::new());
    };
    let mut seen = std::collections::HashSet::new();
    Ok(entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<CustomTheme>(entry).ok())
        .filter(|entry| {
            entry.id > 0
                && !entry.name.trim().is_empty()
                && entry.palette.is_valid()
                && seen.insert(entry.id)
        })
        .collect())
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::default(),
            custom_themes: Vec::new(),
            next_custom_theme_id: 1,
            appearance: Appearance::default(),
            context_menu: ContextMenuStyle::Altove,
            context_layouts: context_layouts::ContextLayouts::default(),
            keyboard_shortcuts: crate::shortcuts::KeyboardShortcuts::default(),
            startup: Startup::Home,
            last_folder: None,
            default_view: ViewPrefs::default(),
            legacy_single_click: false,
            file_open_click: None,
            folder_open_click: None,
            address_click: AddressClick::default(),
            checkboxes: false,
            right_drag_window: false,
            show_extensions: false,
            show_hidden: false,
            show_system: false,
            cache_search_content: false,
            search_backend: SearchBackend::default(),
            search_index_memory_mib: crate::search::DEFAULT_INDEX_MEMORY_MIB,
            search_index_disk_gib: crate::search::DEFAULT_DISK_INDEX_GIB,
            watch_search_after_exit: false,
            sidebar: true,
            details: false,
            preview: false,
            show_recents: true,
            explorer_migration: ExplorerMigrationPrefs::default(),
            quick_access: Some(QuickAccess::default()),
            legacy_pins: Vec::new(),
            recents: Vec::new(),
            folder_views: Vec::new(),
        }
    }
}

impl Preferences {
    pub fn open_click(&self, directory: bool) -> OpenClick {
        let option = if directory {
            self.folder_open_click
        } else {
            self.file_open_click
        };
        option.unwrap_or(if self.legacy_single_click {
            OpenClick::Single
        } else {
            OpenClick::Double
        })
    }

    pub fn set_open_click(&mut self, directory: bool, mode: OpenClick) {
        if directory {
            self.folder_open_click = Some(mode);
        } else {
            self.file_open_click = Some(mode);
        }
    }

    fn normalize_open_clicks(&mut self) {
        self.file_open_click = Some(self.open_click(false));
        self.folder_open_click = Some(self.open_click(true));
        self.legacy_single_click = false;
    }

    fn normalize_custom_themes(&mut self) {
        if let ThemeChoice::Custom { custom } = self.theme
            && !self.custom_themes.iter().any(|theme| theme.id == custom)
        {
            self.theme = ThemeChoice::default();
        }
        let next = self
            .custom_themes
            .iter()
            .map(|theme| theme.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.next_custom_theme_id = next.max(self.next_custom_theme_id);
    }

    pub(crate) fn new_custom_theme(&mut self, name: String, palette: CustomPalette) -> Option<u64> {
        let id = self.next_custom_theme_id;
        self.next_custom_theme_id = id.checked_add(1)?;
        self.custom_themes.push(CustomTheme { id, name, palette });
        Some(id)
    }

    pub(crate) fn remove_custom_theme(&mut self, id: u64) {
        self.custom_themes.retain(|theme| theme.id != id);
        if self.theme == (ThemeChoice::Custom { custom: id }) {
            self.theme = ThemeChoice::default();
        }
    }

    pub fn view(&self, path: &Path) -> &ViewPrefs {
        let path = StoredPath::from_path(path);
        self.folder_views
            .iter()
            .find(|folder| folder.path == path)
            .map_or(&self.default_view, |folder| &folder.view)
    }

    pub fn set_view(&mut self, path: &Path, mut view: ViewPrefs) {
        view.normalize();
        let path = StoredPath::from_path(path);
        if let Some(folder) = self
            .folder_views
            .iter_mut()
            .find(|folder| folder.path == path)
        {
            folder.view = view;
        } else {
            self.folder_views.push(FolderView { path, view });
        }
    }

    pub fn reset_view(&mut self, path: &Path) {
        let path = StoredPath::from_path(path);
        self.folder_views.retain(|folder| folder.path != path);
    }

    pub fn clear_views(&mut self) {
        self.folder_views.clear();
    }

    pub(crate) fn quick_access(&self) -> &QuickAccess {
        self.quick_access
            .as_ref()
            .expect("loaded preferences are normalized")
    }

    pub(crate) fn edit_quick_access(&mut self, edit: impl FnOnce(&mut QuickAccess)) {
        edit(self.quick_access.get_or_insert_with(QuickAccess::default));
    }

    fn normalize_quick_access(&mut self) {
        let old_pins = std::mem::take(&mut self.legacy_pins);
        let access = self.quick_access.get_or_insert_with(|| {
            let mut access = QuickAccess::default();
            for pin in old_pins {
                access.add_folder(&pin.path());
            }
            access
        });
        access.normalize();
    }

    pub fn remember(&mut self, path: &Path) {
        if self.show_recents {
            let path = StoredPath::from_path(path);
            self.recents.retain(|current| current != &path);
            self.recents.insert(0, path);
            self.recents.truncate(RECENT_LIMIT);
        }
    }

    pub fn clear_recents(&mut self) {
        self.recents.clear();
    }
}

#[derive(Deserialize, Serialize)]
struct SettingsFile {
    version: u32,
    #[serde(flatten)]
    preferences: Preferences,
}

#[derive(Clone)]
pub struct PrefsStore(Arc<Writer>);

struct Writer {
    shared: Arc<SaveState>,
    task: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct SaveState {
    state: Mutex<Pending>,
    available: Condvar,
}

#[derive(Default)]
struct Pending {
    save: Option<Preferences>,
    done: bool,
}

impl PrefsStore {
    pub fn open() -> (Preferences, Self) {
        let path = env::var_os("LOCALAPPDATA")
            .map(|root| PathBuf::from(root).join("Altove").join("settings.json"));
        let preferences = path.as_deref().map_or_else(Preferences::default, read);
        (preferences, Self::for_path(path))
    }

    fn for_path(path: Option<PathBuf>) -> Self {
        let shared = Arc::new(SaveState::default());
        let task = path.and_then(|path| {
            let shared = shared.clone();
            match thread::Builder::new()
                .name("altove-preferences".into())
                .spawn(move || write_pending(&shared, &path))
            {
                Ok(task) => Some(task),
                Err(error) => {
                    eprintln!("Could not start settings writer: {error}");
                    None
                }
            }
        });
        Self(Arc::new(Writer { shared, task }))
    }

    pub fn save(&self, preferences: &Preferences) {
        if self.0.task.is_some() {
            self.0.shared.state.lock().unwrap().save = Some(preferences.clone());
            self.0.shared.available.notify_one();
        }
    }

    pub fn remember_last_folder(&self, preferences: &mut Preferences, path: &Path) {
        let folder = StoredPath::from_path(path);
        if preferences.last_folder.as_ref() != Some(&folder) {
            preferences.last_folder = Some(folder);
            self.save(preferences);
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().done = true;
        self.shared.available.notify_one();
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

fn read_search_backend<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<SearchBackend, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn read_search_index_memory_mib<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_u64()
        .map(|mib| u32::try_from(mib).unwrap_or(u32::MAX))
        .map_or(crate::search::DEFAULT_INDEX_MEMORY_MIB, |mib| {
            crate::search::normalize_index_memory_mib(mib)
        }))
}

fn read_search_index_disk_gib<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_u64()
        .map_or(crate::search::DEFAULT_DISK_INDEX_GIB, |gib| {
            gib.min(u64::from(crate::search::MAX_DISK_INDEX_GIB)) as u32
        }))
}

fn read_watch_search_after_exit<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?.as_bool() == Some(true))
}

fn read(path: &Path) -> Preferences {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Preferences::default(),
        Err(error) => {
            eprintln!("Could not open Altove settings: {error}");
            return Preferences::default();
        }
    };
    let Ok(SettingsFile {
        version: VERSION,
        mut preferences,
    }) = serde_json::from_reader(BufReader::new(file))
    else {
        eprintln!("Altove settings have an invalid or unsupported format");
        return Preferences::default();
    };
    let appearance = &mut preferences.appearance;
    appearance.normalize_font();
    appearance.details_horizontal_border_opacity =
        appearance.details_horizontal_border_opacity.min(100);
    appearance.details_vertical_border_opacity =
        appearance.details_vertical_border_opacity.min(100);
    preferences.normalize_open_clicks();
    preferences.normalize_custom_themes();
    preferences.default_view.normalize();
    preferences.normalize_quick_access();
    for folder in &mut preferences.folder_views {
        folder.view.normalize();
    }
    preferences.recents.truncate(RECENT_LIMIT);
    preferences
}

fn write_pending(state: &SaveState, path: &Path) {
    loop {
        let preferences = {
            let mut pending = state.state.lock().unwrap();
            while pending.save.is_none() && !pending.done {
                pending = state.available.wait(pending).unwrap();
            }
            let Some(preferences) = pending.save.take() else {
                return;
            };
            preferences
        };
        if let Err(error) = write(path, preferences) {
            eprintln!("Could not save Altove settings: {error}");
        }
    }
}

fn write(path: &Path, preferences: Preferences) -> io::Result<()> {
    let parent = path.parent().expect("settings path has a parent");
    fs::create_dir_all(parent)?;
    let (temp, file) = loop {
        let ticket = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".settings-{}-{ticket}.tmp", std::process::id()));
        match OpenOptions::new().create_new(true).write(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(
            &mut writer,
            &SettingsFile {
                version: VERSION,
                preferences,
            },
        )?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        let source: Vec<_> = temp
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let destination: Vec<_> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        replace_settings(&source, &destination).map_err(io::Error::other)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn replace_settings(source: &[u16], destination: &[u16]) -> windows::core::Result<()> {
    let mut delays = [10, 20, 40, 80].into_iter();
    let retryable = [
        ERROR_ACCESS_DENIED,
        ERROR_SHARING_VIOLATION,
        ERROR_LOCK_VIOLATION,
    ]
    .map(|code| HRESULT::from_win32(code.0));
    loop {
        // Both paths are NUL-terminated and the temporary file is in the destination directory.
        let result = unsafe {
            MoveFileExW(
                PCWSTR(source.as_ptr()),
                PCWSTR(destination.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        match result {
            Err(error) if retryable.contains(&error.code()) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                thread::sleep(Duration::from_millis(delay));
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;
    use std::ffi::OsString;

    #[test]
    fn search_content_index_is_opt_in_and_survives_restart() {
        let mut prefs: Preferences = serde_json::from_str("{}").unwrap();
        assert!(!prefs.cache_search_content);
        prefs.cache_search_content = true;
        let serialized = serde_json::to_vec(&prefs).unwrap();
        let restored: Preferences = serde_json::from_slice(&serialized).unwrap();
        assert!(restored.cache_search_content);
    }

    #[test]
    fn search_backend_defaults_and_preserves_the_selected_mode() {
        for (json, mode, stored) in [
            ("{}", SearchBackend::Directory, "directory"),
            (
                r#"{"search_backend":"directory"}"#,
                SearchBackend::Directory,
                "directory",
            ),
            (r#"{"search_backend":"mft"}"#, SearchBackend::Mft, "mft"),
            (
                r#"{"search_backend":"unknown"}"#,
                SearchBackend::Directory,
                "directory",
            ),
            (
                r#"{"search_backend":null}"#,
                SearchBackend::Directory,
                "directory",
            ),
        ] {
            let prefs: Preferences = serde_json::from_str(json).unwrap();
            assert_eq!(prefs.search_backend, mode);
            let saved = serde_json::to_value(&prefs).unwrap();
            assert_eq!(saved["search_backend"], stored);
            let restored: Preferences = serde_json::from_value(saved).unwrap();
            assert_eq!(restored.search_backend, mode);
        }
    }

    #[test]
    fn search_index_budget_defaults_clamps_and_survives_restart() {
        for (json, mib) in [
            ("{}", 0),
            (r#"{"search_index_memory_mib":0}"#, 0),
            (r#"{"search_index_memory_mib":-1}"#, 0),
            (r#"{"search_index_memory_mib":null}"#, 0),
            (r#"{"search_index_memory_mib":"180"}"#, 0),
            (r#"{"search_index_memory_mib":180.5}"#, 0),
            (r#"{"search_index_memory_mib":1}"#, 180),
            (r#"{"search_index_memory_mib":180}"#, 180),
            (r#"{"search_index_memory_mib":4096}"#, 4096),
            (r#"{"search_index_memory_mib":32768}"#, 32768),
            (r#"{"search_index_memory_mib":32769}"#, 32768),
        ] {
            let prefs: Preferences = serde_json::from_str(json).unwrap();
            assert_eq!(prefs.search_index_memory_mib, mib);
            let saved = serde_json::to_value(&prefs).unwrap();
            assert_eq!(saved["search_index_memory_mib"], mib);
            let restored: Preferences = serde_json::from_value(saved).unwrap();
            assert_eq!(restored.search_index_memory_mib, mib);
        }
    }

    #[test]
    fn search_index_disk_budget_defaults_clamps_and_preserves_disabled_state() {
        for (json, gib) in [
            ("{}", 4),
            (r#"{"search_index_disk_gib":0}"#, 0),
            (r#"{"search_index_disk_gib":-1}"#, 4),
            (r#"{"search_index_disk_gib":"invalid"}"#, 4),
            (r#"{"search_index_disk_gib":1}"#, 1),
            (r#"{"search_index_disk_gib":31}"#, 31),
            (r#"{"search_index_disk_gib":32}"#, 32),
            (r#"{"search_index_disk_gib":33}"#, 32),
            (r#"{"search_index_disk_gib":18446744073709551615}"#, 32),
        ] {
            let prefs: Preferences = serde_json::from_str(json).unwrap();
            assert_eq!(prefs.search_index_disk_gib, gib);
            let restored: Preferences =
                serde_json::from_slice(&serde_json::to_vec(&prefs).unwrap()).unwrap();
            assert_eq!(restored.search_index_disk_gib, gib);
        }
    }

    #[test]
    fn resident_search_watch_requires_explicit_opt_in_and_survives_restart() {
        for (json, gib) in [
            ("{}", crate::search::DEFAULT_DISK_INDEX_GIB),
            (
                r#"{"watch_search_after_exit":false}"#,
                crate::search::DEFAULT_DISK_INDEX_GIB,
            ),
            (
                r#"{"watch_search_after_exit":"true","search_index_disk_gib":8}"#,
                8,
            ),
        ] {
            let prefs: Preferences = serde_json::from_str(json).unwrap();
            assert!(!prefs.watch_search_after_exit, "{json}");
            assert_eq!(prefs.search_index_disk_gib, gib, "{json}");
        }
        let opted_in: Preferences =
            serde_json::from_str(r#"{"watch_search_after_exit":true,"search_index_disk_gib":0}"#)
                .unwrap();
        let restored: Preferences =
            serde_json::from_slice(&serde_json::to_vec(&opted_in).unwrap()).unwrap();
        assert!(restored.watch_search_after_exit);
        assert_eq!(restored.search_index_disk_gib, 0);
    }

    #[test]
    fn group_direction_is_independent_of_item_direction_in_saved_views() {
        let mut view: ViewPrefs =
            serde_json::from_str(r#"{"group":"size","descending":true}"#).unwrap();
        assert_eq!(view.group, GroupBy::Size);
        assert!(view.descending);
        assert!(!view.group_descending);

        view.descending = false;
        view.group_descending = true;
        let saved = serde_json::to_string(&view).unwrap();
        assert_eq!(serde_json::from_str::<ViewPrefs>(&saved).unwrap(), view);
    }

    #[test]
    fn column_width_mode_migrates_legacy_defaults_and_round_trips_explicit_state() {
        let parse = |json: &str| serde_json::from_str::<ColumnPrefs>(json).unwrap();
        let legacy = parse(r#"{"column":"name","width":380,"visible":true}"#);
        assert!(legacy.automatic);
        let mut custom = parse(r#"{"column":"name","width":379,"visible":true}"#);
        assert!(!custom.automatic);
        custom.set_manual_width(380);
        assert_eq!(parse(&serde_json::to_string(&custom).unwrap()), custom);
        custom.automatic = true;
        assert_eq!(parse(&serde_json::to_string(&custom).unwrap()), custom);
    }

    #[test]
    fn column_insertion_preserves_other_columns_and_ignores_no_ops() {
        let mut view = ViewPrefs::default();
        assert!(view.move_column(Column::Size, Column::Name, false));
        assert!(view.move_column(Column::Name, Column::Kind, true));
        assert!(!view.move_column(Column::Name, Column::Kind, true));
        assert!(!view.move_column(Column::Name, Column::Name, false));
        let columns: Vec<_> = view
            .columns
            .iter()
            .map(|entry| (entry.column, entry.visible))
            .collect();
        assert_eq!(
            columns,
            [
                (Column::Size, true),
                (Column::Modified, true),
                (Column::Kind, true),
                (Column::Name, true),
                (Column::Created, false),
            ]
        );
    }

    #[test]
    fn appearance_defaults_and_unknown_modes_preserve_existing_preferences() {
        let legacy: SettingsFile =
            serde_json::from_str(r#"{"version":1,"show_hidden":true}"#).unwrap();
        assert!(legacy.preferences.show_hidden);
        let appearance = &legacy.preferences.appearance;
        assert_eq!(appearance.min_text_size, 10);
        assert_eq!(appearance.details_horizontal_border_opacity, 0);
        assert_eq!(appearance.details_vertical_border_opacity, 0);
        assert!(!appearance.smooth_wheel);

        let settings: SettingsFile = serde_json::from_str(
            r#"{"version":1,"show_hidden":true,"appearance":{"narrow":"future","items":{"toolbar:back":"icon_only","menu:open":"future"}}}"#,
        ).unwrap();
        assert!(settings.preferences.show_hidden);
        assert_eq!(settings.preferences.appearance.narrow, NarrowMode::Stop);
        assert_eq!(
            settings.preferences.appearance.item_mode("toolbar:back"),
            DisplayMode::IconOnly
        );
        assert_eq!(
            settings.preferences.appearance.item_mode("menu:open"),
            DisplayMode::Both
        );
        assert_eq!(
            settings.preferences.appearance.item_mode("menu:paste"),
            DisplayMode::Both
        );
    }

    #[test]
    fn right_drag_window_defaults_to_off_for_existing_settings() {
        let settings: SettingsFile =
            serde_json::from_str(r#"{"version":1,"single_click":true}"#).unwrap();
        assert!(!Preferences::default().right_drag_window);
        assert!(!settings.preferences.right_drag_window);
        assert_eq!(settings.preferences.open_click(false), OpenClick::Single);
        assert_eq!(settings.preferences.open_click(true), OpenClick::Single);
    }

    #[test]
    fn open_click_modes_migrate_and_persist_independently() {
        assert_eq!(Preferences::default().open_click(false), OpenClick::Double);
        assert_eq!(Preferences::default().open_click(true), OpenClick::Double);
        let mut settings: SettingsFile = serde_json::from_str(
            r#"{"version":1,"single_click":true,"folder_open_click":"double"}"#,
        )
        .unwrap();
        settings.preferences.normalize_open_clicks();
        assert_eq!(settings.preferences.open_click(false), OpenClick::Single);
        assert_eq!(settings.preferences.open_click(true), OpenClick::Double);
        settings
            .preferences
            .set_open_click(false, OpenClick::Double);
        settings.preferences.set_open_click(true, OpenClick::Single);
        let saved = serde_json::to_value(settings).unwrap();
        assert!(saved.get("single_click").is_none());
        let reopened: SettingsFile = serde_json::from_value(saved).unwrap();
        for (directory, mode) in [(false, OpenClick::Double), (true, OpenClick::Single)] {
            assert_eq!(reopened.preferences.open_click(directory), mode);
            assert_eq!(
                (0..=3)
                    .filter(|&count| mode.accepts(count))
                    .collect::<Vec<_>>(),
                [if directory { 1 } else { 2 }]
            );
        }
    }

    #[test]
    fn address_click_defaults_to_select_all_and_persists() {
        let mut settings: SettingsFile =
            serde_json::from_str(r#"{"version":1,"show_hidden":true}"#).unwrap();
        assert_eq!(settings.preferences.address_click, AddressClick::SelectAll);
        for (mode, value) in [
            (AddressClick::End, "end"),
            (AddressClick::SelectAll, "select_all"),
        ] {
            settings.preferences.address_click = mode;
            let saved = serde_json::to_value(&settings).unwrap();
            assert_eq!(saved["address_click"], value);
            let reopened: SettingsFile = serde_json::from_value(saved).unwrap();
            assert_eq!(reopened.preferences.address_click, mode);
            assert!(reopened.preferences.show_hidden);
        }

        let future: SettingsFile =
            serde_json::from_str(r#"{"version":1,"address_click":"future"}"#).unwrap();
        assert_eq!(future.preferences.address_click, AddressClick::SelectAll);
    }

    #[test]
    fn app_icon_colors_persist_independently_and_invalid_values_fall_back() {
        let legacy: SettingsFile =
            serde_json::from_str(r#"{"version":1,"appearance":{"text_size":19}}"#).unwrap();
        assert_eq!(
            legacy.preferences.appearance.app_icon,
            AppIconPrefs::default()
        );
        assert_eq!(legacy.preferences.appearance.text_size, 19);

        let both: SettingsFile = serde_json::from_str(
            r#"{"version":1,"appearance":{"app_icon":{"fill":0,"outline":16777215}}}"#,
        )
        .unwrap();
        let expected = AppIconPrefs {
            fill: Some(0),
            outline: Some(0xffffff),
        };
        assert_eq!(both.preferences.appearance.app_icon, expected);
        let json = serde_json::to_value(&both).unwrap();
        let reopened: SettingsFile = serde_json::from_value(json).unwrap();
        assert_eq!(reopened.preferences.appearance.app_icon, expected);

        for invalid in ["16777216", "-1", "\"#123456\"", "false", "[]"] {
            let prefs: SettingsFile = serde_json::from_str(&format!(
                r#"{{"version":1,"appearance":{{"text_size":19,"app_icon":{{"fill":{invalid},"outline":255}}}}}}"#
            ))
            .unwrap();
            assert_eq!(prefs.preferences.appearance.app_icon.fill, None);
            assert_eq!(prefs.preferences.appearance.app_icon.outline, Some(255));
            assert_eq!(prefs.preferences.appearance.text_size, 19);
        }

        let partial = AppIconPrefs {
            fill: None,
            outline: Some(255),
        };
        assert_eq!(partial.resolve().fill, color_value(Role::Accent));
        assert_eq!(partial.resolve().outline, 255);
        assert_eq!(
            serde_json::to_value(partial).unwrap(),
            serde_json::json!({"outline":255})
        );
    }

    #[test]
    fn toolbar_defaults_allow_explicit_icon_and_text() {
        let mut appearance = Appearance::default();
        assert_eq!(appearance.item_mode("toolbar:back"), DisplayMode::IconOnly);
        assert_eq!(
            appearance.item_mode("toolbar:choose-folder"),
            DisplayMode::Hidden
        );
        assert_eq!(appearance.item_mode("menu:open"), DisplayMode::Both);
        for key in ["toolbar:back", "toolbar:choose-folder"] {
            appearance.set_item_mode(key, DisplayMode::Both);
        }
        let saved = serde_json::to_value(appearance).unwrap();
        let mut appearance: Appearance = serde_json::from_value(saved).unwrap();
        assert_eq!(appearance.item_mode("toolbar:back"), DisplayMode::Both);
        assert_eq!(
            appearance.item_mode("toolbar:choose-folder"),
            DisplayMode::Both
        );
        appearance.set_item_mode("toolbar:back", DisplayMode::IconOnly);
        assert!(!appearance.items.contains_key("toolbar:back"));
    }

    #[test]
    fn context_menu_style_defaults_and_preserves_explicit_selection() {
        for (json, expected) in [
            (
                r#"{"version":1,"show_hidden":true}"#,
                ContextMenuStyle::Altove,
            ),
            (
                r#"{"version":1,"context_menu":"future","show_hidden":true}"#,
                ContextMenuStyle::Altove,
            ),
            (
                r#"{"version":1,"context_menu":"windows_classic","show_hidden":true}"#,
                ContextMenuStyle::WindowsClassic,
            ),
            (
                r#"{"version":1,"context_menu":"altove_windows","show_hidden":true}"#,
                ContextMenuStyle::AltoveWindows,
            ),
            (
                r#"{"version":1,"context_menu":"windows_themed","show_hidden":true}"#,
                ContextMenuStyle::WindowsThemed,
            ),
        ] {
            let settings: SettingsFile = serde_json::from_str(json).unwrap();
            assert_eq!(settings.preferences.context_menu, expected);
            assert!(settings.preferences.show_hidden);
            let saved = serde_json::to_string(&settings).unwrap();
            let reopened: SettingsFile = serde_json::from_str(&saved).unwrap();
            assert_eq!(reopened.preferences.context_menu, expected);
        }
    }

    #[test]
    fn theme_defaults_preserve_other_settings_for_legacy_and_unknown_values() {
        for json in [
            r#"{"version":1,"startup":"this_pc","show_hidden":true}"#,
            r#"{"version":1,"theme":"future_theme","startup":"this_pc","show_hidden":true}"#,
            r#"{"version":1,"theme":null,"startup":"this_pc","show_hidden":true}"#,
        ] {
            let settings: SettingsFile = serde_json::from_str(json).unwrap();
            assert_eq!(settings.version, VERSION);
            assert_eq!(settings.preferences.theme, ThemeChoice::default());
            assert_eq!(settings.preferences.startup, Startup::ThisPc);
            assert!(settings.preferences.show_hidden);
        }
    }

    #[test]
    fn every_theme_has_a_distinct_persisted_value() {
        let mut seen = std::collections::HashSet::new();
        for theme in Theme::ALL {
            let choice = ThemeChoice::Preset(theme);
            let json = serde_json::to_string(&choice).unwrap();
            assert_eq!(serde_json::from_str::<ThemeChoice>(&json).unwrap(), choice);
            assert_eq!(serde_json::to_string(&theme).unwrap(), json);
            assert!(seen.insert(json));
        }
    }

    #[test]
    fn custom_themes_round_trip_and_missing_selected_ids_use_system() {
        let mut prefs = Preferences::default();
        let mut palette = CustomPalette::from_preset(Theme::Dark, false);
        palette.set_color(crate::theme::Role::SelectionText, 0xff_00_cc);
        let id = prefs.new_custom_theme("夜".into(), palette).unwrap();
        prefs.theme = ThemeChoice::Custom { custom: id };
        prefs.show_hidden = true;
        let mut saved = serde_json::to_value(prefs).unwrap();
        assert_eq!(saved["theme"], serde_json::json!({"custom": id}));
        let mut invalid = saved["custom_themes"][0].clone();
        invalid["palette"]["selection_text"] = 0x0100_0000u32.into();
        saved["custom_themes"].as_array_mut().unwrap().push(invalid);
        let mut reopened: Preferences = serde_json::from_value(saved.clone()).unwrap();
        reopened.normalize_custom_themes();
        assert!(reopened.show_hidden);
        assert_eq!(reopened.theme, ThemeChoice::Custom { custom: id });
        assert_eq!(
            reopened.custom_themes,
            [CustomTheme {
                id,
                name: "夜".into(),
                palette
            }]
        );
        reopened.remove_custom_theme(id);
        assert_eq!(reopened.theme, ThemeChoice::default());
        assert!(reopened.new_custom_theme("次".into(), palette).unwrap() > id);
        saved["custom_themes"] = serde_json::Value::Null;
        let mut missing: Preferences = serde_json::from_value(saved).unwrap();
        missing.normalize_custom_themes();
        assert_eq!(missing.theme, ThemeChoice::default());
        assert!(missing.show_hidden);
    }

    #[test]
    fn last_folder_is_saved_only_when_the_path_changes() {
        let root = env::temp_dir().join(format!(
            "altove-prefs-last-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
        ));
        let path = root.join("settings.json");
        let first = Path::new(r"C:\前回");
        let second = Path::new(r"C:\次回");
        let mut preferences = Preferences {
            last_folder: Some(StoredPath::from_path(first)),
            ..Preferences::default()
        };

        let store = PrefsStore::for_path(Some(path.clone()));
        store.remember_last_folder(&mut preferences, first);
        drop(store);
        assert!(!path.exists());

        let store = PrefsStore::for_path(Some(path.clone()));
        store.remember_last_folder(&mut preferences, second);
        drop(store);
        assert_eq!(read(&path).last_folder, Some(StoredPath::from_path(second)));
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn the_latest_settings_replace_the_previous_version_and_preserve_windows_paths() {
        let root = env::temp_dir().join(format!(
            "altove-prefs-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
        ));
        let path = root.join("settings.json");
        let folder: PathBuf = OsString::from_wide(&[0x0043, 0x003a, 0x005c, 0xd800]).into();
        let mut preferences = Preferences::default();
        preferences.edit_quick_access(|access| access.add_folder(&folder));
        preferences.remember(&folder);
        preferences.set_view(
            &folder,
            ViewPrefs {
                layout: Layout::Tiles,
                ..ViewPrefs::default()
            },
        );
        let store = PrefsStore::for_path(Some(path.clone()));
        store.save(&preferences);
        preferences.startup = Startup::ThisPc;
        preferences.theme = ThemeChoice::Preset(Theme::Dracula);
        preferences.right_drag_window = true;
        preferences.appearance.details_horizontal_border_opacity = 42;
        preferences.appearance.details_vertical_border_opacity = 150;
        store.save(&preferences);
        drop(store);
        let reopened = read(&path);
        assert_eq!(reopened.startup, Startup::ThisPc);
        assert_eq!(reopened.theme, ThemeChoice::Preset(Theme::Dracula));
        assert!(reopened.right_drag_window);
        assert_eq!(reopened.appearance.details_horizontal_border_opacity, 42);
        assert_eq!(reopened.appearance.details_vertical_border_opacity, 100);
        assert!(matches!(
            &reopened.quick_access().entries.last().unwrap().kind,
            ShortcutKind::Folder { path } if path.path() == folder
        ));
        assert_eq!(reopened.recents[0].path(), folder);
        assert_eq!(reopened.view(&folder).layout, Layout::Tiles);
        fs::write(&path, b"not settings").unwrap();
        assert_eq!(read(&path).startup, Startup::Home);
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn settings_replace_retries_when_a_reader_briefly_holds_the_file() {
        use std::{os::windows::fs::OpenOptionsExt, time::Instant};
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let root = env::temp_dir().join(format!(
            "altove-prefs-retry-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
        ));
        let path = root.join("settings.json");
        write(&path, Preferences::default()).unwrap();
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&path)
            .unwrap();
        thread::scope(|scope| {
            let save = scope.spawn(|| {
                write(
                    &path,
                    Preferences {
                        startup: Startup::ThisPc,
                        ..Preferences::default()
                    },
                )
            });
            let started = Instant::now();
            while fs::read_dir(&root).unwrap().count() < 2
                && started.elapsed() < Duration::from_secs(2)
            {
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(Duration::from_millis(20));
            drop(reader);
            save.join().unwrap().unwrap();
        });
        assert_eq!(read(&path).startup, Startup::ThisPc);
        fs::remove_file(path).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn migrates_legacy_pins_in_order_and_preserves_an_explicit_empty_tree() {
        let paths = [
            PathBuf::from(OsString::from_wide(&[0x43, 0x3a, 0x5c, 0xd800])),
            PathBuf::from(r"D:\two"),
        ];
        let legacy = serde_json::json!({
            "version": 1,
            "pins": paths.iter().map(|path| StoredPath::from_path(path)).collect::<Vec<_>>(),
        });
        let mut file: SettingsFile = serde_json::from_value(legacy.clone()).unwrap();
        file.preferences.normalize_quick_access();
        let folders = file
            .preferences
            .quick_access()
            .entries
            .iter()
            .filter_map(|item| match &item.kind {
                ShortcutKind::Folder { path } => Some(path.path()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(folders, paths);
        let saved = serde_json::to_value(file).unwrap();
        assert!(saved.get("pins").is_none());

        let mut explicit = legacy;
        explicit["quick_access"] = serde_json::json!({ "entries": [], "next_id": 42 });
        let mut file: SettingsFile = serde_json::from_value(explicit).unwrap();
        file.preferences.normalize_quick_access();
        assert!(file.preferences.quick_access().entries.is_empty());
    }
}
