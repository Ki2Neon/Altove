use gpui::{AnyElement, Context, Entity, Window, div, prelude::*, px, rgb};

use crate::{
    input::{Input, InputEvent},
    prefs::Preferences,
    theme::{CustomPalette, Role, ThemeChoice, color, parse_rgb, window_is_dark},
    ui::icons::Icon,
};

use super::{Choice, Control, Explorer};

pub(super) struct ThemeEditor {
    source: Option<u64>,
    name: Entity<Input>,
    colors: [Entity<Input>; Role::ALL.len()],
    error: Option<&'static str>,
}

impl ThemeEditor {
    fn new(
        source: Option<u64>,
        name: String,
        palette: CustomPalette,
        window: &Window,
        cx: &mut Context<Explorer>,
    ) -> Self {
        Self {
            source,
            name: Self::input("テーマ名", name, window, cx),
            colors: Role::ALL.map(|role| {
                Self::input(
                    "#RRGGBB",
                    format!("#{:06X}", palette.color(role)),
                    window,
                    cx,
                )
            }),
            error: None,
        }
    }

    fn input(
        label: &'static str,
        value: String,
        window: &Window,
        cx: &mut Context<Explorer>,
    ) -> Entity<Input> {
        let field = cx.new(|cx| {
            let mut input = Input::new(label, cx);
            input.set(value, cx);
            input
        });
        cx.subscribe_in(&field, window, |this, _, event, window, cx| match event {
            InputEvent::Changed => {
                if let Some(editor) = &mut this.settings_panel.theme_editor {
                    editor.error = None;
                }
                cx.notify();
            }
            InputEvent::Revert if this.settings_panel.theme_editor.is_some() => {
                this.cancel_custom_theme(window, cx);
            }
            _ => {}
        })
        .detach();
        field
    }

    fn palette(&self, cx: &Context<Explorer>) -> Option<CustomPalette> {
        let mut palette = CustomPalette::from_preset(crate::theme::Theme::Light, false);
        for (role, input) in Role::ALL.into_iter().zip(&self.colors) {
            if input.read(cx).is_composing() {
                return None;
            }
            palette.set_color(role, parse_rgb(input.read(cx).value())?);
        }
        Some(palette)
    }

    fn name<'a>(
        &'a self,
        prefs: &Preferences,
        cx: &'a Context<Explorer>,
    ) -> Result<&'a str, &'static str> {
        let field = self.name.read(cx);
        let name = field.value().trim();
        if name.is_empty() || field.is_composing() {
            return Err("テーマ名を入力");
        }
        let normalized = name.to_lowercase();
        if prefs
            .custom_themes
            .iter()
            .any(|entry| Some(entry.id) != self.source && entry.name.to_lowercase() == normalized)
        {
            return Err("同じ名前のカスタムテーマがある");
        }
        if let Some(id) = self.source
            && !prefs.custom_themes.iter().any(|entry| entry.id == id)
        {
            return Err("編集中のテーマが削除された");
        }
        Ok(name)
    }
}

impl Explorer {
    pub(in crate::ui::controls) fn edit_custom_theme(
        &mut self,
        source: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dark = window_is_dark(window);
        let (name, palette) = {
            let prefs = self.settings.0.0.borrow();
            if let Some(id) = source {
                let Some(theme) = prefs.custom_themes.iter().find(|theme| theme.id == id) else {
                    return;
                };
                (theme.name.clone(), theme.palette)
            } else {
                (
                    String::new(),
                    CustomPalette::for_choice(prefs.theme, &prefs.custom_themes, dark),
                )
            }
        };
        self.settings_panel.theme_delete = None;
        self.settings_panel.category = super::Category::Theme;
        self.settings_panel.clear_query(cx);
        let editor = ThemeEditor::new(source, name, palette, window, cx);
        window.focus(&editor.name.read(cx).focus);
        self.settings_panel.theme_editor = Some(editor);
        cx.notify();
    }

    pub(in crate::ui::controls) fn save_custom_theme(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = &self.settings_panel.theme_editor else {
            return;
        };
        let Some(palette) = editor.palette(cx) else {
            return;
        };
        let Ok(name) = editor
            .name(&self.settings.0.0.borrow(), cx)
            .map(str::to_owned)
        else {
            return;
        };
        let source = editor.source;
        let mut saved = false;
        self.change_preferences(
            |prefs| {
                let id = if let Some(id) = source {
                    let Some(entry) = prefs.custom_themes.iter_mut().find(|entry| entry.id == id)
                    else {
                        return;
                    };
                    entry.name = name;
                    entry.palette = palette;
                    id
                } else {
                    let Some(id) = prefs.new_custom_theme(name, palette) else {
                        return;
                    };
                    id
                };
                prefs.theme = ThemeChoice::Custom { custom: id };
                saved = true;
            },
            cx,
        );
        if saved {
            self.cancel_custom_theme(window, cx);
        } else if let Some(editor) = &mut self.settings_panel.theme_editor {
            editor.error = Some("テーマを保存できなかった");
            cx.notify();
        }
    }

    pub(in crate::ui::controls) fn cancel_custom_theme(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings_panel.theme_editor = None;
        self.settings_panel.reset_scroll();
        self.focus_settings_search(window, cx);
        cx.notify();
    }

    pub(in crate::ui::controls) fn request_delete_theme(
        &mut self,
        id: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.settings_panel.theme_delete = id;
        cx.notify();
    }

    pub(in crate::ui::controls) fn confirm_delete_theme(
        &mut self,
        id: u64,
        cx: &mut Context<Self>,
    ) {
        if self.settings_panel.theme_delete != Some(id) {
            return;
        }
        self.settings_panel.theme_delete = None;
        self.change_preferences(|prefs| prefs.remove_custom_theme(id), cx);
    }

    pub(super) fn custom_theme_settings(
        &self,
        filter: &super::Filter,
        prefs: &Preferences,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let includes = |fields: &[&str]| filter.includes(super::Category::Theme, fields);
        if let Some(editor) = &self.settings_panel.theme_editor
            && !filter.searching()
        {
            let palette = editor.palette(cx);
            let name = editor.name(prefs, cx);
            let error = editor
                .error
                .or_else(|| name.err())
                .or_else(|| palette.is_none().then_some("色は #RRGGBB 形式で入力"));
            return vec![
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(super::setting_section(if editor.source.is_some() {
                        "カスタムテーマを編集"
                    } else {
                        "カスタムテーマを作成"
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().w(px(112.)).child("名前"))
                            .child(div().flex_1().min_w_0().child(editor.name.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_start()
                            .gap_3()
                            .child(
                                div().flex().flex_col().gap_1().children(
                                    Role::ALL.into_iter().zip(&editor.colors).map(
                                        |(role, input)| {
                                            let current = parse_rgb(input.read(cx).value());
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(div().w(px(112.)).child(role.label()))
                                                .child(div().w(px(122.)).child(input.clone()))
                                                .child(
                                                    div()
                                                        .size(px(18.))
                                                        .rounded_sm()
                                                        .border_1()
                                                        .border_color(color(Role::Border))
                                                        .when_some(current, |swatch, current| {
                                                            swatch.bg(rgb(current))
                                                        }),
                                                )
                                        },
                                    ),
                                ),
                            )
                            .when_some(palette, |fields, palette| {
                                fields.child(
                                    div()
                                        .flex_1()
                                        .min_w(px(160.))
                                        .child(theme_preview(palette))
                                        .when(palette.has_low_text_contrast(), |preview| {
                                            preview.child(
                                                div()
                                                    .text_color(color(Role::Muted))
                                                    .child("一部の文字のコントラストが低い"),
                                            )
                                        }),
                                )
                            }),
                    )
                    .when_some(error, |panel, error| {
                        panel.child(div().text_color(color(Role::Muted)).child(error))
                    })
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                self.control_button(
                                    "save-custom-theme",
                                    Choice::new("保存して適用", Control::SaveCustomTheme)
                                        .if_enabled(error.is_none()),
                                    cx,
                                ),
                            )
                            .child(self.control_button(
                                "cancel-custom-theme",
                                Choice::new("キャンセル", Control::CancelCustomTheme),
                                cx,
                            )),
                    )
                    .into_any_element(),
            ];
        }

        let mut rows = Vec::new();
        let mut custom = Vec::new();
        if includes(&[
            "カスタムテーマを作成",
            "custom theme create palette 色 配色",
        ]) {
            custom.push(
                self.control_button(
                    "create-custom-theme",
                    Choice::new("現在の配色から作成", Control::EditCustomTheme(None))
                        .leading(Icon::Add),
                    cx,
                ),
            );
        }
        for item in &prefs.custom_themes {
            if !includes(&[
                &item.name,
                "カスタムテーマ 変更 編集 削除 custom theme edit delete",
            ]) {
                continue;
            }
            let id = item.id;
            let mut row = div()
                .flex()
                .flex_col()
                .gap_1()
                .border_1()
                .border_color(color(Role::Border))
                .rounded_md()
                .p_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div().flex_1().min_w_0().child(
                                self.control_button(
                                    ("custom-theme", id as usize),
                                    Choice::new(
                                        item.name.clone(),
                                        Control::Theme(ThemeChoice::Custom { custom: id }),
                                    )
                                    .swatches(item.palette.swatches())
                                    .marked(prefs.theme == ThemeChoice::Custom { custom: id }),
                                    cx,
                                ),
                            ),
                        )
                        .child(
                            self.control_button(
                                ("edit-custom-theme", id as usize),
                                Choice::new("編集", Control::EditCustomTheme(Some(id)))
                                    .leading(Icon::Edit),
                                cx,
                            ),
                        )
                        .child(
                            self.control_button(
                                ("delete-custom-theme", id as usize),
                                Choice::new("削除", Control::RequestDeleteTheme(Some(id)))
                                    .leading(Icon::Delete),
                                cx,
                            ),
                        ),
                );
            if self.settings_panel.theme_delete == Some(id) {
                row = row.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .child(format!("「{}」を削除する", item.name))
                        .child(self.control_button(
                            ("confirm-delete-theme", id as usize),
                            Choice::new("削除する", Control::ConfirmDeleteTheme(id)),
                            cx,
                        ))
                        .child(self.control_button(
                            ("cancel-delete-theme", id as usize),
                            Choice::new("キャンセル", Control::RequestDeleteTheme(None)),
                            cx,
                        )),
                );
            }
            custom.push(row.into_any_element());
        }
        if !custom.is_empty() {
            rows.push(super::setting_section("カスタムテーマ").into_any_element());
            rows.extend(custom);
        }
        rows
    }
}

fn theme_preview(palette: CustomPalette) -> impl IntoElement {
    let paint = |role| rgb(palette.color(role));
    div()
        .flex()
        .flex_col()
        .rounded_md()
        .overflow_hidden()
        .border_1()
        .border_color(paint(Role::Border))
        .bg(paint(Role::Surface))
        .text_color(paint(Role::Ink))
        .child(div().px_2().py_1().bg(paint(Role::Bar)).child("プレビュー"))
        .child(
            div()
                .flex()
                .child(
                    div()
                        .px_2()
                        .py_1()
                        .bg(paint(Role::Panel))
                        .child("フォルダー"),
                )
                .child(
                    div()
                        .flex_1()
                        .px_2()
                        .py_1()
                        .text_color(paint(Role::Muted))
                        .child("一覧の補助文字"),
                ),
        )
        .child(
            div()
                .px_2()
                .py_1()
                .bg(paint(Role::Selected))
                .text_color(paint(Role::SelectionText))
                .child("選択中の項目"),
        )
        .child(
            div()
                .px_2()
                .py_1()
                .bg(paint(Role::Hover))
                .text_color(paint(Role::Accent))
                .child("ホバー中の項目"),
        )
}
