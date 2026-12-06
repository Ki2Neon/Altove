use std::collections::HashSet;

use crate::prefs::{
    DisplayMode,
    context_layouts::{MenuEntry, MenuKey, MenuProfile, MenuSurface},
};

use super::{Choice, Control, Explorer, MenuFallback, ShellPopup};

const SELECTION: &[&[&str]] = &[
    &["open", "open-tab", "open-parent", "reveal"],
    &["cut", "copy", "paste-into", "copy-path"],
    &[
        "rename",
        "quick-access-add",
        "quick-access-remove",
        "properties",
    ],
    &["delete"],
];
const BACKGROUND: &[&[&str]] = &[
    &["show-view", "show-sort", "show-group"],
    &["new-folder", "paste", "refresh"],
    &["properties", "settings"],
];
const RECYCLE: &[&[&str]] = &[
    &["restore", "properties"],
    &["delete-permanently", "empty-bin"],
    &[
        "show-view",
        "show-sort",
        "show-group",
        "new-folder",
        "paste",
        "refresh",
        "settings",
    ],
];

fn defaults(profile: MenuProfile, surface: MenuSurface) -> Vec<MenuEntry> {
    let groups = match surface {
        MenuSurface::Selection => SELECTION,
        MenuSurface::Background => BACKGROUND,
        MenuSurface::Recycle => RECYCLE,
    };
    let mut entries = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        if index != 0 {
            entries.push(MenuEntry {
                key: MenuKey::Separator(index as u32),
                visible: true,
            });
        }
        entries.extend(group.iter().map(|key| MenuEntry {
            key: MenuKey::Altove(format!("menu:{key}")),
            visible: true,
        }));
    }
    entries.push(MenuEntry {
        key: MenuKey::Separator(groups.len() as u32),
        visible: true,
    });
    if profile == MenuProfile::Combined {
        entries.push(MenuEntry {
            key: MenuKey::WindowsGroup,
            visible: true,
        });
    }
    entries.push(MenuEntry {
        key: MenuKey::Altove("menu:windows-menu".into()),
        visible: true,
    });
    entries
}

pub(super) fn entries_with_defaults(
    profile: MenuProfile,
    surface: MenuSurface,
    saved: Option<&[MenuEntry]>,
) -> Vec<MenuEntry> {
    let default = defaults(profile, surface);
    let Some(saved) = saved else { return default };
    let mut keys = HashSet::new();
    let mut entries = saved
        .iter()
        .filter(|entry| keys.insert(entry.key.clone()))
        .cloned()
        .collect::<Vec<_>>();
    // A newly introduced command is usable immediately. User separators, including their removal,
    // are explicit and are never merged back from defaults.
    entries.extend(default.into_iter().filter(|entry| {
        !matches!(entry.key, MenuKey::Separator(_)) && keys.insert(entry.key.clone())
    }));
    entries
}

impl Explorer {
    pub(super) fn popup_divider() -> Choice {
        Choice::new("", Control::ShellChoice(super::ShellChoice::Divider)).if_enabled(false)
    }

    pub(super) fn layout_context_choices(
        &self,
        fallback: &MenuFallback,
        windows: Option<&ShellPopup>,
    ) -> Vec<Choice> {
        let source_order = fallback.windows_only
            || windows
                .and_then(|popup| popup.content.as_ref())
                .is_some_and(|content| content.title.is_some());
        if source_order {
            let mut choices = Vec::new();
            if let Some(windows) = windows {
                Self::append_windows_choices(&mut choices, windows, &[]);
                if (windows.failed
                    || windows
                        .content
                        .as_ref()
                        .is_some_and(|content| content.omitted))
                    && self.has_windows_menu_target()
                {
                    choices.push(Self::popup_divider());
                    choices.push(
                        Choice::new("Windows の元のメニュー", Control::WindowsMenu).force_visible(),
                    );
                }
            }
            return Self::clean_context_choices(choices);
        }

        let profile = if fallback.themed {
            MenuProfile::Combined
        } else {
            MenuProfile::Altove
        };
        let prefs = self.settings.0.0.borrow();
        let saved = prefs.context_layouts.get(profile, fallback.surface);
        let explicit = saved.unwrap_or_default().to_vec();
        let layout = entries_with_defaults(profile, fallback.surface, saved);
        drop(prefs);
        let mut altove = self.context_choices(fallback);
        let mut visible_keys = HashSet::new();
        altove.retain_mut(|choice| {
            if let Some(key) = choice.control.display_key() {
                let key = MenuKey::Altove(key);
                if let Some(entry) = explicit.iter().find(|entry| entry.key == key) {
                    choice.force_visible = entry.visible;
                    return entry.visible && visible_keys.insert(key);
                }
                visible_keys.insert(key) && self.choice_mode(choice) != DisplayMode::Hidden
            } else {
                self.choice_mode(choice) != DisplayMode::Hidden
            }
        });
        let mut native = Vec::new();
        if let Some(windows) = windows {
            let count = altove.len();
            let explicit_shell_keys = explicit
                .iter()
                .filter_map(|row| match &row.key {
                    MenuKey::Windows(key) => Some(key.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            Self::append_windows_choices(&mut altove, windows, &explicit_shell_keys);
            native = altove.split_off(count);
            if (windows.failed
                || windows
                    .content
                    .as_ref()
                    .is_some_and(|content| content.omitted))
                && !altove
                    .iter()
                    .any(|choice| matches!(choice.control, Control::WindowsMenu))
                && self.has_windows_menu_target()
            {
                native.push(Self::popup_divider());
                native.push(
                    Choice::new("Windows の元のメニュー", Control::WindowsMenu).force_visible(),
                );
            }
        }
        let mut ordered = Vec::new();
        let mut group = None;
        for row in layout {
            match row.key {
                MenuKey::Separator(_) if row.visible => ordered.push(Self::popup_divider()),
                MenuKey::Altove(key) if row.visible => {
                    if let Some(index) = altove
                        .iter()
                        .position(|choice| choice.control.display_key().as_deref() == Some(&key))
                    {
                        ordered.push(altove.remove(index));
                    }
                }
                MenuKey::Windows(key) => {
                    if let Some(index) = native
                        .iter()
                        .position(|choice| choice.native_key.as_deref() == Some(&key))
                    {
                        let choice = native.remove(index);
                        if row.visible {
                            ordered.push(choice);
                        }
                    }
                }
                MenuKey::WindowsGroup if row.visible => group = Some(ordered.len()),
                _ => {}
            }
        }
        if let Some(group) = group {
            ordered.splice(group..group, native);
        } else {
            ordered.extend(
                native
                    .into_iter()
                    .filter(|choice| matches!(choice.control, Control::WindowsMenu)),
            );
        }
        ordered.extend(altove);
        Self::clean_context_choices(ordered)
    }

    fn clean_context_choices(choices: Vec<Choice>) -> Vec<Choice> {
        let mut clean = Vec::with_capacity(choices.len());
        for choice in choices {
            if !Self::is_shell_divider(&choice)
                || clean
                    .last()
                    .is_some_and(|previous| !Self::is_shell_divider(previous))
            {
                clean.push(choice);
            }
        }
        if clean.last().is_some_and(Self::is_shell_divider) {
            clean.pop();
        }
        clean
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_order_persists_visibility_and_does_not_restore_deleted_separators() {
        let hidden = MenuEntry {
            key: MenuKey::Altove("menu:open".into()),
            visible: false,
        };
        let shell = MenuEntry {
            key: MenuKey::Windows("open".into()),
            visible: true,
        };
        let saved = [shell.clone(), hidden.clone(), shell.clone()];
        let entries =
            entries_with_defaults(MenuProfile::Combined, MenuSurface::Selection, Some(&saved));
        assert_eq!(entries[0], shell);
        assert_eq!(entries[1], hidden);
        assert!(
            !entries
                .iter()
                .any(|entry| matches!(entry.key, MenuKey::Separator(_)))
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.key == shell.key)
                .count(),
            1
        );
    }
}
