use std::borrow::Cow;

use gpui::{
    AssetSource, Canvas, Pixels, Result, Rgba, SharedString, Styled, Svg, canvas, rgb, svg,
};
use md_icons::outlined;

use crate::app_icon_art::{APP_ICON_SCALE, Colors};

const FOLDER_FILL_PATH: &str = "material-symbols/folder-filled.svg";

macro_rules! icons {
    ($($variant:ident => $name:literal, $asset:ident;)*) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
    AccountTree => "account_tree", ICON_ACCOUNT_TREE;
    Add => "add", ICON_ADD;
    AddLink => "add_link", ICON_ADD_LINK;
    ArrowDown => "arrow_downward", ICON_ARROW_DOWNWARD;
    ArrowLeft => "arrow_back", ICON_ARROW_BACK;
    ArrowRight => "arrow_forward", ICON_ARROW_FORWARD;
    ArrowUp => "arrow_upward", ICON_ARROW_UPWARD;
    Block => "block", ICON_BLOCK;
    Calendar => "calendar_today", ICON_CALENDAR_TODAY;
    Category => "category", ICON_CATEGORY;
    Check => "check", ICON_CHECK;
    Checkbox => "check_box", ICON_CHECK_BOX;
    ChevronRight => "chevron_right", ICON_CHEVRON_RIGHT;
    Close => "close", ICON_CLOSE;
    Computer => "computer", ICON_COMPUTER;
    Copy => "content_copy", ICON_CONTENT_COPY;
    CropSquare => "crop_square", ICON_CROP_SQUARE;
    Cut => "content_cut", ICON_CONTENT_CUT;
    Delete => "delete", ICON_DELETE;
    DeleteForever => "delete_forever", ICON_DELETE_FOREVER;
    DensitySmall => "density_small", ICON_DENSITY_SMALL;
    Description => "description", ICON_DESCRIPTION;
    DockLeft => "dock_to_left", ICON_DOCK_TO_LEFT;
    DragIndicator => "drag_indicator", ICON_DRAG_INDICATOR;
    Edit => "edit", ICON_EDIT;
    ExpandMore => "expand_more", ICON_EXPAND_MORE;
    FilterNone => "filter_none", ICON_FILTER_NONE;
    Folder => "folder", ICON_FOLDER;
    FolderAdd => "create_new_folder", ICON_CREATE_NEW_FOLDER;
    FolderOpen => "folder_open", ICON_FOLDER_OPEN;
    Grid => "grid_view", ICON_GRID_VIEW;
    Home => "home", ICON_HOME;
    Hourglass => "hourglass_top", ICON_HOURGLASS_TOP;
    Info => "info", ICON_INFO;
    Link => "link", ICON_LINK;
    LinkOff => "link_off", ICON_LINK_OFF;
    Network => "schema", ICON_SCHEMA;
    OpenNew => "open_in_new", ICON_OPEN_IN_NEW;
    Palette => "palette", ICON_PALETTE;
    Paste => "content_paste", ICON_CONTENT_PASTE;
    Pin => "push_pin", ICON_PUSH_PIN;
    Preview => "preview", ICON_PREVIEW;
    Refresh => "refresh", ICON_REFRESH;
    Remove => "remove", ICON_REMOVE;
    Restore => "restore_from_trash", ICON_RESTORE_FROM_TRASH;
    Search => "search", ICON_SEARCH;
    Settings => "settings", ICON_SETTINGS;
    Sort => "sort", ICON_SORT;
    SortByName => "sort_by_alpha", ICON_SORT_BY_ALPHA;
    Tab => "tab", ICON_TAB;
    TabDuplicate => "tab_duplicate", ICON_TAB_DUPLICATE;
    TabMove => "tab_move", ICON_TAB_MOVE;
    TableRows => "table_rows", ICON_TABLE_ROWS;
    Unpin => "keep_off", ICON_KEEP_OFF;
    Usage => "data_usage", ICON_DATA_USAGE;
    ViewColumn => "view_column", ICON_VIEW_COLUMN;
    ViewList => "view_list", ICON_VIEW_LIST;
    ViewModule => "view_module", ICON_VIEW_MODULE;
    VisibilityOff => "visibility_off", ICON_VISIBILITY_OFF;
    Window => "window", ICON_WINDOW;
    Workspaces => "workspaces", ICON_WORKSPACES;
}

pub(crate) fn icon(symbol: Icon, size: Pixels, tint: Rgba) -> Svg {
    svg()
        .path(symbol.path())
        .size(size)
        .flex_shrink_0()
        .text_color(tint)
}

pub(super) fn app_icon(size: Pixels, colors: Colors) -> Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let bounds = bounds.dilate(size * ((APP_ICON_SCALE - 1.0) / 2.0));
            for (path, value) in [
                (FOLDER_FILL_PATH, colors.fill),
                (Icon::Folder.path(), colors.outline),
            ] {
                let _ = window.paint_svg(
                    bounds,
                    path.into(),
                    Default::default(),
                    rgb(value).into(),
                    cx,
                );
            }
        },
    )
    .size(size)
    .flex_shrink_0()
}

pub(super) fn action_icon(symbol: Icon, size: Pixels) -> Canvas<()> {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            // GPUI's Svg takes a fixed tint, but action buttons change their text color live.
            let _ = window.paint_svg(
                bounds,
                symbol.path().into(),
                Default::default(),
                window.text_style().color,
                cx,
            );
        },
    )
    .size(size)
    .flex_shrink_0()
}

pub(crate) struct MaterialAssets;

impl AssetSource for MaterialAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == FOLDER_FILL_PATH {
            return Ok(Some(Cow::Borrowed(
                outlined::filled::ICON_FOLDER.as_bytes(),
            )));
        }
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
        Ok(Icon::ALL
            .iter()
            .map(|icon| icon.path().into())
            .chain([FOLDER_FILL_PATH.into()])
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_icons_resolve_to_unique_borrowed_svg_assets() {
        let assets = MaterialAssets;
        let paths = assets.list("material-symbols/").unwrap();
        assert_eq!(paths.len(), Icon::ALL.len() + 1);
        let mut seen = std::collections::HashSet::new();
        for path in Icon::ALL
            .iter()
            .map(|icon| icon.path())
            .chain([FOLDER_FILL_PATH])
        {
            assert!(seen.insert(path));
            assert!(paths.iter().any(|asset| asset.as_ref() == path));
            let Some(Cow::Borrowed(bytes)) = assets.load(path).unwrap() else {
                panic!("missing SVG at {path}");
            };
            assert!(bytes.starts_with(b"<svg"), "{path}");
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
