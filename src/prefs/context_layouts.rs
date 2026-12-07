use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{Appearance, DisplayMode};

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum MenuSurface {
    #[default]
    Selection,
    Background,
    Recycle,
}

impl MenuSurface {
    pub(crate) const ALL: [Self; 3] = [Self::Selection, Self::Background, Self::Recycle];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Selection => "選択項目",
            Self::Background => "空白部分",
            Self::Recycle => "ごみ箱の項目",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum MenuProfile {
    #[default]
    Altove,
    Combined,
}

impl MenuProfile {
    pub(crate) const ALL: [Self; 2] = [Self::Altove, Self::Combined];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Altove => "Altove",
            Self::Combined => "Altove＋Windows",
        }
    }

    fn key(self, surface: MenuSurface) -> &'static str {
        use MenuSurface::{Background, Recycle, Selection};
        match (self, surface) {
            (Self::Altove, Selection) => "altove_selection",
            (Self::Altove, Background) => "altove_background",
            (Self::Altove, Recycle) => "altove_recycle",
            (Self::Combined, Selection) => "combined_selection",
            (Self::Combined, Background) => "combined_background",
            (Self::Combined, Recycle) => "combined_recycle",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MenuKey {
    Altove(String),
    Windows(String),
    WindowsGroup,
    Separator(u32),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct MenuEntry {
    pub key: MenuKey,
    pub visible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_mode: Option<DisplayMode>,
}

impl MenuEntry {
    pub(crate) fn new(key: MenuKey) -> Self {
        Self {
            key,
            visible: true,
            display_mode: None,
        }
    }

    pub(crate) fn mode(&self, appearance: &Appearance) -> DisplayMode {
        if !self.visible {
            return DisplayMode::Hidden;
        }
        self.display_mode.unwrap_or_else(|| match &self.key {
            MenuKey::Altove(key) => match appearance.item_mode(key) {
                DisplayMode::Hidden => DisplayMode::Both,
                mode => mode,
            },
            _ => DisplayMode::Both,
        })
    }

    pub(crate) fn set_mode(&mut self, mode: DisplayMode) {
        self.visible = mode != DisplayMode::Hidden;
        self.display_mode = Some(mode);
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct ContextLayouts(BTreeMap<String, Vec<MenuEntry>>);

impl ContextLayouts {
    pub(crate) fn get(&self, profile: MenuProfile, surface: MenuSurface) -> Option<&[MenuEntry]> {
        self.0.get(profile.key(surface)).map(Vec::as_slice)
    }

    pub(crate) fn set(
        &mut self,
        profile: MenuProfile,
        surface: MenuSurface,
        entries: Vec<MenuEntry>,
    ) {
        self.0.insert(profile.key(surface).into(), entries);
    }

    pub(crate) fn reset(&mut self, profile: MenuProfile, surface: MenuSurface) {
        self.0.remove(profile.key(surface));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_and_surfaces_persist_independently() {
        let mut layouts = ContextLayouts::default();
        let hidden = MenuEntry {
            key: MenuKey::Windows("properties".into()),
            visible: false,
            display_mode: None,
        };
        let separator = MenuEntry::new(MenuKey::Separator(7));
        layouts.set(
            MenuProfile::Combined,
            MenuSurface::Selection,
            vec![hidden.clone()],
        );
        layouts.set(
            MenuProfile::Altove,
            MenuSurface::Recycle,
            vec![separator.clone()],
        );
        let encoded = serde_json::to_vec(&layouts).unwrap();
        let mut restored: ContextLayouts = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(
            restored.get(MenuProfile::Combined, MenuSurface::Selection),
            Some([hidden].as_slice())
        );
        assert_eq!(
            restored.get(MenuProfile::Altove, MenuSurface::Recycle),
            Some([separator].as_slice())
        );
        assert!(
            restored
                .get(MenuProfile::Altove, MenuSurface::Selection)
                .is_none()
        );
        restored.reset(MenuProfile::Combined, MenuSurface::Selection);
        assert!(
            restored
                .get(MenuProfile::Combined, MenuSurface::Selection)
                .is_none()
        );
        assert!(
            restored
                .get(MenuProfile::Altove, MenuSurface::Recycle)
                .is_some()
        );
    }

    #[test]
    fn legacy_menu_visibility_and_new_display_mode_round_trip() {
        let mut appearance = Appearance::default();
        appearance.set_item_mode("menu:open", DisplayMode::Hidden);
        let legacy = r#"{"key":{"altove":"menu:open"},"visible":true}"#;
        let mut row: MenuEntry = serde_json::from_str(legacy).unwrap();
        assert_eq!(row.mode(&appearance), DisplayMode::Both);
        row.set_mode(DisplayMode::TextOnly);
        let row: MenuEntry = serde_json::from_str(&serde_json::to_string(&row).unwrap()).unwrap();
        assert_eq!(row.mode(&appearance), DisplayMode::TextOnly);
        let hidden: MenuEntry =
            serde_json::from_str(r#"{"key":{"windows":"properties"},"visible":false}"#).unwrap();
        assert_eq!(hidden.mode(&appearance), DisplayMode::Hidden);
    }
}
