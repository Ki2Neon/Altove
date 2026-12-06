use gpui::{
    AnyElement, Context, Entity, FocusHandle, Pixels, ScrollHandle, Window, deferred, div, point,
    prelude::*, px,
};

use crate::{
    input::{Input, InputEvent},
    prefs::{Column, ColumnPrefs, ContextMenuStyle, Preferences, Startup, ViewPrefs},
    theme::{Role, Theme, ThemeKind, color, scrim},
    ui::{
        icons::{Icon, icon},
        scrolling::scrollbars,
    },
};

use super::{Choice, Control, Explorer, LAYOUTS, Toggle, column_label, layout_label};

pub(in crate::ui) struct SettingsPanel {
    query: Entity<Input>,
    focus: FocusHandle,
    category: Category,
    scroll: ScrollHandle,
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
        }
    }

    fn reset_scroll(&self) {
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
    Files,
    Interaction,
    Columns,
    StartupHistory,
}

impl Category {
    const ALL: [Self; 5] = [
        Self::Appearance,
        Self::Files,
        Self::Interaction,
        Self::Columns,
        Self::StartupHistory,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Appearance => "外観",
            Self::Files => "ファイル表示",
            Self::Interaction => "操作",
            Self::Columns => "列",
            Self::StartupHistory => "起動・履歴",
        }
    }

    fn search_terms(self) -> &'static str {
        match self {
            Self::Appearance => "appearance style",
            Self::Files => "view files display",
            Self::Interaction => "interaction behavior",
            Self::Columns => "columns details",
            Self::StartupHistory => "startup history",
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
    pub(in crate::ui) fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_settings(!self.modal_settings, window, cx);
    }

    pub(super) fn set_settings(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_menu();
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
                                .text_size(px(16.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(category.title()),
                        )
                        .children(controls),
                )
            })
            .collect::<Vec<_>>();
        let contents = div()
            .id("settings-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&panel.scroll)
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
                        .text_size(px(13.))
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
                                        .text_size(px(18.))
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
                                        .gap_1()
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
                                        .child(scrollbars(Some(panel.scroll.clone()), None)),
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
    use super::{Category, ContextMenuStyle, Filter, Theme, ThemeKind};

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
        let both = Filter::new(Category::Appearance, "右クリック ＭＥＮＵ");
        assert!(styles(&both).eq([ContextMenuStyle::Altove, ContextMenuStyle::WindowsClassic]));
        let windows = Filter::new(Category::Appearance, "コンテキストメニュー NATIVE");
        assert!(styles(&windows).eq([ContextMenuStyle::WindowsClassic]));
    }
}
