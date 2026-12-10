use std::{cell::Cell, ops::RangeInclusive, rc::Rc};

use gpui::{
    AnyElement, Bounds, ClickEvent, Context, Div, Entity, FocusHandle, Keystroke, Modifiers,
    MouseButton, MouseMoveEvent, Pixels, ScrollHandle, Stateful, Window, deferred, div, point,
    prelude::*, px,
};

use crate::{
    explorer_integration::{self, Status as ExplorerIntegrationStatus},
    input::{Input, InputEvent},
    prefs::{
        AddressClick, Column, ColumnPrefs, ContextMenuStyle, DisplayMode, NarrowMode, OpenClick,
        Preferences, Startup, ViewPrefs,
        context_layouts::{MenuKey, MenuProfile, MenuSurface},
    },
    search::{
        self, DEFAULT_DISK_INDEX_GIB, INDEX_MEMORY_PRESETS_MIB, MAX_DISK_INDEX_GIB, SearchBackend,
    },
    shortcuts::{Command, KeyboardShortcuts, SHORTCUTS, Scope, display_key, shortcut},
    theme::{self, ColorTheme, Role, Theme, ThemeChoice, ThemeKind, color, scrim},
    ui::{
        MftSetting, action_style, bind_shortcuts,
        icons::{Icon, action_icon, icon},
        layout::{LabelTooltip, TOOLBAR_COMMANDS, TOOLBAR_EXTRA, installed_font_families},
        marquee::blank_click,
        scrolling::{WheelState, scrollbars_with_wheel},
        search_panel::{CacheClear, StoredSearchIndex},
    },
};

use super::{
    Choice, Control, Explorer, LAYOUTS, Toggle, column_label, context_layout::menu_entries,
    layout_label,
};

#[path = "app_icon_settings.rs"]
mod app_icon_settings;
pub(super) use app_icon_settings::AppIconAction;
use app_icon_settings::AppIconEditor;

#[path = "theme_editor.rs"]
mod theme_editor;
use theme_editor::ThemeEditor;

pub(in crate::ui) struct SettingsPanel {
    query: Entity<Input>,
    focus: FocusHandle,
    category: Category,
    scroll: ScrollHandle,
    wheel: WheelState,
    font_picker: bool,
    fonts: Option<Vec<String>>,
    item_mode_anchor: Option<ItemModeKey>,
    item_mode_paint: Option<ItemModePaint>,
    advanced_display: bool,
    app_icon: AppIconEditor,
    theme_editor: Option<ThemeEditor>,
    theme_delete: Option<u64>,
    shortcut_focus: FocusHandle,
    shortcut_edit: Option<ShortcutEdit>,
    shortcut_error: Option<(Command, String)>,
}

struct ExplorerIntegrationState {
    status: Result<ExplorerIntegrationStatus, String>,
    error: Option<String>,
}

impl gpui::Global for ExplorerIntegrationState {}

#[derive(Clone)]
pub(super) enum ShortcutControl {
    Record(Command, Option<String>),
    Remove,
    Cancel,
    Reset(Command),
}

#[derive(Clone)]
struct ShortcutEdit {
    command: Command,
    key: Option<String>,
}

#[derive(Clone)]
pub(super) struct ItemModeRow {
    pub(super) keys: Rc<[ItemModeKey]>,
    pub(super) index: usize,
}

#[derive(Clone, Eq, PartialEq)]
pub(super) enum ItemModeKey {
    Appearance(String),
    Menu(MenuProfile, MenuSurface, MenuKey),
}

impl ItemModeRow {
    fn key(&self) -> &ItemModeKey {
        &self.keys[self.index]
    }

    fn range_from(&self, anchor: Option<&ItemModeKey>) -> RangeInclusive<usize> {
        let first = anchor
            .and_then(|key| self.keys.iter().position(|visible| visible == key))
            .unwrap_or(self.index);
        first.min(self.index)..=first.max(self.index)
    }
}

struct ItemModePaint {
    mode: DisplayMode,
    last: ItemModeKey,
    changed: bool,
}

impl SettingsPanel {
    pub(in crate::ui) fn new(window: &mut Window, cx: &mut Context<Explorer>) -> Self {
        let query = cx.new(|cx| Input::new("設定を検索", cx));
        cx.subscribe_in(&query, window, Explorer::settings_search_event)
            .detach();
        let shortcut_focus = cx.focus_handle();
        cx.on_focus_out(&shortcut_focus, window, |this, _, _, cx| {
            if this.settings_panel.shortcut_edit.is_some() {
                this.settings_panel.clear_shortcut_edit();
                cx.notify();
            }
        })
        .detach();
        Self {
            query,
            focus: cx.focus_handle(),
            category: Category::Interaction,
            scroll: ScrollHandle::new(),
            wheel: WheelState::default(),
            font_picker: false,
            fonts: None,
            item_mode_anchor: None,
            item_mode_paint: None,
            advanced_display: false,
            app_icon: AppIconEditor::new(window, cx),
            theme_editor: None,
            theme_delete: None,
            shortcut_focus,
            shortcut_edit: None,
            shortcut_error: None,
        }
    }

    fn reset_scroll(&self) {
        self.wheel.cancel_animation();
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    fn clear_query(&mut self, cx: &mut Context<Explorer>) {
        self.clear_shortcut_edit();
        self.query
            .update(cx, |input, cx| input.set(String::new(), cx));
        self.reset_scroll();
    }

    fn clear_shortcut_edit(&mut self) {
        self.shortcut_edit = None;
        self.shortcut_error = None;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Category {
    Interaction,
    Display,
    Theme,
    Toolbar,
    ContextMenu,
    Places,
    KeyboardShortcuts,
    Search,
}

impl Category {
    const ALL: [Self; 8] = [
        Self::Interaction,
        Self::Display,
        Self::Theme,
        Self::Toolbar,
        Self::ContextMenu,
        Self::Places,
        Self::KeyboardShortcuts,
        Self::Search,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Interaction => "操作",
            Self::KeyboardShortcuts => "キーボードショートカット",
            Self::Display => "表示",
            Self::Theme => "テーマ",
            Self::Toolbar => "ツールバー",
            Self::ContextMenu => "右クリック",
            Self::Places => "場所と履歴",
            Self::Search => "検索",
        }
    }

    fn search_terms(self) -> &'static str {
        match self {
            Self::Interaction => "interaction behavior",
            Self::KeyboardShortcuts => "keyboard shortcut hotkey キー割り当て",
            Self::Display => "view display ファイル表示",
            Self::Theme => "appearance style 外観",
            Self::Toolbar => "toolbar 項目の表示",
            Self::ContextMenu => "context menu コンテキストメニュー right click",
            Self::Places => "places history",
            Self::Search => "search index ファイル内 検索 索引",
        }
    }
}

struct Filter {
    category: Category,
    words: Vec<String>,
}

impl Filter {
    fn new(category: Category, query: &str) -> Self {
        Self {
            category,
            words: normalize(query)
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        }
    }

    fn searching(&self) -> bool {
        !self.words.is_empty()
    }

    fn includes(&self, category: Category, fields: &[&str]) -> bool {
        if !self.searching() {
            return self.category == category;
        }
        let haystack = normalize(
            &fields
                .iter()
                .copied()
                .chain([category.title(), category.search_terms()])
                .collect::<Vec<_>>()
                .join(" "),
        );
        self.words.iter().all(|word| haystack.contains(word))
    }

    fn themes(&self, kind: ThemeKind) -> impl Iterator<Item = (usize, Theme)> + '_ {
        Theme::ALL
            .into_iter()
            .enumerate()
            .filter(move |(_, theme)| {
                theme.kind() == kind
                    && self.includes(
                        Category::Theme,
                        &[
                            theme.label(),
                            theme.search_terms(),
                            "テーマ 配色 theme color palette",
                        ],
                    )
            })
    }

    fn menu_styles(&self) -> impl Iterator<Item = (usize, ContextMenuStyle, &'static str)> + '_ {
        [
            (ContextMenuStyle::Altove, "Altove（テーマに連動）", "themed"),
            (
                ContextMenuStyle::WindowsClassic,
                "Windows クラシック（Windows の外観）",
                "classic native shell ネイティブ",
            ),
            (
                ContextMenuStyle::AltoveWindows,
                "Altove＋Windows（テーマに連動）",
                "themed windows combined shell 統合",
            ),
            (
                ContextMenuStyle::WindowsThemed,
                "Windows（テーマに連動）",
                "themed windows shell",
            ),
        ]
        .into_iter()
        .enumerate()
        .filter(|(_, (_, title, terms))| {
            self.includes(
                Category::ContextMenu,
                &[
                    title,
                    terms,
                    "右クリックメニュー コンテキストメニュー context menu right click",
                ],
            )
        })
        .map(|(index, (style, title, _))| (index, style, title))
    }
}

fn normalize(text: &str) -> String {
    text.chars()
        .flat_map(|character| {
            let character = match character {
                '！'..='～' => char::from_u32(character as u32 - 0xfee0).unwrap_or(character),
                _ => character,
            };
            character.to_lowercase()
        })
        .collect()
}

fn setting_section(title: &'static str) -> gpui::Div {
    div()
        .pt_3()
        .pb_1()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(color(Role::Muted))
        .child(title)
}

fn setting_row(title: &'static str, control: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .min_h(px(36.))
        .child(div().flex_1().child(title))
        .child(control)
}

fn choices(elements: impl IntoIterator<Item = AnyElement>) -> gpui::Div {
    div().flex().flex_wrap().gap_1().children(elements)
}

fn toggle_value(on: bool) -> &'static str {
    if on { "オン" } else { "オフ" }
}

fn index_memory_label(mib: u32) -> String {
    const MIB_PER_GIB: u32 = 1024;
    if mib == 0 {
        "制限なし".into()
    } else if mib >= MIB_PER_GIB && mib.is_multiple_of(MIB_PER_GIB) {
        format!("{} GiB", mib / MIB_PER_GIB)
    } else {
        format!("{mib} MiB")
    }
}

const DISK_INDEX_TITLE: &str = "名前・パス索引の保存上限";
const RESIDENT_SEARCH_WATCH_TITLE: &str = "Altove終了後も検索索引を監視";
const SEARCH_BACKEND_TITLE: &str = "名前のネスト検索方式";
const SEARCH_BACKEND_CHOICES: [(SearchBackend, &str); 2] = [
    (SearchBackend::Directory, "フォルダー列挙"),
    (SearchBackend::Mft, "MFT（NTFS）"),
];
const DISK_INDEX_PRESETS_GIB: [u32; 7] =
    [0, 1, 2, DEFAULT_DISK_INDEX_GIB, 8, 16, MAX_DISK_INDEX_GIB];

fn search_backend_setting(current: SearchBackend, cx: &Context<Explorer>) -> AnyElement {
    use crate::ui::views::{ButtonState, button_frame};

    let status = *cx.global::<MftSetting>();
    let requesting = status == MftSetting::Requesting;
    let options = choices(SEARCH_BACKEND_CHOICES.into_iter().enumerate().map(
        |(index, (backend, label))| {
            button_frame(
                ("search-backend", index),
                if requesting && backend != current {
                    ButtonState::Disabled
                } else {
                    ButtonState::toggle(current == backend)
                },
                false,
            )
            .child(label)
            .when(!requesting, |button| {
                button
                    .tab_index(0)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_search_backend(backend, window, cx);
                    }))
            })
            .into_any_element()
        },
    ));
    let availability = match status {
        MftSetting::Requesting => "Windows の管理者権限の確認を待っています。",
        MftSetting::Denied => "管理者権限を確認できなかったため、フォルダー列挙を使用します。",
        MftSetting::Unavailable => "MFT を利用できないため、フォルダー列挙に切り替えました。",
        MftSetting::Idle if search::mft_access_available() => "MFT を利用できます。",
        MftSetting::Idle => {
            "MFT を選ぶと、同じ Windows アカウントの管理者権限で読み取り専用の補助プロセスを起動します。"
        }
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(setting_row(SEARCH_BACKEND_TITLE, options))
        .child(
            div()
                .text_color(color(Role::Muted))
                .text_xs()
                .child("対応するローカルの NTFS ドライブで名前の候補を先読みします。全件の確定にはフォルダー列挙か保存索引を使います。"),
        )
        .child(div().text_color(color(Role::Muted)).text_xs().child(availability))
        .into_any_element()
}

fn disk_index_label(gib: u32) -> String {
    if gib == 0 {
        "保存しない".into()
    } else {
        format!("{gib} GiB")
    }
}

fn disk_index_step(
    id: &'static str,
    symbol: &'static str,
    label: &'static str,
    value: Option<u32>,
    cx: &Context<Explorer>,
) -> Stateful<Div> {
    use crate::ui::views::{ButtonState, button_frame};

    button_frame(id, ButtonState::from_enabled(value.is_some()), false)
        .child(symbol)
        .when_some(value, |button, gib| {
            button
                .tab_index(0)
                .tooltip(move |_, app| app.new(|_| LabelTooltip(label.into())).into())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_search_index_disk_gib(gib, cx);
                }))
        })
}

fn disk_index_budget(current: u32, cx: &Context<Explorer>) -> AnyElement {
    use crate::ui::views::{ButtonState, button_frame};

    let adjust = div()
        .flex()
        .items_center()
        .gap_1()
        .child(disk_index_step(
            "search-index-disk-decrease",
            "−",
            "保存上限を 1 GiB 減らす",
            current.checked_sub(1),
            cx,
        ))
        .child(
            div()
                .px_1()
                .text_color(color(Role::Muted))
                .child(format!("{current} GiB")),
        )
        .child(disk_index_step(
            "search-index-disk-increase",
            "＋",
            "保存上限を 1 GiB 増やす",
            current
                .checked_add(1)
                .filter(|&gib| gib <= MAX_DISK_INDEX_GIB),
            cx,
        ));
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(setting_row(DISK_INDEX_TITLE, adjust))
        .child(choices(DISK_INDEX_PRESETS_GIB.into_iter().enumerate().map(
            |(index, gib)| {
                button_frame(
                    ("search-index-disk", index),
                    ButtonState::toggle(current == gib),
                    false,
                )
                .tab_index(0)
                .child(disk_index_label(gib))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_search_index_disk_gib(gib, cx);
                }))
                .into_any_element()
            },
        )))
        .child(
            div()
                .text_color(color(Role::Muted))
                .text_xs()
                .child(if current == 0 {
                    "保存を停止します。保存済みの索引は「消去」で削除できます。"
                } else {
                    "再起動後、照合できたフォルダーの名前・パス索引を再利用します。"
                }),
        )
        .into_any_element()
}

fn clear_index_setting(
    title: &'static str,
    id: &'static str,
    index: StoredSearchIndex,
    status: &CacheClear,
    cx: &Context<Explorer>,
) -> AnyElement {
    use crate::ui::views::{ButtonState, button_frame};

    let clearing = status.running;
    div()
        .child(setting_row(
            title,
            button_frame(id, ButtonState::from_enabled(!clearing), true)
                .child(if clearing { "消去中…" } else { "消去" })
                .when(!clearing, |button| {
                    button
                        .tab_index(0)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.clear_stored_search_index(index, cx);
                        }))
                }),
        ))
        .when_some(status.message.clone(), |block, message| {
            block.child(
                div()
                    .text_color(color(Role::Muted))
                    .text_xs()
                    .child(message),
            )
        })
        .into_any_element()
}

const EXPLORER_INTEGRATION_TITLE: &str = "エクスプローラーの代わりに Altove で開く";

const FILE_OPTIONS: [(Toggle, &str, &str); 6] = [
    (
        Toggle::Extensions,
        "ファイル名の拡張子を表示",
        "extension filename suffix",
    ),
    (
        Toggle::Hidden,
        "隠しファイルを表示",
        "hidden files visibility",
    ),
    (
        Toggle::System,
        "保護されたシステムファイルを表示",
        "protected operating system files",
    ),
    (
        Toggle::Sidebar,
        "ナビゲーションペインを表示",
        "サイドバー 左 sidebar navigation",
    ),
    (
        Toggle::Details,
        "詳細ペインを表示",
        "詳細 メタデータ details pane properties",
    ),
    (
        Toggle::Preview,
        "プレビューペインを表示",
        "preview pane thumbnails",
    ),
];

const INPUT_OPTIONS: [(Toggle, &str, &str); 2] = [
    (
        Toggle::Checkboxes,
        "項目選択のチェックボックスを表示",
        "選択 checkbox selection",
    ),
    (
        Toggle::RightDragWindow,
        "右ボタンドラッグでウィンドウを移動",
        "右クリック 右ドラッグ right mouse button drag move window",
    ),
];

impl Explorer {
    pub(in crate::ui) fn resolved_theme(&self, window: &Window) -> ColorTheme {
        let prefs = self.settings.0.0.borrow();
        theme::resolve(window, prefs.theme, &prefs.custom_themes)
    }

    pub(super) fn toggle_font_picker(&mut self, cx: &mut Context<Self>) {
        let panel = &mut self.settings_panel;
        panel.font_picker = !panel.font_picker;
        if panel.font_picker && panel.fonts.is_none() {
            panel.fonts = Some(installed_font_families());
        }
        cx.notify();
    }

    pub(super) fn close_font_picker(&mut self) {
        self.settings_panel.font_picker = false;
    }

    pub(in crate::ui) fn open_navigation_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_panel.category = Category::Places;
        self.settings_panel.clear_query(cx);
        self.set_settings(true, window, cx);
    }

    pub(in crate::ui) fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_settings(!self.modal_settings, window, cx);
    }

    pub(super) fn set_settings(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_menu();
        self.search_panel.open = false;
        self.reset_item_mode_selection();
        self.settings_panel.clear_shortcut_edit();
        if show && !self.modal_settings {
            let stored = self.settings.0.0.borrow().appearance.app_icon;
            self.settings_panel.app_icon.reload(stored, false, cx);
        }
        if show && (!self.modal_settings || self.settings_panel.category == Category::Places) {
            Self::read_explorer_integration(cx);
        }
        self.modal_settings = show;
        if show {
            self.focus_settings_search(window, cx);
        } else {
            self.close_folder_picker();
            self.settings_panel.theme_editor = None;
            self.settings_panel.theme_delete = None;
            self.settings_panel.clear_query(cx);
            window.focus(&self.list_focus);
        }
        cx.notify();
    }

    fn read_explorer_integration(cx: &mut Context<Self>) {
        cx.set_global(ExplorerIntegrationState {
            status: explorer_integration::status(),
            error: None,
        });
    }

    pub(super) fn set_explorer_integration(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let error = explorer_integration::set_enabled(enabled).err();
        cx.set_global(ExplorerIntegrationState {
            status: explorer_integration::status(),
            error,
        });
        cx.refresh_windows();
    }

    pub(super) fn focus_settings_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        let query = &self.settings_panel.query;
        window.focus(&query.read(cx).focus);
        query.update(cx, Input::select_all);
    }

    pub(super) fn revert_settings_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_panel.query.read(cx).value().is_empty() {
            if self.settings_panel.theme_editor.is_some() {
                self.cancel_custom_theme(window, cx);
            } else {
                self.set_settings(false, window, cx);
            }
        } else {
            self.reset_item_mode_selection();
            self.settings_panel.clear_query(cx);
            self.focus_settings_search(window, cx);
            cx.notify();
        }
    }

    fn settings_search_event(
        &mut self,
        _: &Entity<Input>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.modal_settings {
            match event {
                InputEvent::Changed => {
                    self.reset_item_mode_selection();
                    self.settings_panel.clear_shortcut_edit();
                    self.settings_panel.reset_scroll();
                    cx.notify();
                }
                InputEvent::Revert => self.revert_settings_search(window, cx),
                InputEvent::Commit => {}
            }
        }
    }

    fn clear_settings_click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal_settings && !self.folder_picker.is_open() {
            self.reset_item_mode_selection();
            self.settings_panel.clear_shortcut_edit();
            window.focus(&self.settings_panel.focus);
            cx.notify();
        }
    }

    fn settings_blank(id: &'static str, cx: &Context<Self>) -> Stateful<Div> {
        div()
            .id(id)
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                if blank_click(event, window) {
                    this.clear_settings_click(window, cx);
                }
            }))
    }

    pub(in crate::ui) fn settings_panel(
        &self,
        tab_row_height: Pixels,
        cx: &Context<Self>,
    ) -> AnyElement {
        let panel = &self.settings_panel;
        let prefs = self.settings.0.0.borrow();
        let base = f32::from(prefs.appearance.text_size);
        let view = self.view(self.current());
        let filter = Filter::new(panel.category, panel.query.read(cx).value());
        let categories = Category::ALL
            .into_iter()
            .enumerate()
            .map(|(index, category)| {
                let selected = !filter.searching() && panel.category == category;
                div()
                    .id(("settings-category", index))
                    .flex()
                    .items_center()
                    .min_h(px(34.))
                    .px_3()
                    .rounded_md()
                    .cursor_pointer()
                    .tab_index(0)
                    .focus(|row| {
                        row.bg(color(Role::Selected))
                            .text_color(color(Role::SelectionText))
                    })
                    .when(selected, |row| {
                        row.bg(color(Role::Selected))
                            .text_color(color(Role::SelectionText))
                    })
                    .when(!selected, |row| row.hover(|row| row.bg(color(Role::Hover))))
                    .child(category.title())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.reset_item_mode_selection();
                        this.settings_panel.category = category;
                        this.settings_panel.clear_query(cx);
                        if category == Category::Places {
                            Self::read_explorer_integration(cx);
                        }
                        cx.notify();
                    }))
            });
        let groups = Category::ALL
            .into_iter()
            .filter_map(|category| {
                let controls = self.settings_group(category, &filter, &prefs, &view, cx);
                if controls.is_empty() {
                    return None;
                }
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .pb_2()
                                .text_size(px(base + 2.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(if filter.searching() {
                                    format!("設定 › {}", category.title())
                                } else {
                                    category.title().to_owned()
                                }),
                        )
                        .children(controls),
                )
            })
            .collect::<Vec<_>>();
        let wheel = panel.wheel.clone();
        let settings_scroll = panel.scroll.clone();
        let view_entity = cx.entity_id();
        wheel.set_smooth(prefs.appearance.smooth_wheel);
        let contents = div()
            .id("settings-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&panel.scroll)
            .on_scroll_wheel(move |event, window, app| {
                wheel.handle(
                    event,
                    Some(settings_scroll.clone()),
                    None,
                    view_entity,
                    window,
                    app,
                );
            })
            .p_4()
            .pr_6()
            .flex()
            .flex_col()
            .gap_5()
            .when(groups.is_empty(), |body| {
                body.child(
                    div()
                        .text_color(color(Role::Muted))
                        .child("一致する設定がない"),
                )
            })
            .children(groups)
            .child(
                Self::settings_blank("settings-empty", cx)
                    .min_h_0()
                    .flex_1(),
            );
        let sheet = Rc::new(Cell::<Option<Bounds<Pixels>>>::new(None));
        let painted_sheet = sheet.clone();
        deferred(
            div()
                .on_children_prepainted(move |bounds, _, _| {
                    painted_sheet.set(bounds.first().copied());
                })
                .id("settings-backdrop")
                .track_focus(&panel.focus)
                .tab_group()
                .tab_index(0)
                .tab_stop(false)
                .capture_any_mouse_up(cx.listener(|this, event: &gpui::MouseUpEvent, _, _| {
                    if event.button == MouseButton::Left {
                        this.finish_item_mode_paint();
                    }
                }))
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| this.finish_item_mode_paint()),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if blank_click(event, window)
                        && let ClickEvent::Mouse(click) = event
                        && sheet.get().is_some_and(|bounds| {
                            !bounds.contains(&click.down.position)
                                && !bounds.contains(&click.up.position)
                        })
                    {
                        this.clear_settings_click(window, cx);
                    }
                }))
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" => this.revert_settings_search(window, cx),
                        "f" if event.keystroke.modifiers.control => {
                            this.focus_settings_search(window, cx)
                        }
                        "tab" if event.keystroke.modifiers.shift => window.focus_prev(),
                        "tab" => window.focus_next(),
                        _ => return,
                    }
                    cx.stop_propagation();
                    window.prevent_default();
                }))
                .absolute()
                .inset_0()
                .top(tab_row_height)
                .p_4()
                .flex()
                .items_center()
                .justify_center()
                .occlude()
                .bg(scrim())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .max_w(px(840.))
                        .h_full()
                        .max_h(px(650.))
                        .border_1()
                        .border_color(color(Role::Border))
                        .bg(color(Role::Surface))
                        .rounded_lg()
                        .shadow_lg()
                        .text_color(color(Role::Ink))
                        .text_size(px(base - 1.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_4()
                                .px_4()
                                .py_3()
                                .bg(color(Role::Panel))
                                .border_b_1()
                                .border_color(color(Role::Border))
                                .child(
                                    div()
                                        .text_size(px(base + 4.))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("設定"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(icon(Icon::Search, px(18.), color(Role::Muted)))
                                        .child(div().flex_1().min_w_0().child(panel.query.clone()))
                                        .when(filter.searching(), |row| {
                                            row.child(
                                                action_style::highlight(
                                                    div()
                                                        .id("clear-settings-search")
                                                        .tab_index(0)
                                                        .cursor_pointer()
                                                        .p_1()
                                                        .rounded_md()
                                                        .text_color(color(Role::Ink)),
                                                )
                                                .child(action_icon(Icon::Close, px(18.)))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.reset_item_mode_selection();
                                                    this.settings_panel.clear_query(cx);
                                                    this.focus_settings_search(window, cx);
                                                    cx.notify();
                                                })),
                                            )
                                        }),
                                )
                                .child(
                                    self.control_button(
                                        "close-settings",
                                        Choice::new("閉じる", Control::Settings(false))
                                            .leading(Icon::Close),
                                        cx,
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .flex()
                                .child(
                                    div()
                                        .w(px(144.))
                                        .flex_shrink_0()
                                        .p_2()
                                        .gap(px(2.))
                                        .flex()
                                        .flex_col()
                                        .bg(color(Role::Panel))
                                        .border_r_1()
                                        .border_color(color(Role::Border))
                                        .children(categories)
                                        .child(
                                            Self::settings_blank("settings-category-empty", cx)
                                                .min_h_0()
                                                .flex_1(),
                                        ),
                                )
                                .child(
                                    div()
                                        .relative()
                                        .flex_1()
                                        .min_h_0()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(contents)
                                        .child(scrollbars_with_wheel(
                                            Some(panel.scroll.clone()),
                                            None,
                                            Some(panel.wheel.clone()),
                                        )),
                                ),
                        ),
                ),
        )
        .into_any_element()
    }

    fn settings_group(
        &self,
        category: Category,
        filter: &Filter,
        prefs: &Preferences,
        view: &ViewPrefs,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        if !filter.searching() && filter.category != category {
            return Vec::new();
        }
        let includes = |fields: &[&str]| filter.includes(category, fields);
        let mut rows = Vec::new();
        match category {
            Category::KeyboardShortcuts => return self.shortcut_settings(filter, prefs, cx),
            Category::Search => {
                use crate::ui::views::{ButtonState, button_frame};

                let memory_title = "検索索引のメモリ上限";
                if includes(&[
                    memory_title,
                    "メモリー 容量 制限なし 無制限 memory budget limit unlimited ram mib gib",
                ]) {
                    let current = prefs.search_index_memory_mib;
                    rows.push(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(setting_row(
                                memory_title,
                                div()
                                    .text_color(color(Role::Muted))
                                    .child(format!("現在 {}", index_memory_label(current))),
                            ))
                            .child(choices(
                                INDEX_MEMORY_PRESETS_MIB.iter().copied().enumerate().map(
                                    |(index, mib)| {
                                        button_frame(
                                            ("search-index-memory", index),
                                            ButtonState::toggle(current == mib),
                                            false,
                                        )
                                        .tab_index(0)
                                        .child(index_memory_label(mib))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.change_preferences(
                                                |prefs| prefs.search_index_memory_mib = mib,
                                                cx,
                                            );
                                        }))
                                        .into_any_element()
                                    },
                                ),
                            ))
                            .child(
                                div().text_color(color(Role::Muted)).text_xs().child(
                                    "容量を選ぶと、検索索引をメモリに保持する目安になります。",
                                ),
                            )
                            .into_any_element(),
                    );
                }
                if includes(&[
                    DISK_INDEX_TITLE,
                    "検索キャッシュ ディスク 容量 永続化 filename path disk storage cache gib",
                ]) {
                    rows.push(disk_index_budget(prefs.search_index_disk_gib, cx));
                }
                if includes(&[
                    SEARCH_BACKEND_TITLE,
                    SEARCH_BACKEND_CHOICES[0].1,
                    SEARCH_BACKEND_CHOICES[1].1,
                    "検索エンジン 管理者 backend enumeration admin",
                ]) {
                    rows.push(search_backend_setting(prefs.search_backend, cx));
                }
                if includes(&[
                    RESIDENT_SEARCH_WATCH_TITLE,
                    "常駐 バックグラウンド 再起動 終了後 cache resident background watcher restart",
                ]) {
                    let available = prefs.search_index_disk_gib > 0;
                    let on = prefs.watch_search_after_exit;
                    rows.push(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(setting_row(
                                RESIDENT_SEARCH_WATCH_TITLE,
                                button_frame(
                                    "resident-search-watch",
                                    if available {
                                        ButtonState::toggle(on)
                                    } else {
                                        ButtonState::Disabled
                                    },
                                    false,
                                )
                                .child(toggle_value(on))
                                .when(available, |button| {
                                    button.tab_index(0).on_click(cx.listener(|this, _, _, cx| {
                                        this.change_preferences(
                                            |prefs| {
                                                if prefs.search_index_disk_gib > 0 {
                                                    prefs.watch_search_after_exit =
                                                        !prefs.watch_search_after_exit;
                                                }
                                            },
                                            cx,
                                        );
                                    }))
                                }),
                            ))
                            .child(
                                div().text_color(color(Role::Muted)).text_xs().child(
                                    if available {
                                        "Altoveで利用した検索範囲を同じWindowsログオン中に監視し続けます。"
                                    } else {
                                        "名前・パス索引の保存上限を1 GiB以上にすると利用できます。"
                                    },
                                ),
                            )
                            .into_any_element(),
                    );
                }
                if includes(&["名前・パス索引を消去", "disk clear delete cache"]) {
                    rows.push(clear_index_setting(
                        "保存した名前・パス索引",
                        "clear-disk-index",
                        StoredSearchIndex::NameAndPath,
                        &self.search_panel.disk_index,
                        cx,
                    ));
                }
                if includes(&["本文索引を保存", "永続化 storage index save"]) {
                    let enabled = !self.search_panel.content_index.running;
                    rows.push(
                        setting_row(
                            "本文索引を保存",
                            button_frame(
                                "persist-content-index",
                                if enabled {
                                    ButtonState::toggle(prefs.cache_search_content)
                                } else {
                                    ButtonState::Disabled
                                },
                                false,
                            )
                            .child(toggle_value(prefs.cache_search_content))
                            .when(enabled, |button| {
                                button.tab_index(0).on_click(cx.listener(|this, _, _, cx| {
                                    let enabled = !this.settings.0.0.borrow().cache_search_content;
                                    this.change_preferences(
                                        |prefs| prefs.cache_search_content = enabled,
                                        cx,
                                    );
                                    if !enabled {
                                        this.clear_stored_search_index(
                                            StoredSearchIndex::Contents,
                                            cx,
                                        );
                                    }
                                }))
                            }),
                        )
                        .into_any_element(),
                    );
                    rows.push(
                        div()
                            .text_color(color(Role::Muted))
                            .text_xs()
                            .child("一致候補を絞る索引を保存します。抜粋は検索時に原本から取得します。")
                            .into_any_element(),
                    );
                }
                if includes(&["本文索引を消去", "clear delete cache"]) {
                    rows.push(clear_index_setting(
                        "本文索引",
                        "clear-content-index",
                        StoredSearchIndex::Contents,
                        &self.search_panel.content_index,
                        cx,
                    ));
                }
            }
            Category::Theme => {
                rows.extend(self.custom_theme_settings(filter, prefs, cx));
                if self.settings_panel.theme_editor.is_some() && !filter.searching() {
                    return rows;
                }
                for (kind, heading) in [
                    (ThemeKind::System, None),
                    (ThemeKind::Light, Some("ライトテーマ")),
                    (ThemeKind::Dark, Some("ダークテーマ")),
                ] {
                    let themes = filter
                        .themes(kind)
                        .map(|(index, theme)| {
                            let choice = ThemeChoice::Preset(theme);
                            self.control_button(
                                ("theme-setting", index),
                                Choice::new(theme.label(), Control::Theme(choice))
                                    .marked(choice == prefs.theme)
                                    .swatches(theme.swatches()),
                                cx,
                            )
                        })
                        .collect::<Vec<_>>();
                    if themes.is_empty() {
                        continue;
                    }
                    if let Some(heading) = heading {
                        rows.push(setting_section(heading).into_any_element());
                    }
                    rows.push(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .children(themes.into_iter().map(|theme| {
                                div()
                                    .min_w(px(222.))
                                    .flex_1()
                                    .border_1()
                                    .border_color(color(Role::Border))
                                    .rounded_md()
                                    .child(theme)
                            }))
                            .into_any_element(),
                    );
                }
            }
            Category::Toolbar => {
                self.display_settings(category, filter, prefs, cx, &mut rows);
            }
            Category::Display => {
                if includes(&[
                    "アプリアイコン",
                    "塗り色 輪郭色 フォルダー ロゴ app icon fill outline color",
                ]) {
                    rows.push(setting_section("アプリアイコン").into_any_element());
                    rows.push(self.app_icon_settings(cx));
                }
                let layouts = LAYOUTS
                    .into_iter()
                    .enumerate()
                    .filter(|(_, layout)| {
                        includes(&[
                            layout_label(*layout),
                            "表示形式 レイアウト layout view mode",
                        ])
                    })
                    .map(|(index, layout)| {
                        self.control_button(
                            ("layout-setting", index),
                            Choice::new(layout_label(layout), Control::Layout(layout))
                                .marked(layout == view.layout),
                            cx,
                        )
                    })
                    .collect::<Vec<_>>();
                if !layouts.is_empty() {
                    rows.push(setting_row("表示形式", choices(layouts)).into_any_element());
                }
                let mut borders = Vec::new();
                for (horizontal, title, opacity) in [
                    (
                        true,
                        "詳細表示の横線",
                        prefs.appearance.details_horizontal_border_opacity,
                    ),
                    (
                        false,
                        "詳細表示の縦線",
                        prefs.appearance.details_vertical_border_opacity,
                    ),
                ] {
                    if includes(&[title, "境界線 区切り線 罫線 濃さ grid border opacity"])
                    {
                        let adjust = |(index, delta, label): (usize, i8, &'static str)| {
                            self.control_button(
                                (
                                    "details-border-opacity",
                                    usize::from(horizontal) * 4 + index,
                                ),
                                Choice::new(
                                    label,
                                    Control::DetailsBorderOpacity { horizontal, delta },
                                )
                                .if_enabled(if delta < 0 {
                                    opacity > 0
                                } else {
                                    opacity < 100
                                }),
                                cx,
                            )
                        };
                        borders.push(
                            setting_row(
                                title,
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1()
                                    .children([(0, -10, "−10%"), (1, -1, "−1%")].map(&adjust))
                                    .child(
                                        div()
                                            .min_w(px(42.))
                                            .px_1()
                                            .text_center()
                                            .child(format!("{opacity}%")),
                                    )
                                    .children([(2, 1, "+1%"), (3, 10, "+10%")].map(adjust)),
                            )
                            .into_any_element(),
                        );
                    }
                }
                if !borders.is_empty() {
                    rows.push(setting_section("詳細表示の境界線").into_any_element());
                    rows.extend(borders);
                }
                let file_options =
                    self.setting_toggles("file-option", &FILE_OPTIONS[..3], includes, prefs, cx);
                if !file_options.is_empty() {
                    rows.push(setting_section("ファイルとフォルダー").into_any_element());
                    rows.extend(file_options);
                }
                let pane_options =
                    self.setting_toggles("pane-option", &FILE_OPTIONS[3..], includes, prefs, cx);
                if !pane_options.is_empty() {
                    rows.push(setting_section("ペイン").into_any_element());
                    rows.extend(pane_options);
                }
                for (id, title, terms, control, marked, enabled) in [
                    (
                        "compact-setting",
                        "コンパクト表示",
                        "間隔 compact density",
                        Control::Compact,
                        view.compact,
                        true,
                    ),
                    (
                        "save-default",
                        "現在の表示を既定にする",
                        "既定 default save",
                        Control::SaveDefault,
                        false,
                        true,
                    ),
                    (
                        "reset-folder",
                        "このフォルダーを既定の表示に戻す",
                        "既定 reset current folder",
                        Control::ResetFolder,
                        false,
                        self.current().path().is_some(),
                    ),
                    (
                        "reset-views",
                        "全フォルダーを既定の表示に戻す",
                        "既定 reset all folders",
                        Control::ResetViews,
                        false,
                        true,
                    ),
                ] {
                    if includes(&[title, terms]) {
                        rows.push(
                            self.control_button(
                                id,
                                Choice::new(title, control)
                                    .marked(marked)
                                    .if_enabled(enabled),
                                cx,
                            )
                            .into_any_element(),
                        );
                    }
                }
                if !filter.searching() {
                    let expanded = self.settings_panel.advanced_display;
                    rows.push(
                        div()
                            .pt_3()
                            .child(
                                div()
                                    .id("display-advanced")
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .min_h(px(36.))
                                    .px_2()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .tab_index(0)
                                    .hover(|row| row.bg(color(Role::Hover)))
                                    .focus(|row| row.bg(color(Role::Hover)))
                                    .child(icon(
                                        if expanded {
                                            Icon::ExpandMore
                                        } else {
                                            Icon::ChevronRight
                                        },
                                        px(16.),
                                        color(Role::Ink),
                                    ))
                                    .child("詳細設定")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings_panel.advanced_display =
                                            !this.settings_panel.advanced_display;
                                        cx.notify();
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                if filter.searching() || self.settings_panel.advanced_display {
                    let mut typography = Vec::new();
                    self.typography_settings(filter, prefs, cx, &mut typography);
                    if !typography.is_empty() {
                        rows.push(setting_section("フォントと幅").into_any_element());
                        rows.extend(typography);
                    }
                    let columns = self.display_columns(includes, view, cx);
                    if !columns.is_empty() {
                        rows.push(setting_section("詳細表示の列").into_any_element());
                        rows.extend(columns);
                    }
                }
            }
            Category::Interaction => {
                for (directory, title, terms) in [
                    (true, "フォルダーを開く", "folder directory"),
                    (false, "ファイルを開く", "file"),
                ] {
                    if !includes(&[
                        title,
                        terms,
                        "シングルクリック ダブルクリック 1クリック single double click open",
                    ]) {
                        continue;
                    }
                    rows.push(
                        setting_row(
                            title,
                            choices(
                                [
                                    (OpenClick::Single, "1クリック"),
                                    (OpenClick::Double, "ダブルクリック"),
                                ]
                                .into_iter()
                                .enumerate()
                                .map(|(index, (mode, label))| {
                                    self.control_button(
                                        (
                                            if directory {
                                                "folder-click-mode"
                                            } else {
                                                "file-click-mode"
                                            },
                                            index,
                                        ),
                                        Choice::new(label, Control::OpenClick { directory, mode })
                                            .marked(prefs.open_click(directory) == mode),
                                        cx,
                                    )
                                }),
                            ),
                        )
                        .into_any_element(),
                    );
                }
                let address_click_title = "パス欄をクリックしたとき";
                if includes(&[
                    address_click_title,
                    "アドレス すべて選択 末尾 カーソル path address click caret",
                ]) {
                    rows.push(
                        setting_row(
                            address_click_title,
                            choices(
                                [
                                    (AddressClick::SelectAll, "すべて選択"),
                                    (AddressClick::End, "末尾にカーソル"),
                                ]
                                .into_iter()
                                .enumerate()
                                .map(|(index, (mode, label))| {
                                    self.control_button(
                                        ("address-click-mode", index),
                                        Choice::new(label, Control::AddressClick(mode))
                                            .marked(prefs.address_click == mode),
                                        cx,
                                    )
                                }),
                            ),
                        )
                        .into_any_element(),
                    );
                }
                rows.extend(self.setting_toggles(
                    "input-option",
                    &INPUT_OPTIONS,
                    includes,
                    prefs,
                    cx,
                ));
                if includes(&[
                    "スムーズスクロール",
                    "scroll animation wheel ホイール アニメーション",
                ]) {
                    rows.push(
                        setting_row(
                            "スムーズスクロール",
                            self.control_button(
                                "smooth-scroll",
                                Choice::new(
                                    toggle_value(prefs.appearance.smooth_wheel),
                                    Control::SmoothWheel,
                                )
                                .marked(prefs.appearance.smooth_wheel),
                                cx,
                            ),
                        )
                        .into_any_element(),
                    );
                }
            }
            Category::ContextMenu => {
                let mut styles = filter.menu_styles().peekable();
                if styles.peek().is_some() {
                    rows.push(setting_section("メニューの表示方法").into_any_element());
                    rows.extend(styles.map(|(index, style, title)| {
                        self.control_button(
                            ("context-menu-style", index),
                            Choice::new(title, Control::ContextMenuStyle(style))
                                .marked(style == prefs.context_menu),
                            cx,
                        )
                        .into_any_element()
                    }));
                }
                if includes(&[
                    "Altove Windows メニュー 項目 並べ替え 表示 アイコン 文字 非表示 セパレーター 区切り線 追加 削除 menu layout reorder separator hidden icon text",
                ]) {
                    rows.extend(self.menu_layout_settings(cx));
                }
                if filter.searching() || self.menu_editor.show_defaults {
                    self.display_settings(category, filter, prefs, cx, &mut rows);
                }
            }
            Category::Places => {
                if includes(&[
                    "Explorer の設定を取り込む",
                    "移行 エクスプローラー explorer import migration",
                ]) {
                    rows.push(
                        div()
                            .id("settings-explorer-migration")
                            .track_focus(&self.explorer_migration.launcher)
                            .tab_index(0)
                            .px_2()
                            .py_1()
                            .cursor_pointer()
                            .rounded_md()
                            .focus(|button| {
                                button
                                    .bg(color(Role::Selected))
                                    .text_color(color(Role::SelectionText))
                            })
                            .hover(|button| button.bg(color(Role::Hover)))
                            .child("Explorer の設定を取り込む")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_explorer_migration(true, window, cx);
                            }))
                            .into_any_element(),
                    );
                }
                let startups = [
                    (Startup::Home, "ホーム", "home"),
                    (Startup::ThisPc, "PC", "this pc computer"),
                    (Startup::Last, "最後のフォルダー", "last folder restore"),
                ];
                let startups = startups
                    .into_iter()
                    .enumerate()
                    .filter(|(_, (_, title, terms))| {
                        includes(&[title, terms, "起動時の場所 startup location"])
                    })
                    .map(|(index, (startup, title, _))| {
                        self.control_button(
                            ("startup-setting", index),
                            Choice::new(title, Control::Startup(startup))
                                .marked(startup == prefs.startup),
                            cx,
                        )
                    })
                    .collect::<Vec<_>>();
                if !startups.is_empty() {
                    rows.push(setting_row("起動時の場所", choices(startups)).into_any_element());
                }
                if includes(&[
                    EXPLORER_INTEGRATION_TITLE,
                    "Explorer 置き換え 既定 ファイルマネージャー Win+E フォルダー default file manager",
                ]) {
                    rows.push(self.explorer_integration_setting(cx));
                }
                let recent_title = "最近使った項目を表示";
                if includes(&[recent_title, "履歴 recents recent files"]) {
                    rows.push(
                        setting_row(
                            recent_title,
                            self.control_button(
                                "show-recents",
                                Choice::new(
                                    toggle_value(prefs.show_recents),
                                    Control::Toggle(Toggle::Recents),
                                )
                                .marked(prefs.show_recents),
                                cx,
                            ),
                        )
                        .into_any_element(),
                    );
                }
                let clear_title = "最近使った項目を消去";
                if includes(&[clear_title, "履歴 clear recents recent files"]) {
                    rows.push(
                        self.control_button(
                            "clear-recents",
                            Choice::new(clear_title, Control::ClearRecents)
                                .if_enabled(!prefs.recents.is_empty()),
                            cx,
                        )
                        .into_any_element(),
                    );
                }
                if includes(&[
                    "ナビゲーション クイックアクセス ショートカット フォルダー グループ 区切り線 並べ替え quick access sidebar",
                ]) {
                    rows.push(self.navigation_settings(cx));
                }
                self.display_settings(category, filter, prefs, cx, &mut rows);
            }
        }
        rows
    }

    fn explorer_integration_setting(&self, cx: &Context<Self>) -> AnyElement {
        use ExplorerIntegrationStatus::{Conflict, Disabled, Enabled, NeedsRestore, Unavailable};

        let state = cx.try_global::<ExplorerIntegrationState>();
        let status = state.map(|state| state.status.as_ref());
        let on = matches!(status, Some(Ok(Enabled)));
        let needs_restore = matches!(status, Some(Ok(NeedsRestore)));
        let actionable = matches!(status, Some(Ok(Disabled | Enabled | NeedsRestore)));
        let button = if needs_restore {
            "復元"
        } else {
            toggle_value(on)
        };
        let detail = match status {
            Some(Ok(Enabled | Disabled)) => "Win+E と通常のフォルダーを開く操作に適用",
            Some(Ok(Unavailable)) => "MSI でインストールした Altove で利用可能",
            Some(Ok(Conflict)) => "別のアプリが Windows の起動先を変更している",
            Some(Ok(NeedsRestore)) => "Altove が変更した設定を復元できる",
            Some(Err(error)) => error,
            None => "Windows の起動先を確認できない",
        };
        let detail = state
            .and_then(|state| state.error.as_deref())
            .unwrap_or(detail);
        div()
            .child(setting_row(
                EXPLORER_INTEGRATION_TITLE,
                self.control_button(
                    "explorer-integration",
                    Choice::new(button, Control::ExplorerIntegration(!on && !needs_restore))
                        .marked(on)
                        .if_enabled(actionable),
                    cx,
                ),
            ))
            .child(
                div()
                    .text_xs()
                    .text_color(color(Role::Muted))
                    .child(detail.to_owned()),
            )
            .into_any_element()
    }

    fn shortcut_settings(
        &self,
        filter: &Filter,
        prefs: &Preferences,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::new();
        for (scope, heading) in [
            (Scope::Window, "ウィンドウ全体"),
            (Scope::Rows, "ファイル一覧"),
        ] {
            if !filter.searching() {
                rows.push(setting_section(heading).into_any_element());
            }
            for (index, spec) in SHORTCUTS
                .iter()
                .enumerate()
                .filter(|(_, spec)| spec.scope == scope)
            {
                let shortcuts = &prefs.keyboard_shortcuts;
                let keys: Vec<_> = shortcuts.keys(spec.command).collect();
                let labels = keys.iter().map(|key| display_key(key)).collect::<Vec<_>>();
                let assigned = labels.join(" / ");
                if !filter.includes(
                    Category::KeyboardShortcuts,
                    &[spec.label, heading, &assigned],
                ) {
                    continue;
                }

                let edit = self
                    .settings_panel
                    .shortcut_edit
                    .as_ref()
                    .filter(|edit| edit.command == spec.command);
                let controls = if let Some(edit) = edit {
                    div()
                        .id(("shortcut-capture", index))
                        .track_focus(&self.settings_panel.shortcut_focus)
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .px_2()
                                .rounded_md()
                                .bg(color(Role::Selected))
                                .text_color(color(Role::SelectionText))
                                .child("キーを押す"),
                        )
                        .when(edit.key.is_some(), |row| {
                            row.child(self.control_button(
                                ("shortcut-remove", index),
                                Choice::new(
                                    "削除",
                                    Control::KeyboardShortcut(ShortcutControl::Remove),
                                ),
                                cx,
                            ))
                        })
                        .child(self.control_button(
                            ("shortcut-cancel", index),
                            Choice::new(
                                "キャンセル",
                                Control::KeyboardShortcut(ShortcutControl::Cancel),
                            ),
                            cx,
                        ))
                        .into_any_element()
                } else {
                    let keys =
                        keys.into_iter()
                            .zip(labels)
                            .enumerate()
                            .map(|(slot, (key, label))| {
                                self.control_button(
                                    ("shortcut-key", slot),
                                    Choice::new(
                                        label,
                                        Control::KeyboardShortcut(ShortcutControl::Record(
                                            spec.command,
                                            Some(key.to_owned()),
                                        )),
                                    ),
                                    cx,
                                )
                            });
                    let empty = assigned.is_empty();
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_1()
                        .when(empty, |row| {
                            row.child(div().text_color(color(Role::Muted)).child("未割り当て"))
                        })
                        .children(keys)
                        .child(self.control_button(
                            ("shortcut-add", index),
                            Choice::new(
                                "追加",
                                Control::KeyboardShortcut(ShortcutControl::Record(
                                    spec.command,
                                    None,
                                )),
                            ),
                            cx,
                        ))
                        .when(shortcuts.is_custom(spec.command), |row| {
                            row.child(self.control_button(
                                ("shortcut-reset", index),
                                Choice::new(
                                    "既定に戻す",
                                    Control::KeyboardShortcut(ShortcutControl::Reset(spec.command)),
                                ),
                                cx,
                            ))
                        })
                        .into_any_element()
                };
                rows.push(
                    div()
                        .id(("shortcut-row", index))
                        .child(setting_row(spec.label, controls))
                        .when_some(
                            self.settings_panel
                                .shortcut_error
                                .as_ref()
                                .filter(|(command, _)| *command == spec.command),
                            |row, (_, error)| {
                                row.child(div().text_color(color(Role::Muted)).child(error.clone()))
                            },
                        )
                        .into_any_element(),
                );
            }
        }
        rows
    }

    pub(super) fn use_shortcut_control(
        &mut self,
        action: ShortcutControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            ShortcutControl::Record(command, key) => {
                self.settings_panel.shortcut_error = None;
                self.settings_panel.shortcut_edit = Some(ShortcutEdit { command, key });
                window.focus(&self.settings_panel.shortcut_focus);
            }
            ShortcutControl::Remove => self.edit_shortcut(None, window, cx),
            ShortcutControl::Cancel => self.finish_shortcut_edit(window),
            ShortcutControl::Reset(command) => {
                if let Some(spec) = shortcut(command) {
                    self.update_shortcuts(command, |shortcuts| shortcuts.reset(spec), cx);
                }
            }
        }
        cx.notify();
    }

    pub(in crate::ui) fn capture_shortcut(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.modal_settings
            || self.settings_panel.shortcut_edit.is_none()
            || !self.settings_panel.shortcut_focus.is_focused(window)
        {
            return false;
        }
        if key.key == "escape" && key.modifiers == Modifiers::default() {
            self.finish_shortcut_edit(window);
            cx.notify();
        } else {
            self.edit_shortcut(Some(key.unparse()), window, cx);
        }
        true
    }

    fn finish_shortcut_edit(&mut self, window: &mut Window) {
        self.settings_panel.clear_shortcut_edit();
        window.focus(&self.settings_panel.focus);
    }

    fn edit_shortcut(&mut self, key: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ShortcutEdit {
            command,
            key: previous,
        }) = self.settings_panel.shortcut_edit.clone()
        else {
            return;
        };
        let Some(spec) = shortcut(command) else {
            return;
        };
        if self.update_shortcuts(
            command,
            |shortcuts| {
                let mut keys: Vec<_> = shortcuts.keys(command).map(str::to_owned).collect();
                if let Some(previous) = previous {
                    let index = keys
                        .iter()
                        .position(|key| key == &previous)
                        .ok_or("割り当てが変更された。編集をやり直す")?;
                    if let Some(key) = key {
                        keys[index] = key;
                    } else {
                        keys.remove(index);
                    }
                } else {
                    keys.extend(key);
                }
                shortcuts.set(spec, keys)
            },
            cx,
        ) {
            self.finish_shortcut_edit(window);
        }
        cx.notify();
    }

    fn update_shortcuts(
        &mut self,
        command: Command,
        update: impl FnOnce(&mut KeyboardShortcuts) -> Result<(), String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let before = self.settings.0.0.borrow().keyboard_shortcuts.clone();
        let mut updated = before.clone();
        if let Err(error) = update(&mut updated) {
            self.settings_panel.shortcut_error = Some((command, error));
            return false;
        }
        self.settings_panel.shortcut_error = None;
        if before != updated {
            self.settings
                .change(|prefs| prefs.keyboard_shortcuts = updated.clone());
            bind_shortcuts(&updated, cx);
        }
        true
    }

    fn setting_toggles(
        &self,
        id: &'static str,
        options: &[(Toggle, &'static str, &'static str)],
        includes: impl Fn(&[&str]) -> bool,
        prefs: &Preferences,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        options
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, (_, title, terms))| includes(&[title, terms]))
            .map(|(index, (toggle, title, _))| {
                let on = toggle.checked(prefs);
                setting_row(
                    title,
                    self.control_button(
                        (id, index),
                        Choice::new(toggle_value(on), Control::Toggle(toggle)).marked(on),
                        cx,
                    ),
                )
                .into_any_element()
            })
            .collect()
    }

    fn display_columns(
        &self,
        includes: impl Fn(&[&str]) -> bool,
        view: &ViewPrefs,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        view.columns
            .iter()
            .enumerate()
            .filter_map(|(index, setting)| {
                let terms = match setting.column {
                    Column::Name => "name filename",
                    Column::Kind => "種類 type kind",
                    Column::Modified => "更新日 modified changed time date",
                    Column::Created => "作成日 created time date",
                    Column::Size => "容量 size bytes",
                };
                includes(&[
                    column_label(setting.column),
                    terms,
                    "詳細表示 列 幅 順序 表示 column details width order visibility",
                ])
                .then(|| {
                    self.column_setting(index, setting, view.columns.len(), cx)
                        .into_any_element()
                })
            })
            .collect()
    }

    fn typography_settings(
        &self,
        filter: &Filter,
        prefs: &Preferences,
        cx: &Context<Self>,
        rows: &mut Vec<AnyElement>,
    ) {
        const FAMILY: &str = "フォントファミリー";
        let appearance = &prefs.appearance;
        let panel = &self.settings_panel;
        let visible = |fields: &[&str]| filter.includes(Category::Display, fields);
        if visible(&[FAMILY, "font family system フォント システム"]) {
            let chosen = appearance.font_family.as_deref().unwrap_or("システム既定");
            rows.push(
                self.control_button(
                    "font-picker",
                    Choice::new(format!("{FAMILY} · {chosen}"), Control::ChooseFont)
                        .marked(panel.font_picker),
                    cx,
                ),
            );
        }
        if panel.font_picker || filter.searching() {
            let fonts = std::iter::once(None)
                .chain(panel.fonts.iter().flatten().map(Some))
                .enumerate()
                .filter_map(|(index, font)| {
                    let label = font.map_or("システム既定", String::as_str);
                    visible(&[FAMILY, "font family", label]).then(|| {
                        self.control_button(
                            ("font", index),
                            Choice::new(label.to_owned(), Control::FontFamily(font.cloned()))
                                .marked(font == appearance.font_family.as_ref()),
                            cx,
                        )
                    })
                })
                .collect::<Vec<_>>();
            if !fonts.is_empty() {
                rows.push(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(2.))
                        .children(fonts)
                        .into_any_element(),
                );
            }
        }
        for (minimum, title, size, lower, upper) in [
            (false, "文字サイズ", appearance.text_size, 10, 28),
            (
                true,
                "最小文字サイズ",
                appearance.min_text_size,
                8,
                appearance.text_size,
            ),
        ] {
            if !visible(&[title, "font text size"]) {
                continue;
            }
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(div().flex_1().child(format!("{title} · {size} px")))
                    .children([(-1, "縮小", size > lower), (1, "拡大", size < upper)].map(
                        |(delta, label, enabled)| {
                            self.control_button(
                                (label, usize::from(minimum)),
                                Choice::new(label, Control::FontSize { minimum, delta })
                                    .if_enabled(enabled),
                                cx,
                            )
                        },
                    ))
                    .into_any_element(),
            );
        }
        if visible(&[
            "最小幅に達したとき",
            "narrow pane width stop clip icons 境界 幅 狭い アイコン",
        ]) {
            rows.push(
                div()
                    .text_color(color(Role::Muted))
                    .child("最小幅に達したとき")
                    .into_any_element(),
            );
            rows.push(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(2.))
                    .children(
                        [
                            (NarrowMode::Stop, "境界を止める"),
                            (NarrowMode::Free, "自由に移動"),
                            (NarrowMode::Icons, "アイコンのみ"),
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(index, (mode, title))| {
                            self.control_button(
                                ("narrow-mode", index),
                                Choice::new(title, Control::Narrow(mode))
                                    .marked(appearance.narrow == mode),
                                cx,
                            )
                        }),
                    )
                    .into_any_element(),
            );
        }
    }

    fn display_settings(
        &self,
        category: Category,
        filter: &Filter,
        prefs: &Preferences,
        cx: &Context<Self>,
        rows: &mut Vec<AnyElement>,
    ) {
        let toolbar = TOOLBAR_COMMANDS
            .iter()
            .map(|(_, key, title, _)| (*key, *title))
            .chain(TOOLBAR_EXTRA.iter().map(|(key, title, _)| (*key, *title)))
            .map(|(key, title)| (format!("toolbar:{key}"), title.to_owned()))
            .collect();
        let (heading, mut items) = match category {
            Category::Toolbar => ("項目の表示", toolbar),
            Category::ContextMenu => ("サブメニュー・共通の既定表示", self.menu_display_items()),
            Category::Places => (
                "ナビゲーションのアイコンと文字",
                self.navigation_display_items(),
            ),
            _ => return,
        };
        items.retain(|(_, title)| {
            filter.includes(category, &[heading, title, "アイコン 文字 非表示"])
        });
        let keys: Rc<[ItemModeKey]> = items
            .iter()
            .map(|(key, _)| ItemModeKey::Appearance(key.clone()))
            .collect();
        if keys.is_empty() {
            return;
        }
        rows.push(
            div()
                .text_xs()
                .text_color(color(Role::Muted))
                .child("表示方法を押したままなぞると連続適用。Shift＋クリックで範囲に適用。")
                .into_any_element(),
        );
        rows.push(setting_section(heading).into_any_element());
        rows.extend(items.into_iter().enumerate().map(|(index, (key, title))| {
            let selected = prefs.appearance.item_mode(&key);
            let item = ItemModeRow {
                keys: keys.clone(),
                index,
            };
            let paint_item = item.clone();
            div()
                .id(gpui::SharedString::from(key))
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(2.))
                .on_mouse_move(cx.listener(move |this, event, _, cx| {
                    this.paint_item_mode(&paint_item, event, cx);
                }))
                .child(div().min_w(px(146.)).flex_1().child(title))
                .children(self.display_mode_buttons(&item, selected, cx))
                .into_any_element()
        }));
    }

    pub(super) fn display_mode_buttons(
        &self,
        item: &ItemModeRow,
        selected: DisplayMode,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        [
            (DisplayMode::Both, "アイコン＋文字"),
            (DisplayMode::IconOnly, "アイコン"),
            (DisplayMode::TextOnly, "文字"),
            (DisplayMode::Hidden, "非表示"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (mode, title))| {
            self.control_button(
                ("display-mode", index),
                Choice::new(title, Control::ItemMode(item.clone(), mode)).marked(selected == mode),
                cx,
            )
        })
        .collect()
    }

    pub(super) fn begin_item_mode_paint(
        &mut self,
        item: &ItemModeRow,
        mode: DisplayMode,
        extend: bool,
        cx: &mut Context<Self>,
    ) {
        if extend {
            self.select_item_mode(item, mode, true, cx);
            return;
        }
        self.finish_item_mode_paint();
        let key = item.key().to_owned();
        let changed = self.apply_item_modes(&item.keys[item.range_from(None)], mode, cx);
        self.settings_panel.item_mode_anchor = Some(key.clone());
        self.settings_panel.item_mode_paint = Some(ItemModePaint {
            mode,
            last: key,
            changed,
        });
    }

    pub(super) fn select_item_mode(
        &mut self,
        item: &ItemModeRow,
        mode: DisplayMode,
        extend: bool,
        cx: &mut Context<Self>,
    ) {
        self.finish_item_mode_paint();
        let anchor = self
            .settings_panel
            .item_mode_anchor
            .as_ref()
            .filter(|key| extend && item.keys.contains(key));
        let range = item.range_from(anchor);
        if anchor.is_none() {
            self.settings_panel.item_mode_anchor = Some(item.key().to_owned());
        }
        if self.apply_item_modes(&item.keys[range], mode, cx) {
            self.settings.0.1.save(&self.settings.0.0.borrow());
        }
    }

    pub(super) fn paint_item_mode(
        &mut self,
        item: &ItemModeRow,
        event: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.finish_item_mode_paint();
            return;
        }
        let Some(mut paint) = self.settings_panel.item_mode_paint.take() else {
            return;
        };
        if &paint.last != item.key() && item.keys.contains(&paint.last) {
            let range = item.range_from(Some(&paint.last));
            paint.changed |= self.apply_item_modes(&item.keys[range], paint.mode, cx);
            item.key().clone_into(&mut paint.last);
        }
        self.settings_panel.item_mode_paint = Some(paint);
    }

    fn apply_item_modes(
        &self,
        keys: &[ItemModeKey],
        mode: DisplayMode,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut prefs = self.settings.0.0.borrow_mut();
        let mut changed = false;
        if let Some(ItemModeKey::Menu(profile, surface, _)) = keys.first() {
            let mut entries = menu_entries(&prefs, *profile, *surface);
            for entry in &mut entries {
                if keys.iter().any(|key| matches!(key, ItemModeKey::Menu(_, _, menu_key) if *menu_key == entry.key))
                    && entry.mode(&prefs.appearance) != mode
                {
                    entry.set_mode(mode);
                    changed = true;
                }
            }
            if changed {
                prefs.context_layouts.set(*profile, *surface, entries);
            }
        } else {
            for key in keys {
                if let ItemModeKey::Appearance(key) = key
                    && prefs.appearance.item_mode(key) != mode
                {
                    prefs.appearance.set_item_mode(key, mode);
                    changed = true;
                }
            }
        }
        drop(prefs);
        if changed {
            cx.refresh_windows();
        }
        changed
    }

    pub(in crate::ui) fn finish_item_mode_paint(&mut self) {
        if let Some(paint) = self.settings_panel.item_mode_paint.take() {
            self.settings_panel.item_mode_anchor = Some(paint.last);
            if paint.changed {
                self.settings.0.1.save(&self.settings.0.0.borrow());
            }
        }
    }

    pub(super) fn reset_item_mode_selection(&mut self) {
        self.finish_item_mode_paint();
        self.settings_panel.item_mode_anchor = None;
    }

    fn column_setting(
        &self,
        index: usize,
        prefs: &ColumnPrefs,
        count: usize,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let column = prefs.column;
        let key = column as usize;
        let width = if prefs.automatic {
            self.details_columns
                .measured_width(column)
                .unwrap_or(prefs.width)
        } else {
            prefs.width
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(
                div().flex_1().min_w(px(118.)).child(
                    self.control_button(
                        ("visible-column", key),
                        Choice::new(column_label(column), Control::ColumnVisible(column))
                            .marked(prefs.visible)
                            .if_enabled(column != Column::Name),
                        cx,
                    ),
                ),
            )
            .child(
                div()
                    .w(px(54.))
                    .text_color(color(Role::Muted))
                    .child(if prefs.automatic {
                        "自動".into()
                    } else {
                        format!("{width} px")
                    }),
            )
            .children([
                self.control_button(
                    ("narrow-column", key),
                    Choice::new("縮小", Control::ColumnWidth(column, -24))
                        .leading(Icon::Remove)
                        .if_enabled(width > ColumnPrefs::MIN_MANUAL_WIDTH),
                    cx,
                ),
                self.control_button(
                    ("widen-column", key),
                    Choice::new("拡大", Control::ColumnWidth(column, 24))
                        .leading(Icon::Add)
                        .if_enabled(width < ColumnPrefs::MAX_WIDTH),
                    cx,
                ),
                self.control_button(
                    ("raise-column", key),
                    Choice::new("上へ", Control::ColumnMove(column, -1))
                        .leading(Icon::ArrowUp)
                        .if_enabled(index > 0),
                    cx,
                ),
                self.control_button(
                    ("lower-column", key),
                    Choice::new("下へ", Control::ColumnMove(column, 1))
                        .leading(Icon::ArrowDown)
                        .if_enabled(index + 1 < count),
                    cx,
                ),
            ])
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Category, ContextMenuStyle, Filter, ItemModeKey, ItemModeRow, Theme, ThemeKind,
        index_memory_label,
    };

    #[test]
    fn search_index_memory_labels_unlimited_and_finite_presets() {
        assert_eq!(index_memory_label(0), "制限なし");
        assert_eq!(index_memory_label(180), "180 MiB");
        assert_eq!(index_memory_label(1024), "1 GiB");
    }

    #[test]
    fn item_mode_ranges_include_both_ends_and_use_the_visible_order() {
        let key = |value: &str| ItemModeKey::Appearance(value.to_owned());
        let keys: std::rc::Rc<[ItemModeKey]> =
            ["one", "three", "five"].into_iter().map(key).collect();
        let top = ItemModeRow {
            keys: keys.clone(),
            index: 0,
        };
        let bottom = ItemModeRow { keys, index: 2 };
        assert_eq!(top.range_from(Some(&key("five"))), 0..=2);
        assert_eq!(bottom.range_from(Some(&key("one"))), 0..=2);
        assert_eq!(bottom.range_from(Some(&key("two"))), 2..=2);
        assert_eq!(bottom.range_from(Some(&key("five"))), 2..=2);
    }

    #[test]
    fn whitespace_search_keeps_the_selected_category() {
        let filter = Filter::new(Category::Display, " \t　\n ");
        assert!(!filter.searching());
        assert!(filter.includes(Category::Display, &["サイズ"]));
        assert!(!filter.includes(Category::Interaction, &["ファイルを開く"]));
    }

    #[test]
    fn search_matches_all_words_across_languages_categories_and_fields() {
        let filter = Filter::new(Category::Display, "　外観 ＧｉｔＨｕＢ　ｄＡＲＫ ");
        assert!(filter.includes(Category::Theme, &["GitHub Dark", "テーマ ダーク"]));
        assert!(!filter.includes(Category::Theme, &["GitHub Light", "テーマ ライト"]));
        assert!(!filter.includes(Category::Display, &["GitHub Dark"]));
        assert!(
            !Filter::new(Category::Interaction, "存在しない設定")
                .includes(Category::Display, &["名前"])
        );
        assert!(
            Filter::new(Category::Interaction, "幅 SIZE")
                .includes(Category::Display, &["サイズ", "幅 size"])
        );
        assert!(
            Filter::new(Category::Display, "項目の表示").includes(Category::Toolbar, &["戻る"])
        );
    }

    #[test]
    fn appearance_groups_include_system_and_all_presets_once() {
        let filter = Filter::new(Category::Theme, "");
        let themes = |kind| {
            filter
                .themes(kind)
                .map(|(_, theme)| theme)
                .collect::<Vec<_>>()
        };
        assert_eq!(themes(ThemeKind::System), [Theme::System]);
        assert_eq!(
            themes(ThemeKind::Light),
            [
                Theme::Light,
                Theme::GitHubLight,
                Theme::VisualStudioLight,
                Theme::LightOwl,
                Theme::SolarizedLight,
            ],
        );
        let grouped = [ThemeKind::System, ThemeKind::Light, ThemeKind::Dark]
            .into_iter()
            .flat_map(|kind| filter.themes(kind).map(|(index, _)| index));
        let mut indexes = grouped.collect::<Vec<_>>();
        indexes.sort_unstable();
        assert_eq!(indexes, (0..Theme::ALL.len()).collect::<Vec<_>>());
    }

    #[test]
    fn theme_search_keeps_only_matching_groups() {
        let filter = Filter::new(Category::Display, "外観 ＧｉｔＨｕＢ ｄＡＲＫ");
        assert!(filter.themes(ThemeKind::System).next().is_none());
        assert!(filter.themes(ThemeKind::Light).next().is_none());
        let dark = filter.themes(ThemeKind::Dark).map(|(_, theme)| theme);
        assert!(dark.eq([Theme::GitHubDark]));
    }

    #[test]
    fn context_menu_style_is_searchable_across_categories() {
        fn styles(filter: &Filter) -> impl Iterator<Item = ContextMenuStyle> + '_ {
            filter.menu_styles().map(|(_, style, _)| style)
        }
        let appearance = Filter::new(Category::Theme, "");
        assert_eq!(styles(&appearance).next(), None);
        let all = Filter::new(Category::Theme, "右クリック ＭＥＮＵ");
        assert!(styles(&all).eq([
            ContextMenuStyle::Altove,
            ContextMenuStyle::WindowsClassic,
            ContextMenuStyle::AltoveWindows,
            ContextMenuStyle::WindowsThemed,
        ]));
        let windows = Filter::new(Category::Theme, "コンテキストメニュー NATIVE");
        assert!(styles(&windows).eq([ContextMenuStyle::WindowsClassic]));
        let combined = Filter::new(Category::Theme, "右クリック 統合");
        assert!(styles(&combined).eq([ContextMenuStyle::AltoveWindows]));
    }
}
