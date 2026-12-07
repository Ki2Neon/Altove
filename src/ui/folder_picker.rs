use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, FocusHandle, KeyDownEvent, ScrollStrategy,
    Stateful, UniformListScrollHandle, Window, deferred, div, prelude::*, px, uniform_list,
};

use crate::{
    browser::{Entry, Event, RequestKey},
    input::{Input, InputEvent},
    theme::{Role, color, scrim},
};

use super::{
    Explorer, action_style, address,
    icons::{Icon, action_icon, icon},
};

// Explorer tabs are numbered starting from one.
pub(super) const VIEW_ID: u64 = 0;

#[derive(Default)]
struct Listing {
    pending: Option<(u64, PathBuf)>,
    current: Option<PathBuf>,
    entries: Arc<[Entry]>,
    selected: Option<usize>,
    message: Option<String>,
}

impl Listing {
    fn accepts(&self, generation: u64, path: &Path) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(active, target)| *active == generation && target == path)
    }

    fn add_target(&self, text: &str, composing: bool) -> Option<&Path> {
        self.current
            .as_deref()
            .filter(|path| self.pending.is_none() && !composing && path.to_string_lossy() == text)
    }
}

pub(super) struct FolderPicker {
    pub(super) launcher: FocusHandle,
    path: Entity<Input>,
    home: FocusHandle,
    parent: FocusHandle,
    list: FocusHandle,
    cancel: FocusHandle,
    add: FocusHandle,
    scroll: UniformListScrollHandle,
    generation: u64,
    listing: Option<Listing>,
}

impl FolderPicker {
    pub(super) fn new(window: &Window, cx: &mut Context<Explorer>) -> Self {
        let path = cx.new(|cx| Input::new("フォルダーのパス", cx).with_composition_events());
        cx.subscribe_in(&path, window, Explorer::folder_picker_input)
            .detach();
        Self {
            launcher: cx.focus_handle(),
            path,
            home: cx.focus_handle(),
            parent: cx.focus_handle(),
            list: cx.focus_handle(),
            cancel: cx.focus_handle(),
            add: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            generation: 0,
            listing: None,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.listing.is_some()
    }
}

impl Explorer {
    pub(super) fn open_folder_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let initial = self.current().path().unwrap_or(&self.home).to_path_buf();
        self.folder_picker.listing = Some(Listing::default());
        self.folder_picker.scroll = UniformListScrollHandle::new();
        self.request_picker_folder(initial, cx);
        window.focus(&self.folder_picker.path.read(cx).focus);
        self.folder_picker.path.update(cx, Input::select_all);
    }

    pub(super) fn close_folder_picker(&mut self) {
        if self.folder_picker.listing.take().is_some() {
            self.browser.close(VIEW_ID);
        }
    }

    fn dismiss_folder_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_folder_picker();
        window.focus(&self.folder_picker.launcher);
        cx.notify();
    }

    fn request_picker_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(listing) = &mut self.folder_picker.listing else {
            return;
        };
        self.folder_picker.generation = self.folder_picker.generation.wrapping_add(1);
        let generation = self.folder_picker.generation;
        listing.pending = Some((generation, path.clone()));
        listing.message = None;
        self.folder_picker.path.update(cx, |input, cx| {
            input.set(path.to_string_lossy().into_owned(), cx);
        });
        let mut options = self.listing_options(&path);
        options.sort = crate::prefs::Column::Name;
        options.descending = false;
        self.browser.request_folders(
            RequestKey {
                view: VIEW_ID,
                generation,
            },
            path,
            options,
        );
        cx.notify();
    }

    fn folder_picker_input(
        &mut self,
        input: &Entity<Input>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(listing) = &mut self.folder_picker.listing else {
            return;
        };
        match event {
            InputEvent::Changed => {
                if listing.pending.take().is_some() {
                    self.browser.close(VIEW_ID);
                }
                listing.message = None;
                cx.notify();
            }
            InputEvent::Commit => {
                let text = input.read(cx).value();
                let base = listing.current.as_deref().unwrap_or(&self.home);
                let path = if text.is_empty() {
                    None
                } else if base.to_string_lossy() == text {
                    Some(base.to_owned())
                } else {
                    address::resolve(base, text).and_then(|path| std::path::absolute(path).ok())
                };
                if let Some(path) = path {
                    self.request_picker_folder(path, cx);
                } else {
                    listing.message = Some("有効なフォルダーのパスを入力してください".into());
                    cx.notify();
                }
            }
            InputEvent::Revert => self.dismiss_folder_picker(window, cx),
        }
    }

    pub(super) fn folder_picker_event(
        &mut self,
        event: Event,
        key: RequestKey,
        cx: &mut Context<Self>,
    ) {
        let Some(listing) = &mut self.folder_picker.listing else {
            return;
        };
        match event {
            Event::Finished {
                path,
                entries,
                warning,
                ..
            } if listing.accepts(key.generation, &path) => {
                listing.current = Some(path);
                listing.entries = entries;
                listing.selected = None;
                listing.pending = None;
                listing.message = warning;
                self.folder_picker.scroll = UniformListScrollHandle::new();
                cx.notify();
            }
            Event::Failed { path, message, .. } if listing.accepts(key.generation, &path) => {
                listing.pending = None;
                listing.message = Some(message);
                cx.notify();
            }
            _ => {}
        }
    }

    fn add_picker_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.folder_picker.path.read(cx);
        let Some(path) = self
            .folder_picker
            .listing
            .as_ref()
            .and_then(|listing| listing.add_target(input.value(), input.is_composing()))
            .map(Path::to_path_buf)
        else {
            return;
        };
        if self.quick_access_id(&path).is_some() {
            if let Some(listing) = &mut self.folder_picker.listing {
                listing.message = Some("このフォルダーはクイックアクセスに追加済みです".into());
            }
            cx.notify();
            return;
        }
        self.add_quick_access(&path, cx);
        self.dismiss_folder_picker(window, cx);
    }

    fn picker_parent(&self) -> Option<&Path> {
        self.folder_picker
            .listing
            .as_ref()?
            .current
            .as_deref()?
            .parent()
    }

    fn open_picker_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if let Some(path) = self
            .folder_picker
            .listing
            .as_ref()
            .and_then(|listing| listing.entries.get(row))
            .map(|entry| entry.path.clone())
        {
            self.request_picker_folder(path, cx);
        }
    }

    fn folder_picker_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let picker = &mut self.folder_picker;
        let Some(listing) = &mut picker.listing else {
            return;
        };
        let input = picker.path.read(cx);
        match event.keystroke.key.as_str() {
            "escape" if !input.is_composing() => self.dismiss_folder_picker(window, cx),
            "tab" => {
                let mut order = Vec::with_capacity(6);
                order.push(&picker.home);
                if listing.current.as_deref().and_then(Path::parent).is_some() {
                    order.push(&picker.parent);
                }
                order.extend([&input.focus, &picker.list, &picker.cancel]);
                if listing
                    .add_target(input.value(), input.is_composing())
                    .is_some()
                {
                    order.push(&picker.add);
                }
                let current = order.iter().position(|handle| handle.is_focused(window));
                let next = if event.keystroke.modifiers.shift {
                    current
                        .and_then(|index| index.checked_sub(1))
                        .unwrap_or(order.len() - 1)
                } else {
                    current.map_or(0, |index| (index + 1) % order.len())
                };
                window.focus(order[next]);
            }
            "enter" if picker.list.is_focused(window) => {
                if let Some(row) = listing.selected {
                    self.open_picker_row(row, cx);
                }
            }
            key @ ("up" | "down") if picker.list.is_focused(window) => {
                if let Some(last) = listing.entries.len().checked_sub(1) {
                    let row = listing.selected.map_or(0, |row| {
                        if key == "up" {
                            row.saturating_sub(1)
                        } else {
                            (row + 1).min(last)
                        }
                    });
                    listing.selected = Some(row);
                    picker.scroll.scroll_to_item(row, ScrollStrategy::Top);
                    cx.notify();
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        window.prevent_default();
    }

    pub(super) fn render_folder_picker(&self, cx: &Context<Self>) -> impl IntoElement {
        let picker = &self.folder_picker;
        let listing = picker.listing.as_ref().expect("folder picker is open");
        let input = picker.path.read(cx);
        let can_add = listing
            .add_target(input.value(), input.is_composing())
            .is_some();
        let can_go_up = self.picker_parent().is_some();
        let rows = listing.entries.len();
        let entity = cx.entity();
        let list = uniform_list("folder-picker-rows", rows, move |range, _, app| {
            entity.update(app, |this, cx| {
                range
                    .map(|index| this.picker_row(index, cx))
                    .collect::<Vec<_>>()
            })
        })
        .track_scroll(picker.scroll.clone())
        .flex_1()
        .min_h_0();
        let status = if let Some(message) = &listing.message {
            message.as_str()
        } else if listing.pending.is_some() {
            "読み込み中…"
        } else if rows == 0 && listing.current.is_some() {
            "サブフォルダーがありません"
        } else {
            ""
        };

        deferred(
            div()
                .id("folder-picker-backdrop")
                .absolute()
                .inset_0()
                .p_4()
                .flex()
                .items_center()
                .justify_center()
                .occlude()
                .bg(scrim())
                .on_key_down(cx.listener(Self::folder_picker_keys))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .max_w(px(620.))
                        .h_full()
                        .max_h(px(440.))
                        .rounded_lg()
                        .border_1()
                        .border_color(color(Role::Border))
                        .bg(color(Role::Surface))
                        .shadow_lg()
                        .p_4()
                        .gap_3()
                        .child(div().text_lg().child("追加するフォルダーを選択"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    picker_button(
                                        "folder-picker-home",
                                        "ホーム",
                                        &picker.home,
                                        true,
                                        false,
                                    )
                                    .child(icon(Icon::Home, px(16.), color(Role::Ink)))
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.request_picker_folder(this.home.clone(), cx);
                                        },
                                    )),
                                )
                                .child(
                                    picker_button(
                                        "folder-picker-parent",
                                        "上へ",
                                        &picker.parent,
                                        can_go_up,
                                        false,
                                    )
                                    .when(
                                        can_go_up,
                                        |button| {
                                            button.on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(path) =
                                                    this.picker_parent().map(Path::to_owned)
                                                {
                                                    this.request_picker_folder(path, cx);
                                                }
                                            }))
                                        },
                                    ),
                                )
                                .child(div().flex_1().min_w_0().child(picker.path.clone())),
                        )
                        .child(
                            div()
                                .id("folder-picker-list")
                                .track_focus(&picker.list)
                                .tab_index(0)
                                .flex()
                                .flex_1()
                                .min_h_0()
                                .overflow_hidden()
                                .border_1()
                                .border_color(color(Role::Border))
                                .focus(|body| body.border_color(color(Role::Accent)))
                                .child(list),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .text_color(color(Role::Muted))
                                        .child(status.to_owned()),
                                )
                                .child(
                                    picker_button(
                                        "folder-picker-cancel",
                                        "キャンセル",
                                        &picker.cancel,
                                        true,
                                        true,
                                    )
                                    .child(action_icon(Icon::Close, px(16.)))
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.dismiss_folder_picker(window, cx);
                                        },
                                    )),
                                )
                                .child(
                                    picker_button(
                                        "folder-picker-add",
                                        "このフォルダーを追加",
                                        &picker.add,
                                        can_add,
                                        false,
                                    )
                                    .when(can_add, |button| {
                                        button.border_color(color(Role::Accent)).on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.add_picker_folder(window, cx);
                                            }),
                                        )
                                    }),
                                ),
                        ),
                ),
        )
        .priority(1)
    }

    fn picker_row(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        let Some((entry, selected)) = self.folder_picker.listing.as_ref().and_then(|listing| {
            listing
                .entries
                .get(index)
                .map(|entry| (entry, listing.selected == Some(index)))
        }) else {
            return div().h(px(29.)).into_any_element();
        };
        let label = entry.name.to_string_lossy().into_owned();
        let foreground = if selected {
            Role::SelectionText
        } else {
            Role::Ink
        };
        div()
            .id(("folder-picker-row", index))
            .h(px(29.))
            .w_full()
            .flex()
            .min_w_0()
            .items_center()
            .gap_2()
            .px_2()
            .cursor_pointer()
            .text_color(color(foreground))
            .when(selected, |row| row.bg(color(Role::Selected)))
            .when(!selected, |row| row.hover(|row| row.bg(color(Role::Hover))))
            .child(icon(Icon::Folder, px(17.), color(foreground)))
            .child(div().min_w_0().truncate().child(label))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if let Some(listing) = &mut this.folder_picker.listing {
                    listing.selected = Some(index);
                    window.focus(&this.folder_picker.list);
                    if event.click_count() >= 2 {
                        this.open_picker_row(index, cx);
                    }
                    cx.notify();
                }
            }))
            .into_any_element()
    }
}

fn picker_button(
    id: &'static str,
    title: &'static str,
    focus: &FocusHandle,
    enabled: bool,
    cancel: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .track_focus(focus)
        .tab_index(0)
        .tab_stop(enabled)
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(color(Role::Border))
        .text_color(color(if enabled { Role::Ink } else { Role::Muted }))
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .when(!cancel, |button| {
                    button
                        .hover(|button| button.bg(color(Role::Hover)))
                        .focus(|button| button.border_color(color(Role::Accent)))
                })
                .when(cancel, action_style::highlight)
        })
        .child(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_picker_rejects_stale_results_and_unverified_drafts() {
        let latest = PathBuf::from(r"C:\Latest");
        let old = PathBuf::from(r"C:\Verified");
        let mut listing = Listing {
            pending: Some((2, latest.clone())),
            current: Some(old.clone()),
            ..Listing::default()
        };
        assert!(!listing.accepts(1, &latest));
        assert!(!listing.accepts(2, &old));
        assert!(listing.accepts(2, &latest));
        assert!(listing.add_target(r"C:\Verified", false).is_none());
        listing.pending = None;
        assert!(!listing.accepts(2, &latest));
        assert!(listing.add_target(r"C:\Latest", false).is_none());
        assert!(listing.add_target(r"C:\Verified", true).is_none());
        assert_eq!(
            listing.add_target(r"C:\Verified", false),
            Some(old.as_path())
        );
    }
}
