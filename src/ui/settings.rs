use std::{ops::RangeInclusive, rc::Rc};

use gpui::{
    AnyElement, Context, Entity, FocusHandle, MouseButton, MouseMoveEvent, Pixels, ScrollHandle,
    Window, deferred, div, point, prelude::*, px,
};

use crate::{
    input::{Input, InputEvent},
    prefs::{
        Column, ColumnPrefs, ContextMenuStyle, DisplayMode, NarrowMode, Preferences, Startup,
        ViewPrefs,
    },
    theme::{Role, Theme, ThemeKind, color, scrim},
    ui::{
        icons::{Icon, icon},
        layout::{TOOLBAR_COMMANDS, TOOLBAR_EXTRA, installed_font_families},
        scrolling::{WheelState, scrollbars_with_wheel},
    },
};

use super::{Choice, Control, Explorer, LAYOUTS, Toggle, column_label, layout_label};

pub(in crate::ui) struct SettingsPanel {
    query: Entity<Input>,
    focus: FocusHandle,
    category: Category,
    scroll: ScrollHandle,
    wheel: WheelState,
    font_picker: bool,
    fonts: Option<Vec<String>>,
    item_mode_anchor: Option<String>,
    item_mode_paint: Option<ItemModePaint>,
}

#[derive(Clone)]
pub(super) struct ItemModeRow {
    keys: Rc<[String]>,
    index: usize,
}

impl ItemModeRow {
    fn key(&self) -> &str {
        &self.keys[self.index]
    }

    fn range_from(&self, anchor: Option<&str>) -> RangeInclusive<usize> {
        let first = anchor
            .and_then(|key| self.keys.iter().position(|visible| visible == key))
            .unwrap_or(self.index);
        first.min(self.index)..=first.max(self.index)
    }
}

struct ItemModePaint {
    mode: DisplayMode,
    last: String,
    changed: bool,
}

impl SettingsPanel {
    pub(in crate::ui) fn new(window: &Window, cx: &mut Context<Explorer>) -> Self {
        let query = cx.new(|cx| Input::new("設定を検索", cx));
        cx.subscribe_in(&query, window, Explorer::settings_search_event)
            .detach();
        Self {
            query,
            focus: cx.focus_handle(),
            category: Category::Appearance,
            scroll: ScrollHandle::new(),
            wheel: WheelState::default(),
            font_picker: false,
            fonts: None,
            item_mode_anchor: None,
            item_mode_paint: None,
        }
    }

    fn reset_scroll(&self) {
        self.wheel.cancel_animation();
        self.scroll.set_offset(point(px(0.), px(0.)));
    }

    fn clear_query(&self, cx: &mut Context<Explorer>) {
        self.query
            .update(cx, |input, cx| input.set(String::new(), cx));
        self.reset_scroll();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Category {
    Appearance,
    Typography,
    ItemDisplay,
    Files,
    Interaction,
    Columns,
    StartupHistory,
    Navigation,
}

impl Category {
    const ALL: [Self; 8] = [
        Self::Appearance,
        Self::Typography,
        Self::ItemDisplay,
        Self::Files,
        Self::Interaction,
        Self::Columns,
        Self::StartupHistory,
        Self::Navigation,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Appearance => "外観",
            Self::Typography => "フォントと幅",
            Self::ItemDisplay => "項目の表示",
            Self::Files => "ファイル表示",
            Self::Interaction => "操作",
            Self::Columns => "列",
            Self::StartupHistory => "起動・履歴",
            Self::Navigation => "ナビゲーション",
        }
    }

    fn search_terms(self) -> &'static str {
        match self {
            Self::Appearance => "appearance style",
            Self::Typography => "font typography sizing narrow panes フォント 文字 サイズ 境界",
            Self::ItemDisplay => "display per item icon visibility toolbar menu アイコン 表示",
            Self::Files => "view files display",
            Self::Interaction => "interaction behavior",
            Self::Columns => "columns details",
            Self::StartupHistory => "startup history",
            Self::Navigation => "navigation sidebar quick access",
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
                        Category::Appearance,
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
        ]
        .into_iter()
        .enumerate()
        .filter(|(_, (_, title, terms))| {
            self.includes(
                Category::Interaction,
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

const INPUT_OPTIONS: [(Toggle, &str, &str); 3] = [
    (
        Toggle::SingleClick,
        "シングルクリックで開く",
        "クリック 開く mouse single click",
    ),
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
        self.settings_panel.category = Category::Navigation;
        self.settings_panel.clear_query(cx);
        self.set_settings(true, window, cx);
    }

    pub(in crate::ui) fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_settings(!self.modal_settings, window, cx);
    }

    pub(super) fn set_settings(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_menu();
        self.reset_item_mode_selection();
        self.modal_settings = show;
        if show {
            self.focus_settings_search(window, cx);
        } else {
            self.settings_panel.clear_query(cx);
            window.focus(&self.list_focus);
        }
        cx.notify();
    }

    pub(super) fn focus_settings_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        let query = &self.settings_panel.query;
        window.focus(&query.read(cx).focus);
        query.update(cx, Input::select_all);
    }

    pub(super) fn revert_settings_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_panel.query.read(cx).value().is_empty() {
            self.set_settings(false, window, cx);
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
                    self.settings_panel.reset_scroll();
                    cx.notify();
                }
                InputEvent::Revert => self.revert_settings_search(window, cx),
                InputEvent::Commit => {}
            }
        }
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
                                .child(category.title()),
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
            .children(groups);
        deferred(
            div()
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
                                                div()
                                                    .id("clear-settings-search")
                                                    .tab_index(0)
                                                    .cursor_pointer()
                                                    .p_1()
                                                    .rounded_md()
                                                    .focus(|row| row.bg(color(Role::Selected)))
                                                    .hover(|row| row.bg(color(Role::Hover)))
                                                    .child(icon(
                                                        Icon::Close,
                                                        px(18.),
                                                        color(Role::Ink),
                                                    ))
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.reset_item_mode_selection();
                                                            this.settings_panel.clear_query(cx);
                                                            this.focus_settings_search(window, cx);
                                                            cx.notify();
                                                        },
                                                    )),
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
                                        .children(categories),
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
        let includes = |fields: &[&str]| filter.includes(category, fields);
        let mut rows = Vec::new();
        match category {
            Category::Appearance => {
                for (kind, heading) in [
                    (ThemeKind::System, None),
                    (ThemeKind::Light, Some("ライトテーマ")),
                    (ThemeKind::Dark, Some("ダークテーマ")),
                ] {
                    let themes = filter
                        .themes(kind)
                        .map(|(index, theme)| {
                            self.control_button(
                                ("theme-setting", index),
                                Choice::new(theme.label(), Control::Theme(theme))
                                    .marked(theme == prefs.theme)
                                    .swatches(theme.swatches()),
                                cx,
                            )
                        })
                        .collect::<Vec<_>>();
                    if themes.is_empty() {
                        continue;
                    }
                    if let Some(heading) = heading {
                        rows.push(
                            div()
                                .pt_3()
                                .text_color(color(Role::Muted))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(heading)
                                .into_any_element(),
                        );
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
            Category::Typography => {
                self.typography_settings(filter, prefs, cx, &mut rows);
            }
            Category::ItemDisplay => {
                self.display_settings(filter, prefs, cx, &mut rows);
            }
            Category::Files => {
                rows.extend(self.setting_toggles("file-option", FILE_OPTIONS, includes, prefs, cx));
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
                    rows.push(
                        div()
                            .text_color(color(Role::Muted))
                            .child("表示形式")
                            .into_any_element(),
                    );
                    rows.push(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(layouts)
                            .into_any_element(),
                    );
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
            }
            Category::Interaction => {
                rows.extend(self.setting_toggles(
                    "input-option",
                    INPUT_OPTIONS,
                    includes,
                    prefs,
                    cx,
                ));
                if includes(&[
                    "スムーズスクロール",
                    "scroll animation wheel ホイール アニメーション",
                ]) {
                    rows.push(
                        self.control_button(
                            "smooth-scroll",
                            Choice::new("スムーズスクロール", Control::SmoothWheel)
                                .marked(prefs.appearance.smooth_wheel),
                            cx,
                        ),
                    );
                }
                let mut styles = filter.menu_styles().peekable();
                if styles.peek().is_some() {
                    rows.push(
                        div()
                            .pt_3()
                            .text_color(color(Role::Muted))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("右クリックメニュー")
                            .into_any_element(),
                    );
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
            }
            Category::Columns => {
                for (index, setting) in view.columns.iter().enumerate() {
                    let terms = match setting.column {
                        Column::Name => "name filename",
                        Column::Kind => "種類 type kind",
                        Column::Modified => "更新日 modified changed time date",
                        Column::Created => "作成日 created time date",
                        Column::Size => "容量 size bytes",
                    };
                    if includes(&[
                        column_label(setting.column),
                        terms,
                        "幅 順序 表示 width order visibility",
                    ]) {
                        rows.push(
                            self.column_setting(index, setting, view.columns.len(), cx)
                                .into_any_element(),
                        );
                    }
                }
            }
            Category::StartupHistory => {
                let startups = [
                    (Startup::Home, "ホーム", "home"),
                    (Startup::ThisPc, "PC", "this pc computer"),
                    (Startup::Last, "最後のフォルダー", "last folder restore"),
                ];
                for (index, (startup, title, terms)) in startups.into_iter().enumerate() {
                    if includes(&[title, terms, "起動時の場所 startup location"]) {
                        if rows.is_empty() {
                            rows.push(
                                div()
                                    .text_color(color(Role::Muted))
                                    .child("起動時の場所")
                                    .into_any_element(),
                            );
                        }
                        rows.push(
                            self.control_button(
                                ("startup-setting", index),
                                Choice::new(title, Control::Startup(startup))
                                    .marked(startup == prefs.startup),
                                cx,
                            )
                            .into_any_element(),
                        );
                    }
                }
                let recent_title = "最近使った項目を表示";
                if includes(&[recent_title, "履歴 recents recent files"]) {
                    rows.push(
                        self.control_button(
                            "show-recents",
                            Choice::new(recent_title, Control::Toggle(Toggle::Recents))
                                .marked(prefs.show_recents),
                            cx,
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
            }
            Category::Navigation => {
                if includes(&[
                    "クイックアクセス ショートカット フォルダー グループ 区切り線 並べ替え",
                ]) {
                    rows.push(self.navigation_settings(cx));
                }
            }
        }
        rows
    }

    fn setting_toggles(
        &self,
        id: &'static str,
        options: impl IntoIterator<Item = (Toggle, &'static str, &'static str)>,
        includes: impl Fn(&[&str]) -> bool,
        prefs: &Preferences,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        options
            .into_iter()
            .enumerate()
            .filter(|(_, (_, title, terms))| includes(&[title, terms]))
            .map(|(index, (toggle, title, _))| {
                self.control_button(
                    (id, index),
                    Choice::new(title, Control::Toggle(toggle)).marked(toggle.checked(prefs)),
                    cx,
                )
                .into_any_element()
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
        let visible = |fields: &[&str]| filter.includes(Category::Typography, fields);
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
        let groups = [
            ("ツールバー", toolbar),
            ("Altove メニュー", self.menu_display_items()),
            ("ナビゲーション", self.navigation_display_items()),
        ]
        .map(|(heading, mut items)| {
            items.retain(|(_, title)| {
                filter.includes(
                    Category::ItemDisplay,
                    &[heading, title, "アイコン 文字 非表示"],
                )
            });
            (heading, items)
        });
        let keys: Rc<[String]> = groups
            .iter()
            .flat_map(|(_, items)| items.iter().map(|(key, _)| key.clone()))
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
        let mut index = 0;
        for (heading, items) in groups {
            if items.is_empty() {
                continue;
            }
            rows.push(
                div()
                    .text_color(color(Role::Muted))
                    .pt_2()
                    .child(heading)
                    .into_any_element(),
            );
            rows.extend(items.into_iter().map(|(key, title)| {
                let selected = prefs.appearance.item_mode(&key);
                let item = ItemModeRow {
                    keys: keys.clone(),
                    index,
                };
                index += 1;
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
                    .children(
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
                                Choice::new(title, Control::ItemMode(item.clone(), mode))
                                    .marked(selected == mode),
                                cx,
                            )
                        }),
                    )
                    .into_any_element()
            }));
        }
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
            .as_deref()
            .filter(|key| extend && item.keys.iter().any(|visible| visible.as_str() == *key));
        let range = item.range_from(anchor);
        if anchor.is_none() {
            self.settings_panel.item_mode_anchor = Some(item.key().to_owned());
        }
        if self.apply_item_modes(&item.keys[range], mode, cx) {
            self.settings.0.1.save(&self.settings.0.0.borrow());
        }
    }

    fn paint_item_mode(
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
        if paint.last != item.key() {
            let range = item.range_from(Some(&paint.last));
            paint.changed |= self.apply_item_modes(&item.keys[range], paint.mode, cx);
            item.key().clone_into(&mut paint.last);
        }
        self.settings_panel.item_mode_paint = Some(paint);
    }

    fn apply_item_modes(&self, keys: &[String], mode: DisplayMode, cx: &mut Context<Self>) -> bool {
        let mut prefs = self.settings.0.0.borrow_mut();
        let mut changed = false;
        for key in keys {
            if prefs.appearance.item_mode(key) != mode {
                if mode == DisplayMode::Both {
                    prefs.appearance.items.remove(key);
                } else {
                    prefs.appearance.items.insert(key.clone(), mode);
                }
                changed = true;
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

    fn reset_item_mode_selection(&mut self) {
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
        let width = prefs.width;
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
                    .child(format!("{width} px")),
            )
            .children([
                self.control_button(
                    ("narrow-column", key),
                    Choice::new("縮小", Control::ColumnWidth(column, -24))
                        .leading(Icon::Remove)
                        .if_enabled(width > 48),
                    cx,
                ),
                self.control_button(
                    ("widen-column", key),
                    Choice::new("拡大", Control::ColumnWidth(column, 24))
                        .leading(Icon::Add)
                        .if_enabled(width < 2048),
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
    use super::{Category, ContextMenuStyle, Filter, ItemModeRow, Theme, ThemeKind};

    #[test]
    fn item_mode_ranges_include_both_ends_and_use_the_visible_order() {
        let keys: std::rc::Rc<[String]> = ["one", "three", "five"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let top = ItemModeRow {
            keys: keys.clone(),
            index: 0,
        };
        let bottom = ItemModeRow { keys, index: 2 };
        assert_eq!(top.range_from(Some("five")), 0..=2);
        assert_eq!(bottom.range_from(Some("one")), 0..=2);
        assert_eq!(bottom.range_from(Some("two")), 2..=2);
        assert_eq!(bottom.range_from(Some("five")), 2..=2);
    }

    #[test]
    fn whitespace_search_keeps_the_selected_category() {
        let filter = Filter::new(Category::Columns, " \t　\n ");
        assert!(!filter.searching());
        assert!(filter.includes(Category::Columns, &["サイズ"]));
        assert!(!filter.includes(Category::Files, &["隠しファイル"]));
    }

    #[test]
    fn search_matches_all_words_across_languages_categories_and_fields() {
        let filter = Filter::new(Category::Columns, "　外観 ＧｉｔＨｕＢ　ｄＡＲＫ ");
        assert!(filter.includes(Category::Appearance, &["GitHub Dark", "テーマ ダーク"]));
        assert!(!filter.includes(Category::Appearance, &["GitHub Light", "テーマ ライト"]));
        assert!(!filter.includes(Category::Files, &["GitHub Dark"]));
        assert!(
            !Filter::new(Category::Files, "存在しない設定").includes(Category::Columns, &["名前"])
        );
        assert!(
            Filter::new(Category::Files, "幅 SIZE")
                .includes(Category::Columns, &["サイズ", "幅 size"])
        );
    }

    #[test]
    fn appearance_groups_include_system_and_all_presets_once() {
        let filter = Filter::new(Category::Appearance, "");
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
        let filter = Filter::new(Category::Columns, "外観 ＧｉｔＨｕＢ ｄＡＲＫ");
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
        let appearance = Filter::new(Category::Appearance, "");
        assert_eq!(styles(&appearance).next(), None);
        let all = Filter::new(Category::Appearance, "右クリック ＭＥＮＵ");
        assert!(styles(&all).eq([
            ContextMenuStyle::Altove,
            ContextMenuStyle::WindowsClassic,
            ContextMenuStyle::AltoveWindows,
        ]));
        let windows = Filter::new(Category::Appearance, "コンテキストメニュー NATIVE");
        assert!(styles(&windows).eq([ContextMenuStyle::WindowsClassic]));
        let combined = Filter::new(Category::Appearance, "右クリック 統合");
        assert!(styles(&combined).eq([ContextMenuStyle::AltoveWindows]));
    }
}
