use std::path::PathBuf;

use crate::prefs::{Column, DisplayMode, GroupBy, Layout};

use super::super::layout::TOOLBAR_COMMANDS;
use super::{Choice, Command, Control, Explorer, Location, MenuAnchor, Options, Toggle};

impl Control {
    pub(super) fn display_key(&self) -> Option<String> {
        let key = match self {
            Self::Command(Command::Activate) => "open",
            Self::Command(Command::Properties) => "properties",
            Self::Command(Command::DeletePermanently) => "delete-permanently",
            Self::Command(command) => TOOLBAR_COMMANDS
                .iter()
                .find_map(|(candidate, key, _, _)| (command == candidate).then_some(*key))?,
            Self::WindowsMenu => "windows-menu",
            Self::Show(Options::View, _) => "show-view",
            Self::Show(Options::Sort, _) => "show-sort",
            Self::Show(Options::Group, _) => "show-group",
            Self::Show(Options::Columns, _) => "show-columns",
            Self::Settings(true) => "settings",
            Self::Layout(Layout::Details) => "view-details",
            Self::Layout(Layout::List) => "view-list",
            Self::Layout(Layout::IconsSmall) => "view-icons-small",
            Self::Layout(Layout::IconsMedium) => "view-icons-medium",
            Self::Layout(Layout::IconsLarge) => "view-icons-large",
            Self::Layout(Layout::IconsExtraLarge) => "view-icons-extra-large",
            Self::Layout(Layout::Tiles) => "view-tiles",
            Self::Layout(Layout::Content) => "view-content",
            Self::Sort(column) => return Some(format!("menu:sort-{}", column_key(*column))),
            Self::SortRelevance => "sort-relevance",
            Self::ColumnVisible(column) => {
                return Some(format!("menu:column-{}", column_key(*column)));
            }
            Self::Descending(false) => "ascending",
            Self::Descending(true) => "descending",
            Self::Group(GroupBy::None) => "group-none",
            Self::Group(GroupBy::Name) => "group-name",
            Self::Group(GroupBy::Kind) => "group-kind",
            Self::Group(GroupBy::Modified) => "group-modified",
            Self::Group(GroupBy::Created) => "group-created",
            Self::Group(GroupBy::Size) => "group-size",
            Self::GroupDescending(false) => "group-ascending",
            Self::GroupDescending(true) => "group-descending",
            Self::Compact => "compact",
            Self::Toggle(Toggle::Sidebar) => "sidebar",
            Self::Toggle(Toggle::Details) => "details-pane",
            Self::Toggle(Toggle::Preview) => "preview-pane",
            Self::Toggle(Toggle::Extensions) => "extensions",
            Self::Toggle(Toggle::Hidden) => "hidden-files",
            Self::Toggle(Toggle::Checkboxes) => "checkboxes",
            Self::OpenParent => "open-parent",
            Self::Reveal(_) => "reveal",
            Self::OpenTab(_) => "open-tab",
            Self::CopyPath => "copy-path",
            Self::PasteInto(_) => "paste-into",
            Self::QuickAccessAdd(_) => "quick-access-add",
            Self::QuickAccessRemove(_) => "quick-access-remove",
            Self::Restore => "restore",
            Self::EmptyBin => "empty-bin",
            Self::CloseTab(_) => "close-tab",
            Self::DuplicateTab(_) => "duplicate-tab",
            Self::MoveTab(_) => "move-tab",
            _ => return None,
        };
        Some(format!("menu:{key}"))
    }
}

fn column_key(column: Column) -> &'static str {
    match column {
        Column::Name => "name",
        Column::Kind => "kind",
        Column::Modified => "modified",
        Column::Created => "created",
        Column::Size => "size",
    }
}

impl Explorer {
    pub(super) fn choice_mode(&self, choice: &Choice) -> DisplayMode {
        if let Some(mode) = choice.display_mode {
            return mode;
        }
        let mode = choice
            .control
            .display_key()
            .map_or(DisplayMode::Both, |key| {
                self.settings.0.0.borrow().appearance.item_mode(&key)
            });
        if choice.force_visible && mode == DisplayMode::Hidden {
            DisplayMode::Both
        } else {
            mode
        }
    }

    pub(super) fn menu_display_items(&self) -> Vec<(String, String)> {
        let anchor = MenuAnchor::Pointer(gpui::Point::default());
        let mut items = Vec::new();
        for (options, group) in [
            (Options::View, "表示"),
            (Options::Sort, "並べ替え"),
            (Options::Group, "グループ化"),
            (Options::Columns, "列の設定"),
        ] {
            items.extend(
                self.option_choices(options, anchor)
                    .into_iter()
                    .filter_map(|choice| {
                        Some((
                            choice.control.display_key()?,
                            format!("{group} · {}", choice.title),
                        ))
                    }),
            );
        }
        for (control, title) in [
            (Control::Show(Options::View, anchor), "表示"),
            (Control::Show(Options::Sort, anchor), "並べ替え"),
            (Control::Show(Options::Group, anchor), "グループ化"),
            (Control::Command(Command::Refresh), "更新"),
            (Control::Command(Command::NewFolder), "新しいフォルダー"),
            (Control::Command(Command::Paste), "貼り付け"),
            (Control::Command(Command::Properties), "プロパティ"),
            (Control::Settings(true), "設定"),
            (Control::Command(Command::Activate), "開く"),
            (Control::OpenTab(Location::Home), "新しいタブで開く"),
            (Control::OpenParent, "親フォルダーを開く"),
            (Control::Reveal(PathBuf::new()), "エクスプローラーで表示"),
            (
                Control::QuickAccessAdd(PathBuf::new()),
                "クイックアクセスに追加",
            ),
            (Control::QuickAccessRemove(0), "クイックアクセスから削除"),
            (Control::PasteInto(PathBuf::new()), "フォルダーに貼り付け"),
            (Control::CopyPath, "パスをコピー"),
            (Control::Command(Command::Copy), "コピー"),
            (Control::Command(Command::Cut), "切り取り"),
            (Control::Command(Command::Rename), "名前の変更"),
            (Control::Command(Command::Delete), "削除"),
            (Control::Command(Command::DeletePermanently), "完全に削除"),
            (Control::Restore, "元に戻す"),
            (Control::EmptyBin, "ごみ箱を空にする"),
            (Control::WindowsMenu, "Windows の元のメニュー"),
            (Control::DuplicateTab(0), "タブを複製"),
            (Control::MoveTab(0), "別のウィンドウに移動"),
            (Control::CloseTab(0), "タブを閉じる"),
        ] {
            if let Some(key) = control.display_key() {
                items.push((key, title.to_owned()));
            }
        }
        items
    }
}
