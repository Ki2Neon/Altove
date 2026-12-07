use std::{
    env,
    ffi::{OsStr, OsString},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, HANDLE,
            WAIT_ABANDONED, WAIT_OBJECT_0,
        },
        System::{
            Registry::{
                HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ,
                KEY_SET_VALUE, REG_BINARY, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS,
                REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW,
                RegDeleteValueW, RegOpenKeyExW, RegQueryInfoKeyW, RegQueryValueExW, RegSetValueExW,
            },
            Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
        },
        UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify},
    },
    core::{PCWSTR, w},
};

const DIRECTORY: &str = r"Software\Classes\Directory\shell";
const DIRECTORY_OPEN: &str = r"Software\Classes\Directory\shell\open\command";
const FOLDER_OPEN: &str = r"Software\Classes\Folder\shell\open\command";
const FOLDER_EXPLORE: &str = r"Software\Classes\Folder\shell\explore\command";
const ALTOVE_VERB: &str = "Altove.Open";
const WIN_E: &str =
    r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command";
const EXPLORER_CLSID: &str = "{52205fd8-5dfb-447d-801a-d0b52f2e83e1}";
const OWNED_KEYS: [&str; 9] = [
    r"Software\Classes\Directory",
    DIRECTORY,
    r"Software\Classes\Directory\shell\Altove.Open",
    r"Software\Classes\Directory\shell\Altove.Open\command",
    r"Software\Classes\CLSID",
    r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}",
    r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell",
    r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow",
    WIN_E,
];

#[derive(Clone, Copy)]
struct ValueAt {
    key: &'static str,
    name: &'static str,
}

const DELEGATE: ValueAt = ValueAt {
    key: WIN_E,
    name: "DelegateExecute",
};
const JOURNAL: ValueAt = ValueAt {
    key: r"Software\Altove\ExplorerIntegration",
    name: "Journal",
};
const VALUES: [ValueAt; 5] = [
    // Stage the command before selecting it as the default. Restore in reverse order.
    ValueAt {
        key: OWNED_KEYS[2],
        name: "",
    },
    ValueAt {
        key: OWNED_KEYS[3],
        name: "",
    },
    ValueAt {
        key: WIN_E,
        name: "",
    },
    DELEGATE,
    ValueAt {
        key: DIRECTORY,
        name: "",
    },
];
const DIRECTORY_DEFAULT: usize = VALUES.len() - 1;
const WIN_E_COMMAND: usize = 2;
const JOURNAL_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Status {
    Unavailable,
    Disabled,
    Enabled,
    Conflict,
    NeedsRestore,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct RawValue {
    kind: u32,
    data: Vec<u8>,
}

impl RawValue {
    fn string(value: impl AsRef<OsStr>) -> Self {
        Self {
            kind: REG_SZ.0,
            data: value
                .as_ref()
                .encode_wide()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect(),
        }
    }

    fn text(&self) -> Option<String> {
        if ![REG_SZ.0, REG_EXPAND_SZ.0].contains(&self.kind) || !self.data.len().is_multiple_of(2) {
            return None;
        }
        let units: Vec<_> = self
            .data
            .chunks_exact(2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
            .collect();
        let units = units.strip_suffix(&[0]).unwrap_or(&units);
        String::from_utf16(units).ok()
    }
}

#[derive(Deserialize, Serialize)]
struct Journal {
    version: u8,
    before: [Option<RawValue>; VALUES.len()],
    applied: [RawValue; VALUES.len()],
    new_keys: [bool; OWNED_KEYS.len()],
}

pub(crate) fn status() -> Result<Status, String> {
    let user = Registry(HKEY_CURRENT_USER);
    let installed = installed_executable()?;
    if let Some(journal) = load_journal(&user)? {
        let actual = read_values(&user)?;
        let enabled = installed.is_some_and(|path| registered_values(&path) == journal.applied)
            && actual
                .iter()
                .zip(&journal.applied)
                .all(|(actual, applied)| actual.as_ref() == Some(applied));
        return Ok(if enabled {
            Status::Enabled
        } else {
            Status::NeedsRestore
        });
    }
    if installed.is_none() || !known_windows_verb()? {
        return Ok(Status::Unavailable);
    }
    Ok(
        if has_conflict(&user, &read_values(&user)?)? || merged_directory_conflict()? {
            Status::Conflict
        } else {
            Status::Disabled
        },
    )
}

pub(crate) fn set_enabled(enabled: bool) -> Result<(), String> {
    let _operation = OperationLock::acquire()?;
    let user = Registry(HKEY_CURRENT_USER);
    if !enabled {
        if let Some(journal) = load_journal(&user)? {
            let result = restore(&user, &journal);
            notify_shell();
            result?;
        }
        return Ok(());
    }
    let exe = installed_executable()?
        .ok_or("現在の Windows ユーザーに MSI でインストールした Altove が必要")?;
    if !known_windows_verb()? {
        return Err("この環境では Win+E の既定の起動先を確認できない".into());
    }
    let applied = registered_values(&exe);
    let before = read_values(&user)?;
    if let Some(journal) = load_journal(&user)? {
        if applied == journal.applied
            && before
                .iter()
                .zip(&applied)
                .all(|(actual, applied)| actual.as_ref() == Some(applied))
        {
            return Ok(());
        }
        return Err("前回の設定を復元してから有効にする".into());
    }
    if has_conflict(&user, &before)? || merged_directory_conflict()? {
        return Err("別のアプリの起動設定と競合している".into());
    }
    let result = enable(&user, before, applied);
    notify_shell();
    result
}

fn installed_executable() -> Result<Option<PathBuf>, String> {
    let installed = crate::app_icon_shell::read_install_folder()
        .map_err(|error| error.to_string())?
        .map(|folder| folder.join("altove.exe"));
    let current = env::current_exe().map_err(|error| error.to_string())?;
    Ok(installed.filter(|path| {
        path.is_absolute()
            && path
                .canonicalize()
                .ok()
                .zip(current.canonicalize().ok())
                .is_some_and(|(installed, current)| installed == current)
    }))
}

fn known_windows_verb() -> Result<bool, String> {
    let value = Registry(HKEY_LOCAL_MACHINE).read(DELEGATE)?;
    Ok(value
        .and_then(|value| value.text())
        .is_some_and(|text| text.eq_ignore_ascii_case(EXPLORER_CLSID)))
}

fn registered_values(exe: &Path) -> [RawValue; VALUES.len()] {
    let mut launch = OsString::from("\"");
    launch.push(exe);
    launch.push("\"");
    let mut folder = launch.clone();
    folder.push(" \"%1\"");
    [
        RawValue::string("Altove で開く"),
        RawValue::string(folder),
        RawValue::string(launch),
        RawValue::string(""),
        RawValue::string(ALTOVE_VERB),
    ]
}

fn has_conflict(
    user: &Registry,
    values: &[Option<RawValue>; VALUES.len()],
) -> Result<bool, String> {
    let custom_default = has_custom_default(values[DIRECTORY_DEFAULT].as_ref());
    if custom_default || values[..DIRECTORY_DEFAULT].iter().any(Option::is_some) {
        return Ok(true);
    }
    // Explicit handlers can bypass the Directory default.
    for key in [DIRECTORY_OPEN, FOLDER_OPEN, FOLDER_EXPLORE] {
        for name in ["", "DelegateExecute"] {
            if user.read(ValueAt { key, name })?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn merged_directory_conflict() -> Result<bool, String> {
    let value = Registry(HKEY_CLASSES_ROOT).read(ValueAt {
        key: r"Directory\shell",
        name: "",
    })?;
    Ok(has_custom_default(value.as_ref()))
}

fn has_custom_default(value: Option<&RawValue>) -> bool {
    value.is_some_and(|value| {
        value.text().is_none_or(|text| {
            !["", "none", "open"]
                .iter()
                .any(|name| text.eq_ignore_ascii_case(name))
        })
    })
}

fn read_values(user: &Registry) -> Result<[Option<RawValue>; VALUES.len()], String> {
    let mut values = std::array::from_fn(|_| None);
    for (value, address) in values.iter_mut().zip(VALUES) {
        *value = user.read(address)?;
    }
    Ok(values)
}

fn load_journal(user: &Registry) -> Result<Option<Journal>, String> {
    let Some(value) = user.read(JOURNAL)? else {
        return Ok(None);
    };
    if value.kind == REG_BINARY.0
        && let Ok(journal) = serde_json::from_slice::<Journal>(&value.data)
        && journal.version == JOURNAL_VERSION
    {
        return Ok(Some(journal));
    }
    Err("Explorer の復元情報を読み取れない".into())
}

fn enable(
    user: &Registry,
    before: [Option<RawValue>; VALUES.len()],
    applied: [RawValue; VALUES.len()],
) -> Result<(), String> {
    let mut new_keys = [false; OWNED_KEYS.len()];
    for (missing, path) in new_keys.iter_mut().zip(OWNED_KEYS) {
        *missing = user.open(path, KEY_READ)?.is_none();
    }
    let journal = Journal {
        version: JOURNAL_VERSION,
        before,
        applied,
        new_keys,
    };
    let data = serde_json::to_vec(&journal).map_err(|error| error.to_string())?;
    user.write(
        JOURNAL,
        &RawValue {
            kind: REG_BINARY.0,
            data,
        },
    )?;
    if let Err(error) = apply(user, &journal) {
        let rollback = restore(user, &journal);
        return Err(match rollback {
            Ok(()) => error,
            Err(rollback) => format!("{error}。元の設定を復元できない: {rollback}"),
        });
    }
    Ok(())
}

fn apply(user: &Registry, journal: &Journal) -> Result<(), String> {
    for (index, address) in VALUES.into_iter().enumerate() {
        if user.read(address)? != journal.before[index] {
            return Err("切替中に別のアプリが起動設定を変更した".into());
        }
        user.write(address, &journal.applied[index])?;
    }
    if !read_values(user)?
        .iter()
        .zip(&journal.applied)
        .all(|(actual, applied)| actual.as_ref() == Some(applied))
    {
        return Err("切替中に別のアプリが起動設定を変更した".into());
    }
    Ok(())
}

fn restore(user: &Registry, journal: &Journal) -> Result<(), String> {
    let command = user.read(VALUES[WIN_E_COMMAND])?;
    let foreign_command = command.as_ref() != Some(&journal.applied[WIN_E_COMMAND])
        && command != journal.before[WIN_E_COMMAND];
    for (index, address) in VALUES.into_iter().enumerate().rev() {
        // A different launcher can depend on the same empty DelegateExecute value.
        if foreign_command && address.key == WIN_E {
            continue;
        }
        if user.read(address)?.as_ref() == Some(&journal.applied[index]) {
            // Leave the command in place if restoring its selector fails.
            match &journal.before[index] {
                Some(value) => user.write(address, value)?,
                None => user.delete(address)?,
            }
        }
    }
    for (path, created) in OWNED_KEYS.into_iter().zip(journal.new_keys).rev() {
        if created {
            user.delete_empty(path)?;
        }
    }
    user.delete(JOURNAL)
}

fn notify_shell() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

struct OperationLock(HANDLE);

impl OperationLock {
    fn acquire() -> Result<Self, String> {
        unsafe {
            let handle = CreateMutexW(None, false, w!("Local\\Ki2Neon.Altove.ExplorerIntegration"))
                .map_err(|error| error.to_string())?;
            if matches!(
                WaitForSingleObject(handle, 0),
                WAIT_OBJECT_0 | WAIT_ABANDONED
            ) {
                Ok(Self(handle))
            } else {
                let _ = CloseHandle(handle);
                Err("Explorer の切替が別の Altove プロセスで実行中".into())
            }
        }
    }
}

impl Drop for OperationLock {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

struct Registry(HKEY);

impl Registry {
    fn open(&self, path: &str, access: REG_SAM_FLAGS) -> Result<Option<Key>, String> {
        let mut key = HKEY::default();
        let path = wide(path);
        let result =
            unsafe { RegOpenKeyExW(self.0, PCWSTR(path.as_ptr()), None, access, &mut key) };
        if matches!(result, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(None);
        }
        result.ok().map_err(|error| error.to_string())?;
        Ok(Some(Key(key)))
    }

    fn create(&self, path: &str, access: REG_SAM_FLAGS) -> Result<Key, String> {
        let mut key = HKEY::default();
        let path = wide(path);
        unsafe {
            RegCreateKeyExW(
                self.0,
                PCWSTR(path.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                access,
                None,
                &mut key,
                None,
            )
        }
        .ok()
        .map_err(|error| error.to_string())?;
        Ok(Key(key))
    }

    fn read(&self, address: ValueAt) -> Result<Option<RawValue>, String> {
        let Some(key) = self.open(address.key, KEY_READ)? else {
            return Ok(None);
        };
        let name = wide(address.name);
        let mut kind = REG_VALUE_TYPE(0);
        let mut length = 0;
        let first = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                None,
                Some(&mut length),
            )
        };
        if first == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        first.ok().map_err(|error| error.to_string())?;
        if length > 65_536 {
            return Err("Explorer のレジストリ値が大きすぎる".into());
        }
        // Use a non-null buffer for zero-length values so concurrent growth is detectable.
        let mut data = vec![0_u8; (length as usize).max(1)];
        let result = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut length),
            )
        };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if result == ERROR_MORE_DATA {
            return Err("読取り中に Explorer の設定が変更された".into());
        }
        result.ok().map_err(|error| error.to_string())?;
        data.truncate(length as usize);
        Ok(Some(RawValue { kind: kind.0, data }))
    }

    fn write(&self, address: ValueAt, value: &RawValue) -> Result<(), String> {
        let key = self.create(address.key, KEY_SET_VALUE)?;
        let name = wide(address.name);
        unsafe {
            RegSetValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                REG_VALUE_TYPE(value.kind),
                Some(&value.data),
            )
        }
        .ok()
        .map_err(|error| error.to_string())
    }

    fn delete(&self, address: ValueAt) -> Result<(), String> {
        let Some(key) = self.open(address.key, KEY_SET_VALUE)? else {
            return Ok(());
        };
        let name = wide(address.name);
        let result = unsafe { RegDeleteValueW(key.0, PCWSTR(name.as_ptr())) };
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        result.ok().map_err(|error| error.to_string())
    }

    fn delete_empty(&self, path: &str) -> Result<(), String> {
        let Some(key) = self.open(path, KEY_READ)? else {
            return Ok(());
        };
        let (mut children, mut values) = (0, 0);
        unsafe {
            RegQueryInfoKeyW(
                key.0,
                None,
                None,
                None,
                Some(&mut children),
                None,
                None,
                Some(&mut values),
                None,
                None,
                None,
                None,
            )
        }
        .ok()
        .map_err(|error| error.to_string())?;
        if children != 0 || values != 0 {
            return Ok(());
        }
        drop(key);
        let path = wide(path);
        let result = unsafe { RegDeleteKeyW(self.0, PCWSTR(path.as_ptr())) };
        if matches!(result, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(());
        }
        result.ok().map_err(|error| error.to_string())
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows::{
        Win32::{
            System::Registry::{KEY_WRITE, RegDeleteTreeW},
            UI::Shell::{ASSOCF, ASSOCSTR_COMMAND, AssocQueryStringByKeyW},
        },
        core::PWSTR,
    };

    struct Fixture {
        path: Vec<u16>,
        root: Option<Key>,
    }

    impl Fixture {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = format!(
                r"Software\AltoveExplorerIntegrationTest-{}-{nonce}",
                std::process::id()
            );
            let root = Registry(HKEY_CURRENT_USER)
                .create(&path, KEY_READ | KEY_WRITE)
                .unwrap();
            Self {
                path: wide(&path),
                root: Some(root),
            }
        }

        fn registry(&self) -> Registry {
            Registry(self.root.as_ref().unwrap().0)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            drop(self.root.take());
            // The generated key is a private test subtree, outside Software\Classes.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(self.path.as_ptr())) }
                .ok()
                .unwrap();
        }
    }

    fn test_exe() -> &'static Path {
        Path::new(r"C:\Users\名前\Altove Test\altove.exe")
    }

    #[test]
    fn registers_static_folder_command_and_restores_raw_defaults() {
        let fixture = Fixture::new();
        let user = fixture.registry();
        let mut original = RawValue::string("none");
        original.kind = REG_EXPAND_SZ.0;
        user.write(VALUES[DIRECTORY_DEFAULT], &original).unwrap();
        let before = read_values(&user).unwrap();
        assert!(!has_conflict(&user, &before).unwrap());
        enable(&user, before, registered_values(test_exe())).unwrap();

        let journal = load_journal(&user).unwrap().unwrap();
        for (actual, expected) in read_values(&user).unwrap().iter().zip(&journal.applied) {
            assert_eq!(actual.as_ref(), Some(expected));
        }
        let directory = user.open(OWNED_KEYS[0], KEY_READ).unwrap().unwrap();
        let mut command = [0_u16; 512];
        let mut length = command.len() as u32;
        unsafe {
            AssocQueryStringByKeyW(
                ASSOCF(0),
                ASSOCSTR_COMMAND,
                directory.0,
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                &mut length,
            )
        }
        .ok()
        .unwrap();
        assert_eq!(
            String::from_utf16(&command[..length as usize - 1]).unwrap(),
            r#""C:\Users\名前\Altove Test\altove.exe" "%1""#,
        );
        assert_eq!(
            user.read(VALUES[2]).unwrap().unwrap().text().unwrap(),
            r#""C:\Users\名前\Altove Test\altove.exe""#
        );
        assert_eq!(
            user.read(DELEGATE).unwrap().unwrap().text().as_deref(),
            Some("")
        );

        restore(&user, &journal).unwrap();
        restore(&user, &journal).unwrap();
        assert!(load_journal(&user).unwrap().is_none());
        assert_eq!(
            user.read(VALUES[DIRECTORY_DEFAULT]).unwrap(),
            Some(original)
        );
        assert!(user.read(DELEGATE).unwrap().is_none());
        assert!(user.open(WIN_E, KEY_READ).unwrap().is_none());
        assert!(user.open(OWNED_KEYS[5], KEY_READ).unwrap().is_none());
    }

    #[test]
    fn interrupted_enabling_restores_owned_values_and_keeps_external_change() {
        let fixture = Fixture::new();
        let user = fixture.registry();
        let before = read_values(&user).unwrap();
        // Simulate a competing writer between preflight and the commit of the two launch paths.
        let external = RawValue::string("external-launcher.exe");
        user.write(VALUES[2], &external).unwrap();
        assert!(enable(&user, before, registered_values(test_exe())).is_err());
        assert!(load_journal(&user).unwrap().is_none());
        assert_eq!(user.read(VALUES[2]).unwrap(), Some(external));
        assert!(user.open(OWNED_KEYS[0], KEY_READ).unwrap().is_none());
        assert!(user.read(VALUES[DIRECTORY_DEFAULT]).unwrap().is_none());
        assert!(has_conflict(&user, &read_values(&user).unwrap()).unwrap());
    }

    #[test]
    fn disabling_leaves_later_choice_and_unrelated_values_intact() {
        let fixture = Fixture::new();
        let user = fixture.registry();
        enable(
            &user,
            read_values(&user).unwrap(),
            registered_values(test_exe()),
        )
        .unwrap();
        let other = RawValue::string("ThirdParty.Open");
        let unrelated = ValueAt {
            key: WIN_E,
            name: "ThirdPartySetting",
        };
        user.write(VALUES[DIRECTORY_DEFAULT], &other).unwrap();
        user.write(unrelated, &other).unwrap();
        restore(&user, &load_journal(&user).unwrap().unwrap()).unwrap();
        assert_eq!(
            user.read(VALUES[DIRECTORY_DEFAULT]).unwrap().as_ref(),
            Some(&other)
        );
        assert_eq!(user.read(unrelated).unwrap().as_ref(), Some(&other));
        assert!(user.read(VALUES[2]).unwrap().is_none());
        assert!(user.read(DELEGATE).unwrap().is_none());
        assert!(load_journal(&user).unwrap().is_none());
    }

    #[test]
    fn disabling_preserves_the_delegate_of_a_different_win_e_launcher() {
        let fixture = Fixture::new();
        let user = fixture.registry();
        enable(
            &user,
            read_values(&user).unwrap(),
            registered_values(test_exe()),
        )
        .unwrap();
        let other = RawValue::string("ThirdParty.exe");
        user.write(VALUES[WIN_E_COMMAND], &other).unwrap();
        restore(&user, &load_journal(&user).unwrap().unwrap()).unwrap();
        assert_eq!(user.read(VALUES[WIN_E_COMMAND]).unwrap(), Some(other));
        assert_eq!(user.read(DELEGATE).unwrap(), Some(RawValue::string("")));
        assert!(user.read(VALUES[DIRECTORY_DEFAULT]).unwrap().is_none());
        assert!(load_journal(&user).unwrap().is_none());
    }
}
