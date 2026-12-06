use std::borrow::Cow;

use gpui::{AssetSource, Pixels, Result, Rgba, SharedString, Styled, Svg, svg};
use md_icons::outlined;

macro_rules! icons {
    ($($variant:ident => $name:literal, $asset:ident;)*) => {
        #[derive(Clone, Copy)]
        pub(crate) enum Icon {
            $($variant,)*
        }

        impl Icon {
            const ALL: &'static [Self] = &[$(Self::$variant,)*];

            fn path(self) -> &'static str {
                match self {
                    $(Self::$variant => concat!("material-symbols/", $name, ".svg"),)*
                }
            }

            fn bytes(self) -> &'static [u8] {
                match self {
                    $(Self::$variant => outlined::$asset.as_bytes(),)*
                }
            }
        }
    };
}

icons! {
    Add => "add", ICON_ADD;
    ArrowDown => "arrow_downward", ICON_ARROW_DOWNWARD;
    ArrowLeft => "arrow_back", ICON_ARROW_BACK;
    ArrowRight => "arrow_forward", ICON_ARROW_FORWARD;
    ArrowUp => "arrow_upward", ICON_ARROW_UPWARD;
    Check => "check", ICON_CHECK;
    ChevronRight => "chevron_right", ICON_CHEVRON_RIGHT;
    Close => "close", ICON_CLOSE;
    Computer => "computer", ICON_COMPUTER;
    Delete => "delete", ICON_DELETE;
    Description => "description", ICON_DESCRIPTION;
    ExpandMore => "expand_more", ICON_EXPAND_MORE;
    Folder => "folder", ICON_FOLDER;
    FolderAdd => "create_new_folder", ICON_CREATE_NEW_FOLDER;
    Home => "home", ICON_HOME;
    Hourglass => "hourglass_top", ICON_HOURGLASS_TOP;
    Network => "schema", ICON_SCHEMA;
    Palette => "palette", ICON_PALETTE;
    Pin => "push_pin", ICON_PUSH_PIN;
    Refresh => "refresh", ICON_REFRESH;
    Remove => "remove", ICON_REMOVE;
    Search => "search", ICON_SEARCH;
    Settings => "settings", ICON_SETTINGS;
}

pub(crate) fn icon(symbol: Icon, size: Pixels, tint: Rgba) -> Svg {
    svg()
        .path(symbol.path())
        .size(size)
        .flex_shrink_0()
        .text_color(tint)
}

pub(crate) struct MaterialAssets;

impl AssetSource for MaterialAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(Icon::ALL
            .iter()
            .find(|icon| icon.path() == path)
            .map(|icon| Cow::Borrowed(icon.bytes())))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let directory = path.trim_end_matches('/');
        if !directory.is_empty() && directory != "material-symbols" {
            return Ok(Vec::new());
        }
        Ok(Icon::ALL.iter().map(|icon| icon.path().into()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_icons_resolve_to_unique_borrowed_svg_assets() {
        let assets = MaterialAssets;
        let paths = assets.list("material-symbols/").unwrap();
        assert_eq!(paths.len(), Icon::ALL.len());
        let mut seen = std::collections::HashSet::new();
        for icon in Icon::ALL {
            assert!(seen.insert(icon.path()));
            assert!(paths.iter().any(|path| path.as_ref() == icon.path()));
            let Some(Cow::Borrowed(bytes)) = assets.load(icon.path()).unwrap() else {
                panic!("missing SVG at {}", icon.path());
            };
            assert!(bytes.starts_with(b"<svg"), "{}", icon.path());
            assert!(bytes.windows(5).any(|window| window == b"<path"));
        }
    }

    #[test]
    fn unknown_and_foreign_asset_paths_are_ignored() {
        let assets = MaterialAssets;
        for invalid in [
            "",
            "core/folder.svg",
            "material-symbols/missing.svg",
            "material-symbols/folder.svg/extra",
        ] {
            assert!(assets.load(invalid).unwrap().is_none());
        }
        assert!(assets.list("material-symbols-extra").unwrap().is_empty());
    }
}
