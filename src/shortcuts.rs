use std::collections::{BTreeMap, HashSet};

use gpui::Keystroke;
use serde::{Deserialize, Deserializer, Serialize};

use crate::input;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Command {
    Back,
    Forward,
    Parent,
    Refresh,
    ChooseFolder,
    FocusAddress,
    FocusSearch,
    Settings,
    ToggleNavigationPane,
    ToggleDetailsPane,
    TogglePreviewPane,
    NewTab,
    NewWindow,
    MergeWindows,
    CloseTab,
    NextTab,
    PreviousTab,
    Activate,
    Down,
    Up,
    ExtendDown,
    ExtendUp,
    First,
    Last,
    SelectAll,
    ClearSelection,
    NewFolder,
    Rename,
    Copy,
    Cut,
    Paste,
    Delete,
    DeletePermanently,
    ContextMenu,
    Properties,
    OpenParent,
    Restore,
    EmptyRecycleBin,
    MapNetworkDrive,
    DisconnectNetworkDrive,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Window,
    Rows,
}

impl Scope {
    pub(crate) fn context(self) -> &'static str {
        match self {
            Self::Window => "Altove",
            Self::Rows => "AltoveRows",
        }
    }
}

pub(crate) struct ShortcutSpec {
    pub(crate) command: Command,
    pub(crate) label: &'static str,
    pub(crate) scope: Scope,
    defaults: &'static [&'static str],
}

const fn spec(
    command: Command,
    label: &'static str,
    scope: Scope,
    defaults: &'static [&'static str],
) -> ShortcutSpec {
    ShortcutSpec {
        command,
        label,
        scope,
        defaults,
    }
}

use Command::*;
use Scope::{Rows, Window};

pub(crate) const SHORTCUTS: &[ShortcutSpec] = &[
    spec(Back, "戻る", Window, &["alt-left"]),
    spec(Forward, "進む", Window, &["alt-right"]),
    spec(Parent, "上の階層へ", Window, &["alt-up"]),
    spec(Refresh, "更新", Window, &["f5"]),
    spec(ChooseFolder, "フォルダーを選択", Window, &["ctrl-o"]),
    spec(
        FocusAddress,
        "アドレスバーに移動",
        Window,
        &["ctrl-l", "alt-d"],
    ),
    spec(FocusSearch, "検索欄に移動", Window, &["ctrl-f", "ctrl-e"]),
    spec(Settings, "設定を開く", Window, &["ctrl-,"]),
    spec(NewTab, "新しいタブ", Window, &["ctrl-t"]),
    spec(NewWindow, "新しいウィンドウ", Window, &["ctrl-n"]),
    spec(MergeWindows, "ウィンドウを統合", Window, &["ctrl-shift-m"]),
    spec(CloseTab, "タブを閉じる", Window, &["ctrl-w"]),
    spec(NextTab, "次のタブ", Window, &["ctrl-tab"]),
    spec(PreviousTab, "前のタブ", Window, &["ctrl-shift-tab"]),
    spec(NewFolder, "新しいフォルダー", Rows, &["ctrl-shift-n"]),
    spec(Activate, "選択項目を開く", Rows, &["enter"]),
    spec(Up, "上の項目を選択", Rows, &["up"]),
    spec(Down, "下の項目を選択", Rows, &["down"]),
    spec(ExtendUp, "選択範囲を上に拡張", Rows, &["shift-up"]),
    spec(ExtendDown, "選択範囲を下に拡張", Rows, &["shift-down"]),
    spec(First, "先頭の項目を選択", Rows, &["home"]),
    spec(Last, "末尾の項目を選択", Rows, &["end"]),
    spec(SelectAll, "すべて選択", Rows, &["ctrl-a"]),
    spec(ClearSelection, "選択を解除", Rows, &["escape"]),
    spec(Rename, "名前を変更", Rows, &["f2"]),
    spec(Copy, "コピー", Rows, &["ctrl-c"]),
    spec(Cut, "切り取り", Rows, &["ctrl-x"]),
    spec(Paste, "貼り付け", Rows, &["ctrl-v"]),
    spec(Delete, "削除", Rows, &["delete"]),
    spec(DeletePermanently, "完全に削除", Rows, &["shift-delete"]),
    spec(
        ContextMenu,
        "右クリックメニューを開く",
        Rows,
        &["shift-f10", "menu"],
    ),
    spec(Properties, "プロパティを開く", Rows, &["alt-enter"]),
];

pub(crate) const COPY_PATH_KEY: &str = "ctrl-shift-c";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub(crate) struct KeyboardShortcuts(BTreeMap<Command, Vec<String>>);

impl KeyboardShortcuts {
    pub(crate) fn is_default(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn is_custom(&self, command: Command) -> bool {
        self.0.contains_key(&command)
    }

    pub(crate) fn keys(&self, command: Command) -> impl Iterator<Item = &str> + '_ {
        let (custom, defaults) = match self.0.get(&command) {
            Some(keys) => (keys.as_slice(), &[][..]),
            None => (
                &[][..],
                shortcut(command).map_or(&[][..], |spec| spec.defaults),
            ),
        };
        custom
            .iter()
            .map(String::as_str)
            .chain(defaults.iter().copied())
    }

    pub(crate) fn set(&mut self, spec: &ShortcutSpec, keys: Vec<String>) -> Result<(), String> {
        validate(spec, &keys)?;
        if let Some(label) = self.conflicting_command(spec.command, &keys) {
            return Err(format!("「{label}」に割り当て済みのキー"));
        }
        if keys
            .iter()
            .map(String::as_str)
            .eq(spec.defaults.iter().copied())
        {
            self.0.remove(&spec.command);
        } else {
            self.0.insert(spec.command, keys);
        }
        Ok(())
    }

    pub(crate) fn reset(&mut self, spec: &ShortcutSpec) -> Result<(), String> {
        self.set(
            spec,
            spec.defaults.iter().map(|key| (*key).to_owned()).collect(),
        )
    }

    fn conflicting_command(&self, command: Command, keys: &[String]) -> Option<&'static str> {
        SHORTCUTS.iter().find_map(|other| {
            (command != other.command
                && self
                    .keys(other.command)
                    .any(|key| keys.iter().any(|candidate| candidate == key)))
            .then_some(other.label)
        })
    }
}

impl<'de> Deserialize<'de> for KeyboardShortcuts {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let serde_json::Value::Object(entries) = serde_json::Value::deserialize(deserializer)?
        else {
            return Ok(Self::default());
        };
        let mut shortcuts = Self::default();
        for (id, keys) in entries {
            let command = serde_json::from_value(serde_json::Value::String(id)).ok();
            if let (Some(spec), Ok(keys)) = (
                command.and_then(shortcut),
                serde_json::from_value::<Vec<String>>(keys),
            ) && validate(spec, &keys).is_ok()
                && !keys
                    .iter()
                    .map(String::as_str)
                    .eq(spec.defaults.iter().copied())
            {
                shortcuts.0.insert(spec.command, keys);
            }
        }
        // Restoring a default can expose another conflict. Repeat until the effective keymap is valid.
        loop {
            let conflicts: Vec<_> = shortcuts
                .0
                .iter()
                .filter_map(|(&command, keys)| {
                    shortcuts
                        .conflicting_command(command, keys)
                        .map(|_| command)
                })
                .collect();
            if conflicts.is_empty() {
                return Ok(shortcuts);
            }
            for command in conflicts {
                shortcuts.0.remove(&command);
            }
        }
    }
}

pub(crate) fn shortcut(command: Command) -> Option<&'static ShortcutSpec> {
    SHORTCUTS.iter().find(|spec| spec.command == command)
}

fn validate(spec: &ShortcutSpec, keys: &[String]) -> Result<(), &'static str> {
    let mut seen = HashSet::new();
    for key in keys {
        let stroke = Keystroke::parse(key).map_err(|_| "このキーは登録できない")?;
        let mut chars = stroke.key.chars();
        let printable = chars
            .next()
            .is_some_and(|c| !c.is_whitespace() && !c.is_control())
            && chars.next().is_none();
        let function_key = stroke.key.strip_prefix('f').is_some_and(|number| {
            number
                .parse::<u8>()
                .is_ok_and(|n| (1..=24).contains(&n) && n.to_string() == number)
        });
        let named_key = matches!(
            stroke.key.as_str(),
            "space"
                | "backspace"
                | "enter"
                | "tab"
                | "up"
                | "down"
                | "right"
                | "left"
                | "home"
                | "end"
                | "pageup"
                | "pagedown"
                | "back"
                | "forward"
                | "escape"
                | "insert"
                | "delete"
                | "menu"
        );
        if !(printable || function_key || named_key) || &stroke.unparse() != key {
            return Err("このキーは登録できない");
        }
        if key == COPY_PATH_KEY {
            return Err("「パスをコピー」に割り当て済みのキー");
        }
        let mods = stroke.modifiers;
        if spec.scope == Window
            && (((printable || stroke.key == "space")
                && !(mods.control || mods.alt || mods.platform))
                || input::has_editing_binding(key)
                || matches!(key.as_str(), "tab" | "shift-tab"))
        {
            return Err("入力欄で使うキー。修飾キーを組み合わせるか、別のキーを押す");
        }
        if !seen.insert(key) {
            return Err("この操作に割り当て済みのキー");
        }
    }
    Ok(())
}

pub(crate) fn display_key(key: &str) -> String {
    let Ok(stroke) = Keystroke::parse(key) else {
        return key.to_owned();
    };
    let mods = stroke.modifiers;
    let mut label = String::new();
    for (pressed, name) in [
        (mods.control, "Ctrl+"),
        (mods.alt, "Alt+"),
        (mods.shift, "Shift+"),
        (mods.platform, "Win+"),
        (mods.function, "Fn+"),
    ] {
        if pressed {
            label.push_str(name);
        }
    }
    match stroke.key.as_str() {
        "escape" => label.push_str("Esc"),
        "pageup" => label.push_str("Page Up"),
        "pagedown" => label.push_str("Page Down"),
        key => {
            let mut chars = key.chars();
            if let Some(first) = chars.next() {
                label.extend(first.to_uppercase());
                label.push_str(chars.as_str());
            }
        }
    }
    label
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json, to_value};

    use super::*;
    use crate::prefs::Preferences;

    #[test]
    fn legacy_preferences_retain_default_bindings_and_omit_unset_overrides() {
        let prefs: Preferences = from_value(json!({ "show_hidden": true })).unwrap();
        assert!(prefs.show_hidden);
        assert_eq!(
            prefs
                .keyboard_shortcuts
                .keys(FocusAddress)
                .collect::<Vec<_>>(),
            ["ctrl-l", "alt-d"]
        );
        assert_eq!(
            prefs
                .keyboard_shortcuts
                .keys(ContextMenu)
                .collect::<Vec<_>>(),
            ["shift-f10", "menu"]
        );
        assert!(to_value(prefs).unwrap().get("keyboard_shortcuts").is_none());
    }

    #[test]
    fn rejects_invalid_and_conflicting_bindings_without_changing_the_assignment() {
        let refresh = shortcut(Refresh).unwrap();
        let mut shortcuts = KeyboardShortcuts::default();
        for invalid in [
            "",
            "f25",
            "ctrl-F4",
            "ctrl-f ctrl-k",
            "ctrl-c",
            "tab",
            "shift-tab",
            "x",
            "ctrl-t",
            COPY_PATH_KEY,
        ] {
            assert!(
                shortcuts.set(refresh, vec![invalid.into()]).is_err(),
                "{invalid}"
            );
        }
        assert!(
            shortcuts
                .set(refresh, vec!["f8".into(), "f8".into()])
                .is_err()
        );
        assert_eq!(shortcuts.keys(Refresh).collect::<Vec<_>>(), ["f5"]);
    }

    #[test]
    fn decodes_valid_overrides_even_when_other_entries_are_invalid_or_conflicting() {
        let shortcuts: KeyboardShortcuts = from_value(json!({
            "forward": ["f8"],
            "refresh": ["ctrl-t"],
            "new_tab": ["ctrl-x"],
            "cut": ["f2"],
            "new_window": null,
            "copy": ["ctrl-c", "ctrl-c"],
            "future_command": ["f9"]
        }))
        .unwrap();
        assert_eq!(to_value(shortcuts).unwrap(), json!({ "forward": ["f8"] }));
        let invalid: KeyboardShortcuts = from_value(json!([42])).unwrap();
        assert!(invalid.is_default());
    }

    #[test]
    fn disable_survives_round_trip_and_reset_restores_default_aliases() {
        let focus_address = shortcut(FocusAddress).unwrap();
        let mut shortcuts = KeyboardShortcuts::default();
        shortcuts.set(focus_address, Vec::new()).unwrap();
        assert!(shortcuts.is_custom(FocusAddress));
        let stored = to_value(&shortcuts).unwrap();
        assert_eq!(stored, json!({ "focus_address": [] }));

        let mut restored: KeyboardShortcuts = from_value(stored).unwrap();
        assert_eq!(restored.keys(FocusAddress).count(), 0);
        let refresh = shortcut(Refresh).unwrap();
        restored.set(refresh, vec!["ctrl-l".into()]).unwrap();
        assert!(restored.reset(focus_address).is_err());
        assert_eq!(restored.keys(FocusAddress).count(), 0);

        restored.reset(refresh).unwrap();
        restored.reset(focus_address).unwrap();
        assert!(restored.is_default());
        assert_eq!(
            restored.keys(FocusAddress).collect::<Vec<_>>(),
            ["ctrl-l", "alt-d"]
        );
    }
}
