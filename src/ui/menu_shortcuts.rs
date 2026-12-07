use gpui::{Context, KeybindingKeystroke, Keystroke, Modifiers, SharedString, Window};

use crate::shortcuts::{COPY_PATH_KEY, KeyboardShortcuts, display_key};

use super::{Choice, Command, Control, Explorer, Options, ShellChoice};

const COMMANDS: &[(Command, char)] = &[
    (Command::Refresh, 'E'),
    (Command::NewFolder, 'N'),
    (Command::Properties, 'R'),
    (Command::Copy, 'C'),
    (Command::Cut, 'X'),
    (Command::Paste, 'P'),
    (Command::Rename, 'M'),
    (Command::Delete, 'D'),
    (Command::DeletePermanently, 'D'),
];

fn local_shortcut(control: &Control) -> (Option<char>, Option<Command>) {
    match control {
        Control::Command(Command::Activate) | Control::OpenLocation(_) => (Some('O'), None),
        Control::Command(command) => COMMANDS
            .iter()
            .find(|(candidate, _)| candidate == command)
            .map_or((None, None), |&(command, letter)| {
                (Some(letter), Some(command))
            }),
        Control::Show(options, _) => (
            Some(match options {
                Options::View => 'V',
                Options::Sort => 'S',
                Options::Group => 'G',
                Options::Columns => 'L',
            }),
            None,
        ),
        Control::OpenTab(_) => (Some('T'), None),
        Control::OpenParent => (Some('U'), None),
        Control::Reveal(_) => (Some('E'), None),
        Control::CopyPath => (Some('A'), None),
        Control::Settings(true) => (Some('I'), Some(Command::Settings)),
        Control::CloseTab(_) => (Some('W'), Some(Command::CloseTab)),
        Control::CloseOtherTabs(_) => (Some('H'), None),
        Control::DuplicateTab(_) => (Some('B'), None),
        Control::MoveTab(_) => (Some('M'), None),
        Control::QuickAccessAdd(_) | Control::QuickAccessRemove(_) => (Some('Q'), None),
        Control::Restore => (Some('U'), None),
        Control::EmptyBin => (Some('B'), None),
        Control::WindowsMenu => (Some('W'), None),
        _ => (None, None),
    }
}

fn local_keys<'a>(
    control: &'a Control,
    command: Option<Command>,
    shortcuts: &'a KeyboardShortcuts,
) -> impl Iterator<Item = &'a str> {
    command
        .into_iter()
        .flat_map(move |command| shortcuts.keys(command))
        .filter(|key| Keystroke::parse(key).is_ok_and(|key| popup_navigation_key(&key).is_none()))
        .chain(matches!(control, Control::CopyPath).then_some(COPY_PATH_KEY))
}

pub(super) fn popup_navigation_key(key: &Keystroke) -> Option<&str> {
    let modifiers = key.modifiers;
    (!modifiers.control
        && !modifiers.alt
        && !modifiers.platform
        && !modifiers.function
        && matches!(
            key.key.as_str(),
            "right" | "left" | "escape" | "enter" | "up" | "down" | "home" | "end"
        ))
    .then_some(key.key.as_str())
}

pub(super) fn local_caption(
    title: SharedString,
    control: &Control,
    shortcuts: &KeyboardShortcuts,
) -> (SharedString, Option<usize>, Option<SharedString>) {
    let (letter, command) = local_shortcut(control);
    let shortcut = local_keys(control, command, shortcuts)
        .next()
        .map(|key| display_key(key).into());
    if let Some(letter) = letter {
        let mnemonic = title.len() + 2;
        (
            format!("{title} ({letter})").into(),
            Some(mnemonic),
            shortcut,
        )
    } else {
        (title, None, shortcut)
    }
}

fn accelerator_matches(text: &str, keystroke: &Keystroke) -> bool {
    let text = text.trim();
    let (modifiers, key) = if let Some(modifiers) = text.strip_suffix("++") {
        (Some(modifiers), "+")
    } else {
        text.rsplit_once('+')
            .map_or((None, text), |(mods, key)| (Some(mods), key))
    };
    let mut expected = Modifiers::default();
    if let Some(modifiers) = modifiers {
        for modifier in modifiers.split('+') {
            match modifier.trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => expected.control = true,
                "alt" => expected.alt = true,
                "shift" => expected.shift = true,
                "win" | "windows" => expected.platform = true,
                _ => return false,
            }
        }
    }
    let key = key.trim().to_ascii_lowercase();
    let key = match key.as_str() {
        "del" => "delete",
        "ins" => "insert",
        "esc" => "escape",
        "return" => "enter",
        "pgup" | "page up" => "pageup",
        "pgdn" | "page down" => "pagedown",
        key => key,
    };
    !key.is_empty() && keystroke.modifiers == expected && keystroke.key.eq_ignore_ascii_case(key)
}

fn mnemonic_matches(key: char, keystroke: &Keystroke) -> bool {
    let modifiers = keystroke.modifiers;
    !modifiers.control
        && !modifiers.platform
        && !modifiers.function
        && [Some(keystroke.key.as_str()), keystroke.key_char.as_deref()]
            .into_iter()
            .flatten()
            .any(|text| {
                let mut chars = text.chars();
                chars
                    .next()
                    .is_some_and(|candidate| candidate.to_lowercase().eq(key.to_lowercase()))
                    && chars.next().is_none()
            })
}

fn configured_key_matches(text: &str, key: &Keystroke) -> bool {
    Keystroke::parse(text)
        .map(KeybindingKeystroke::from_keystroke)
        .is_ok_and(|binding| key.should_match(&binding))
}

fn matches(
    choice: &Choice,
    key: &Keystroke,
    accelerators: bool,
    shortcuts: &KeyboardShortcuts,
) -> bool {
    if let Control::ShellChoice(ShellChoice::Action {
        shortcut, mnemonic, ..
    }) = &choice.control
    {
        return if accelerators {
            shortcut
                .as_ref()
                .is_some_and(|shortcut| accelerator_matches(shortcut, key))
        } else {
            mnemonic
                .and_then(|offset| choice.title.get(offset..)?.chars().next())
                .is_some_and(|letter| mnemonic_matches(letter, key))
        };
    }
    let (mnemonic, command) = local_shortcut(&choice.control);
    if accelerators {
        local_keys(&choice.control, command, shortcuts)
            .any(|shortcut| configured_key_matches(shortcut, key))
    } else {
        mnemonic.is_some_and(|letter| mnemonic_matches(letter, key))
    }
}

fn cycle(matches: &[usize], focused: Option<usize>) -> Option<usize> {
    focused
        .and_then(|focused| matches.iter().copied().find(|row| *row > focused))
        .or_else(|| matches.first().copied())
}

impl Explorer {
    pub(in crate::ui) fn handle_popup_shortcut(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(popup) = &self.popup else {
            return false;
        };
        let depth = popup.cascade.active;
        let pane = popup.cascade.pane(depth);
        let choices = self.cascade_choices(popup, depth);
        let mut matches_key = false;
        for accelerators in [true, false] {
            let rows = {
                let prefs = self.settings.0.0.borrow();
                choices
                    .iter()
                    .enumerate()
                    .filter_map(|(index, choice)| {
                        if !pane.host.row_on_page(index)
                            || !matches(choice, key, accelerators, &prefs.keyboard_shortcuts)
                        {
                            return None;
                        }
                        matches_key = true;
                        choice.enabled.then_some(index)
                    })
                    .collect::<Vec<_>>()
            };
            if rows.is_empty() {
                continue;
            }
            if let [row] = rows.as_slice() {
                let control = choices[*row].control.clone();
                self.popup.as_mut().unwrap().cascade.pane_mut(depth).focused = Some(*row);
                self.activate_cascade_choice(depth, control, true, window, cx);
            } else if let Some(next) = cycle(&rows, pane.focused) {
                self.close_submenus(depth, cx);
                self.popup.as_mut().unwrap().cascade.pane_mut(depth).focused = Some(next);
            }
            return true;
        }
        // Avoid dispatching an unavailable or hidden row's shortcut against the background view.
        let prefs = self.settings.0.0.borrow();
        matches_key
            || COMMANDS
                .iter()
                .map(|&(command, _)| command)
                .chain([Command::Settings, Command::CloseTab])
                .flat_map(|command| prefs.keyboard_shortcuts.keys(command))
                .chain([COPY_PATH_KEY])
                .any(|shortcut| configured_key_matches(shortcut, key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_key_uses_case_insensitive_character_and_chords_match_exact_modifiers() {
        let key = |text: &str| Keystroke::parse(text).unwrap();
        assert!(mnemonic_matches('É', &key("é")));
        assert!(mnemonic_matches('V', &key("alt-v")));
        assert!(!mnemonic_matches('V', &key("ctrl-v")));
        assert!(accelerator_matches("Shift + Del", &key("shift-delete")));
        assert!(accelerator_matches("Ctrl+Shift+C", &key("ctrl-shift-c")));
        assert!(!accelerator_matches("Ctrl+C", &key("ctrl-shift-c")));
        assert!(!accelerator_matches("Unsupported+A", &key("a")));
        assert_eq!(cycle(&[1, 4], Some(1)), Some(4));
        assert_eq!(cycle(&[1, 4], Some(4)), Some(1));
        assert_eq!(cycle(&[], Some(4)), None);
    }

    #[test]
    fn local_accelerators_match_gpui_keys_and_keep_their_mnemonics() {
        let mut shortcuts = KeyboardShortcuts::default();
        let key = |text: &str| Keystroke::parse(text).unwrap();
        let settings = Choice::new("設定", Control::Settings(true));
        assert!(matches(&settings, &key("ctrl-,"), true, &shortcuts));
        assert!(!matches(&settings, &key("ctrl-shift-,"), true, &shortcuts));
        assert!(matches(&settings, &key("alt-i"), false, &shortcuts));

        let copy_path = Choice::new("パスをコピー", Control::CopyPath);
        assert!(matches(&copy_path, &key("ctrl-shift-c"), true, &shortcuts));
        assert!(!matches(&copy_path, &key("ctrl-c"), true, &shortcuts));

        let open = Choice::new("開く", Control::Command(Command::Activate));
        assert!(!matches(&open, &key("enter"), true, &shortcuts));
        assert!(matches(&open, &key("alt-o"), false, &shortcuts));

        let refresh = crate::shortcuts::shortcut(Command::Refresh).unwrap();
        let refresh_choice = Choice::new("更新", Control::Command(Command::Refresh));
        shortcuts
            .set(refresh, vec!["f8".into(), "ctrl-1".into()])
            .unwrap();
        let (_, _, caption) = local_caption("更新".into(), &refresh_choice.control, &shortcuts);
        assert_eq!(caption.as_ref().map(SharedString::as_ref), Some("F8"));
        assert!(matches(&refresh_choice, &key("f8"), true, &shortcuts));
        assert!(matches(&refresh_choice, &key("ctrl-1"), true, &shortcuts));
        assert!(!matches(&refresh_choice, &key("f5"), true, &shortcuts));
        shortcuts.set(refresh, Vec::new()).unwrap();
        assert!(!matches(&refresh_choice, &key("f8"), true, &shortcuts));
        assert!(matches(&refresh_choice, &key("alt-e"), false, &shortcuts));
    }
}
