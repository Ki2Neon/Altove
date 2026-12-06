use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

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
        };
        let separator = MenuEntry {
            key: MenuKey::Separator(7),
            visible: true,
        };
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
}
