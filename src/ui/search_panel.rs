use std::{cell::Cell, rc::Rc};

use gpui::{Bounds, Context, Entity, Pixels, Window, deferred, div, prelude::*, px};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
};

use crate::{
    browser::EntryKind,
    input::{Input, InputEvent},
    search::{self, Filter, Target},
    theme::{Role, color},
};

use super::{
    Explorer,
    icons::{Icon, icon},
    layout::LabelTooltip,
    views::{ButtonState, button_frame},
};

pub(super) struct SearchPanel {
    pub(super) open: bool,
    pub(super) disk_index: CacheClear,
    pub(super) content_index: CacheClear,
    extension: Entity<Input>,
    invalid_extension: bool,
}

#[derive(Default)]
pub(super) struct CacheClear {
    pub(super) running: bool,
    pub(super) message: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) enum StoredSearchIndex {
    NameAndPath,
    Contents,
}

impl StoredSearchIndex {
    fn clear_status(self, panel: &mut SearchPanel) -> &mut CacheClear {
        match self {
            Self::NameAndPath => &mut panel.disk_index,
            Self::Contents => &mut panel.content_index,
        }
    }
}

impl SearchPanel {
    pub(super) fn new(window: &Window, cx: &mut Context<Explorer>) -> Self {
        let extension = cx.new(|cx| Input::new("例 txt", cx));
        cx.subscribe_in(&extension, window, |this, _, event, _, cx| match event {
            InputEvent::Commit => this.apply_search_extension(cx),
            InputEvent::Changed => {
                this.search_panel.invalid_extension = false;
                cx.notify();
            }
            InputEvent::Revert => {}
        })
        .detach();
        Self {
            open: false,
            disk_index: CacheClear::default(),
            content_index: CacheClear::default(),
            extension,
            invalid_extension: false,
        }
    }
}

const TARGETS: [(Target, &str); 3] = [
    (Target::Name, "名前"),
    (Target::Path, "パス"),
    (Target::Content, "ファイル内"),
];

fn extension_filter(value: &str) -> Result<Option<String>, ()> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let value = value
        .strip_prefix("*.")
        .or_else(|| value.strip_prefix('.'))
        .unwrap_or(value);
    if value.is_empty()
        || value.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '.' | '/' | '\\' | '*' | '?')
        })
    {
        return Err(());
    }
    Ok(Some(value.to_lowercase()))
}

impl Explorer {
    pub(super) fn search_field(&self, width: Pixels, cx: &Context<Self>) -> impl IntoElement {
        let trigger = Rc::new(Cell::<Option<Bounds<Pixels>>>::new(None));
        let measured_trigger = Rc::clone(&trigger);
        let target = self.current().search_spec.target;
        let filtered = !self.current().search_spec.filter.is_empty();
        let name = match target {
            Target::Name => "名前",
            Target::Path => "パス",
            Target::Content => "本文",
        };
        div()
            .relative()
            .flex()
            .items_center()
            .flex_shrink_0()
            .w(width)
            .on_children_prepainted(move |bounds, _, _| {
                measured_trigger.set(bounds.get(1).copied())
            })
            .child(div().min_w_0().flex_1().child(self.query.clone()))
            .child(
                button_frame(
                    "search-target-button",
                    ButtonState::toggle(self.search_panel.open || filtered),
                    false,
                )
                .tab_index(0)
                .flex()
                .items_center()
                .justify_center()
                .px_1()
                .w(px(58.))
                .flex_shrink_0()
                .whitespace_nowrap()
                .child(name)
                .child(icon(
                    Icon::ExpandMore,
                    px(14.),
                    color(if self.search_panel.open || filtered {
                        Role::SelectionText
                    } else {
                        Role::Muted
                    }),
                ))
                .tooltip(|_, app| {
                    app.new(|_| LabelTooltip("検索対象と絞り込み".into()))
                        .into()
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.search_panel.open = !this.search_panel.open;
                    if this.search_panel.open {
                        this.completion.invalidate();
                        let extension = this.current().search_spec.filter.extension.clone();
                        this.search_panel
                            .extension
                            .update(cx, |input, cx| input.set(extension.unwrap_or_default(), cx));
                        this.search_panel.invalid_extension = false;
                        window.focus(&this.list_focus);
                    }
                    cx.notify();
                })),
            )
            .when(self.search_panel.open, |field| {
                field.child(deferred(self.search_options_panel(trigger, cx)))
            })
    }

    fn search_options_panel(
        &self,
        trigger: Rc<Cell<Option<Bounds<Pixels>>>>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let spec = &self.current().search_spec;
        let prefs = self.settings.0.0.borrow();
        let attributes = [
            (FILE_ATTRIBUTE_READONLY, "読み取り専用", true),
            (FILE_ATTRIBUTE_ARCHIVE, "アーカイブ", true),
            (FILE_ATTRIBUTE_HIDDEN, "隠し", prefs.show_hidden),
            (FILE_ATTRIBUTE_SYSTEM, "システム", prefs.show_system),
        ];
        div()
            .id("search-options-panel")
            .absolute()
            .right_0()
            .top(px(36.))
            .w(px(352.))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .rounded_md()
            .shadow_lg()
            .border_1()
            .border_color(color(Role::Border))
            .bg(color(Role::Panel))
            .occlude()
            .on_mouse_down_out(
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    if !trigger
                        .get()
                        .is_some_and(|bounds| bounds.contains(&event.position))
                    {
                        this.search_panel.open = false;
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .children(
                        TARGETS
                            .into_iter()
                            .enumerate()
                            .map(|(index, (target, label))| {
                                button_frame(
                                    ("search-target", index),
                                    ButtonState::toggle(target == spec.target),
                                    false,
                                )
                                .tab_index(0)
                                .flex_1()
                                .text_center()
                                .child(label)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.search_panel.open = false;
                                        let selected = &mut this.current_mut().search_spec;
                                        if selected.target != target {
                                            selected.target = target;
                                            if target == Target::Content
                                                && selected.filter.kind
                                                    == Some(EntryKind::Directory)
                                            {
                                                selected.filter.kind = None;
                                            }
                                            this.restart_search(cx);
                                        }
                                        window.focus(&this.query.read(cx).focus);
                                        cx.notify();
                                    },
                                ))
                            }),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(color(Role::Muted))
                    .child("拡張子"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.search_panel.extension.clone()),
                    )
                    .child(
                        button_frame("apply-extension-filter", ButtonState::Off, false)
                            .tab_index(0)
                            .child("適用")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.apply_search_extension(cx)),
                            ),
                    ),
            )
            .when(self.search_panel.invalid_extension, |panel| {
                panel.child(div().text_xs().child("拡張子を1つ入力（例 txt）"))
            })
            .child(
                div().flex().gap_1().children(
                    [
                        (None, "すべて"),
                        (Some(EntryKind::File), "ファイル"),
                        (Some(EntryKind::Directory), "フォルダー"),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, (kind, label))| {
                        let enabled =
                            spec.target != Target::Content || kind != Some(EntryKind::Directory);
                        button_frame(
                            ("search-kind", index),
                            if enabled {
                                ButtonState::toggle(spec.filter.kind == kind)
                            } else {
                                ButtonState::Disabled
                            },
                            false,
                        )
                        .when(enabled, |button| {
                            button
                                .tab_index(0)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let field = &mut this.current_mut().search_spec.filter.kind;
                                    if *field != kind {
                                        *field = kind;
                                        this.restart_search(cx);
                                    }
                                }))
                        })
                        .child(label)
                    }),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(attributes.into_iter().map(|(mask, label, enabled)| {
                        let active = spec.filter.required_attributes & mask.0 != 0;
                        button_frame(
                            ("search-attribute", mask.0 as usize),
                            if enabled {
                                ButtonState::toggle(active)
                            } else {
                                ButtonState::Disabled
                            },
                            false,
                        )
                        .child(label)
                        .when(enabled, |button| {
                            button
                                .tab_index(0)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.current_mut().search_spec.filter.required_attributes ^=
                                        mask.0;
                                    this.restart_search(cx);
                                }))
                        })
                    })),
            )
            .when(spec.target == Target::Content, |panel| {
                panel.child(
                    button_frame("search-cp932", ButtonState::toggle(spec.cp932), false)
                        .tab_index(0)
                        .child("BOM なしを CP932 で読む")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let spec = &mut this.current_mut().search_spec;
                            spec.cp932 = !spec.cp932;
                            this.restart_search(cx);
                        })),
                )
            })
            .when(!spec.filter.is_empty(), |panel| {
                panel.child(
                    button_frame("clear-search-filters", ButtonState::Off, true)
                        .tab_index(0)
                        .child("絞り込みを解除")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.current_mut().search_spec.filter = Filter::default();
                            this.search_panel
                                .extension
                                .update(cx, |input, cx| input.set(String::new(), cx));
                            this.search_panel.invalid_extension = false;
                            this.restart_search(cx);
                        })),
                )
            })
    }

    fn apply_search_extension(&mut self, cx: &mut Context<Self>) {
        let Ok(extension) = extension_filter(self.search_panel.extension.read(cx).value()) else {
            self.search_panel.invalid_extension = true;
            cx.notify();
            return;
        };
        let filter = &mut self.current_mut().search_spec.filter.extension;
        if *filter != extension {
            *filter = extension;
            self.restart_search(cx);
        }
    }

    pub(super) fn dismiss_search_options(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !std::mem::take(&mut self.search_panel.open) {
            return false;
        }
        window.focus(&self.query.read(cx).focus);
        cx.notify();
        true
    }

    pub(super) fn set_search_index_disk_gib(&mut self, gib: u32, cx: &mut Context<Self>) {
        let gib = gib.min(search::MAX_DISK_INDEX_GIB);
        if self.settings.0.0.borrow().search_index_disk_gib == gib {
            return;
        }
        self.change_preferences(|prefs| prefs.search_index_disk_gib = gib, cx);
        search::set_disk_index_gib(gib);
    }

    pub(super) fn clear_stored_search_index(
        &mut self,
        index: StoredSearchIndex,
        cx: &mut Context<Self>,
    ) {
        let status = index.clear_status(&mut self.search_panel);
        if status.running {
            return;
        }
        status.running = true;
        status.message = None;
        let clear = cx.background_executor().spawn(async move {
            match index {
                StoredSearchIndex::NameAndPath => ("名前・パス索引", search::clear_disk_index()),
                StoredSearchIndex::Contents => ("本文索引", search::clear_content_cache()),
            }
        });
        cx.spawn(async move |view, cx| {
            let (label, result) = clear.await;
            let _ = view.update(cx, |this, cx| {
                let status = index.clear_status(&mut this.search_panel);
                status.running = false;
                status.message = Some(match result {
                    Ok(()) => format!("{label}を消去しました"),
                    Err(error) => format!("{label}を消去できません · {error}"),
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::extension_filter;

    #[test]
    fn search_extension_filter_accepts_one_extension_and_empty_input() {
        assert_eq!(extension_filter(""), Ok(None));
        assert_eq!(extension_filter("  *.TXT "), Ok(Some("txt".into())));
        assert_eq!(extension_filter(".文書"), Ok(Some("文書".into())));
        for invalid in [".", "*. ", "txt md \t", "name.txt", "sub/txt", "txt*"] {
            assert_eq!(extension_filter(invalid), Err(()), "{invalid}");
        }
    }
}
