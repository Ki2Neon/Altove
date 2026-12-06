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
};

use serde::{Deserialize, Serialize};
use windows::{
    Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
    core::PCWSTR,
};

use crate::theme::Theme;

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

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextMenuStyle {
    WindowsClassic,
    AltoveWindows,
    #[default]
    #[serde(other)]
    Altove,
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
pub struct ColumnPrefs {
    pub column: Column,
    pub width: u16,
    pub visible: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default)]
pub struct ViewPrefs {
    pub layout: Layout,
    pub columns: Vec<ColumnPrefs>,
    pub sort: Column,
    pub descending: bool,
    pub group: GroupBy,
    pub compact: bool,
}

impl Default for ViewPrefs {
    fn default() -> Self {
        Self {
            layout: Layout::Details,
            columns: vec![
                ColumnPrefs {
                    column: Column::Name,
                    width: 380,
                    visible: true,
                },
                ColumnPrefs {
                    column: Column::Modified,
                    width: 166,
                    visible: true,
                },
                ColumnPrefs {
                    column: Column::Kind,
                    width: 125,
                    visible: true,
                },
                ColumnPrefs {
                    column: Column::Size,
                    width: 102,
                    visible: true,
                },
                ColumnPrefs {
                    column: Column::Created,
                    width: 166,
                    visible: false,
                },
            ],
            sort: Column::Name,
            descending: false,
            group: GroupBy::None,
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
            prefs.width = prefs.width.clamp(48, 2048);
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Appearance {
    pub font_family: Option<String>,
    pub text_size: u8,
    pub min_text_size: u8,
    pub narrow: NarrowMode,
    pub smooth_wheel: bool,
    pub pane_widths: PaneWidths,
    pub items: BTreeMap<String, DisplayMode>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            font_family: None,
            text_size: 14,
            min_text_size: 10,
            narrow: NarrowMode::Stop,
            smooth_wheel: false,
            pane_widths: PaneWidths::default(),
            items: BTreeMap::new(),
        }
    }
}

impl Appearance {
    pub fn normalize_font(&mut self) {
        self.text_size = self.text_size.clamp(10, 28);
        self.min_text_size = self.min_text_size.clamp(8, self.text_size);
    }

    pub fn item_mode(&self, key: &str) -> DisplayMode {
        self.items.get(key).copied().unwrap_or_default()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    #[serde(deserialize_with = "read_theme")]
    pub theme: Theme,
    pub appearance: Appearance,
    pub context_menu: ContextMenuStyle,
    pub startup: Startup,
    pub last_folder: Option<StoredPath>,
    pub default_view: ViewPrefs,
    pub single_click: bool,
    pub checkboxes: bool,
    pub right_drag_window: bool,
    pub show_extensions: bool,
    pub show_hidden: bool,
    pub show_system: bool,
    pub sidebar: bool,
    pub details: bool,
    pub preview: bool,
    pub show_recents: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quick_access: Option<QuickAccess>,
    #[serde(rename = "pins", skip_serializing)]
    legacy_pins: Vec<StoredPath>,
    pub recents: Vec<StoredPath>,
    folder_views: Vec<FolderView>,
}

fn read_theme<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Theme, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            appearance: Appearance::default(),
            context_menu: ContextMenuStyle::Altove,
            startup: Startup::Home,
            last_folder: None,
            default_view: ViewPrefs::default(),
            single_click: false,
            checkboxes: false,
            right_drag_window: false,
            show_extensions: false,
            show_hidden: false,
            show_system: false,
            sidebar: true,
            details: false,
            preview: false,
            show_recents: true,
            quick_access: Some(QuickAccess::default()),
            legacy_pins: Vec::new(),
            recents: Vec::new(),
            folder_views: Vec::new(),
        }
    }
}

impl Preferences {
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
        let preferences = path.as_deref().map(read).unwrap_or_default();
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
    preferences.appearance.normalize_font();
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
        // Both paths are NUL-terminated and the temporary file is in the destination directory.
        unsafe {
            MoveFileExW(
                PCWSTR(source.as_ptr()),
                PCWSTR(destination.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        }
        .map_err(io::Error::other)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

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
        assert_eq!(legacy.preferences.appearance.min_text_size, 10);
        assert!(!legacy.preferences.appearance.smooth_wheel);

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
        assert!(settings.preferences.single_click);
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
            assert_eq!(settings.preferences.theme, Theme::System);
            assert_eq!(settings.preferences.startup, Startup::ThisPc);
            assert!(settings.preferences.show_hidden);
        }
    }

    #[test]
    fn every_theme_has_a_distinct_persisted_value() {
        let mut seen = std::collections::HashSet::new();
        for theme in Theme::ALL {
            let json = serde_json::to_string(&theme).unwrap();
            assert_eq!(serde_json::from_str::<Theme>(&json).unwrap(), theme);
            assert!(seen.insert(json));
        }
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
        preferences.theme = Theme::Dracula;
        preferences.right_drag_window = true;
        store.save(&preferences);
        drop(store);
        let reopened = read(&path);
        assert_eq!(reopened.startup, Startup::ThisPc);
        assert_eq!(reopened.theme, Theme::Dracula);
        assert!(reopened.right_drag_window);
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
