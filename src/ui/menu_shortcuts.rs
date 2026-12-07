use gpui::{Context, Keystroke, Modifiers, SharedString, Window};

use super::{Choice, Command, Control, Explorer, Options, ShellChoice};

const COMMANDS: &[(Command, char, &str)] = &[
    (Command::Refresh, 'E', "F5"),
    (Command::NewFolder, 'N', "Ctrl+Shift+N"),
    (Command::Properties, 'R', "Alt+Enter"),
    (Command::Copy, 'C', "Ctrl+C"),
    (Command::Cut, 'X', "Ctrl+X"),
    (Command::Paste, 'P', "Ctrl+V"),
    (Command::Rename, 'M', "F2"),
    (Command::Delete, 'D', "Delete"),
    (Command::DeletePermanently, 'D', "Shift+Delete"),
];

pub(super) fn local_keys(control: &Control) -> (Option<char>, Option<&'static str>) {
    match control {
        Control::Command(Command::Activate) | Control::OpenLocation(_) => (Some('O'), None),
        Control::Command(command) => COMMANDS
            .iter()
            .find(|(candidate, _, _)| candidate == command)
            .map_or((None, None), |&(_, letter, shortcut)| {
                (Some(letter), Some(shortcut))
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
        Control::CopyPath => (Some('A'), Some("Ctrl+Shift+C")),
        Control::Settings(true) => (Some('I'), Some("Ctrl+,")),
        Control::CloseTab(_) => (Some('W'), Some("Ctrl+W")),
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

pub(super) fn local_caption(
    title: SharedString,
    control: &Control,
) -> (SharedString, Option<usize>, Option<&'static str>) {
    let (letter, shortcut) = local_keys(control);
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

fn matches(choice: &Choice, key: &Keystroke, accelerators: bool) -> bool {
    let (mnemonic, shortcut) = match &choice.control {
        Control::ShellChoice(ShellChoice::Action {
            shortcut, mnemonic, ..
        }) => (
            mnemonic.and_then(|offset| choice.title.get(offset..)?.chars().next()),
            shortcut.as_ref().map(|shortcut| shortcut.as_ref()),
        ),
        _ => local_keys(&choice.control),
    };
    if accelerators {
        shortcut.is_some_and(|shortcut| accelerator_matches(shortcut, key))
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
            let rows = choices
                .iter()
                .enumerate()
                .filter_map(|(index, choice)| {
                    if !pane.host.row_on_page(index) || !matches(choice, key, accelerators) {
                        return None;
                    }
                    matches_key = true;
                    choice.enabled.then_some(index)
                })
                .collect::<Vec<_>>();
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
        matches_key
            || COMMANDS
                .iter()
                .any(|&(_, _, shortcut)| accelerator_matches(shortcut, key))
            || ["Ctrl+Shift+C", "Ctrl+,", "Ctrl+W"]
                .into_iter()
                .any(|shortcut| accelerator_matches(shortcut, key))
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
}
