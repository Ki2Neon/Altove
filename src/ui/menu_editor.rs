use std::collections::{BTreeMap, HashMap};

use gpui::{AnyElement, Context, SharedString, Stateful, Window, div, point, prelude::*, px};

use crate::{
    native_menu::{MenuPresentation, MenuTarget, NativeOutcome, ThemedContent},
    prefs::context_layouts::{MenuEntry, MenuKey, MenuProfile, MenuSurface},
    theme::{Role, color},
};

use super::{
    Explorer, ItemId, Location, MenuFallback, context_layout::entries_with_defaults, owner_hwnd,
    screen_position,
};

#[derive(Default)]
pub(in crate::ui) struct MenuEditor {
    profile: MenuProfile,
    surface: MenuSurface,
    inventory: BTreeMap<MenuSurface, BTreeMap<String, String>>,
    status: Option<SharedString>,
    capture: Option<(u64, MenuSurface)>,
}

impl MenuEditor {
    fn entries(&self, preferences: &crate::prefs::Preferences) -> Vec<MenuEntry> {
        let saved = preferences.context_layouts.get(self.profile, self.surface);
        let mut entries = entries_with_defaults(self.profile, self.surface, saved);
        for entry in &mut entries {
            if let MenuKey::Altove(key) = &entry.key
                && !saved
                    .unwrap_or_default()
                    .iter()
                    .any(|row| row.key == entry.key)
            {
                entry.visible =
                    preferences.appearance.item_mode(key) != crate::prefs::DisplayMode::Hidden;
            }
        }
        entries
    }
}

#[derive(Clone)]
enum Edit {
    Move(MenuKey, isize),
    Toggle(MenuKey),
    DeleteSeparator(MenuKey),
    AddSeparator,
    AddWindows(String),
    Reset,
}

impl Explorer {
    pub(in crate::ui) fn menu_layout_settings(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let editor = &self.menu_editor;
        let profile = editor.profile;
        let surface = editor.surface;
        let entries = editor.entries(&self.settings.0.0.borrow());
        let altove: HashMap<_, _> = self.menu_display_items().into_iter().collect();
        let inventory = editor.inventory.get(&surface);
        let mut controls = Vec::new();
        controls.push(
            div()
                .pt_2()
                .text_color(color(Role::Ink))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child("メニュー項目の配置")
                .into_any_element(),
        );
        controls.push(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(MenuProfile::ALL.into_iter().enumerate().map(|(i, value)| {
                    button(("menu-profile", i), value.title(), value == profile, true).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.menu_editor.profile = value;
                            cx.notify();
                        }),
                    )
                }))
                .into_any_element(),
        );
        controls.push(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(MenuSurface::ALL.into_iter().enumerate().map(|(i, value)| {
                    button(("menu-surface", i), value.title(), value == surface, true).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.menu_editor.surface = value;
                            cx.notify();
                        }),
                    )
                }))
                .into_any_element(),
        );
        controls.push(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(self.menu_edit_button(
                    "menu-add-separator",
                    "区切り線を追加",
                    Edit::AddSeparator,
                    cx,
                ))
                .child(self.menu_edit_button("menu-reset", "初期配置に戻す", Edit::Reset, cx))
                .into_any_element(),
        );
        for (index, entry) in entries.iter().enumerate() {
            let separator = matches!(entry.key, MenuKey::Separator(_));
            let (title, canonical) = match &entry.key {
                MenuKey::Altove(key) => (altove.get(key).unwrap_or(key).as_str(), None),
                MenuKey::Windows(key) => (
                    inventory
                        .and_then(|items| items.get(key))
                        .map_or("Windows の操作", String::as_str),
                    Some(key.as_str()),
                ),
                MenuKey::WindowsGroup => ("未配置の Windows 項目", None),
                MenuKey::Separator(_) => ("区切り線", None),
            };
            let key = entry.key.clone();
            let up = key.clone();
            let down = key.clone();
            let toggle = key.clone();
            let end = entries.len();
            controls.push(
                div()
                    .id(("menu-editor-item", index))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(color(Role::Border))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(125.))
                            .flex()
                            .flex_col()
                            .text_color(color(if entry.visible {
                                Role::Ink
                            } else {
                                Role::Muted
                            }))
                            .child(title.to_owned())
                            .when_some(canonical, |label, key| {
                                label.child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(color(Role::Muted))
                                        .child(key.to_owned()),
                                )
                            }),
                    )
                    .child(button("up", "上へ", false, index > 0).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if index > 0 {
                                this.edit_menu_layout(Edit::Move(up.clone(), -1), cx);
                            }
                        },
                    )))
                    .child(
                        button("down", "下へ", false, index + 1 < end).on_click(cx.listener(
                            move |this, _, _, cx| {
                                if index + 1 < end {
                                    this.edit_menu_layout(Edit::Move(down.clone(), 1), cx);
                                }
                            },
                        )),
                    )
                    .child(
                        button(
                            "visibility",
                            if entry.visible { "表示" } else { "非表示" },
                            entry.visible,
                            true,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.edit_menu_layout(Edit::Toggle(toggle.clone()), cx);
                        })),
                    )
                    .when(separator, |row| {
                        row.child(self.menu_edit_button(
                            "delete",
                            "削除",
                            Edit::DeleteSeparator(key),
                            cx,
                        ))
                    })
                    .into_any_element(),
            );
        }
        if profile == MenuProfile::Combined {
            controls.push(
                div()
                    .pt_2()
                    .text_color(color(Role::Ink))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("現在の Windows 項目")
                    .into_any_element(),
            );
            controls.push(
                button(
                    "menu-capture",
                    "現在の場所から項目を取得",
                    false,
                    editor.capture.is_none(),
                )
                .on_click(
                    cx.listener(|this, _, window, cx| this.capture_menu_inventory(window, cx)),
                )
                .into_any_element(),
            );
            if let Some(status) = &editor.status {
                controls.push(
                    div()
                        .text_color(color(Role::Muted))
                        .child(status.clone())
                        .into_any_element(),
                );
            }
            if let Some(inventory) = inventory {
                for (index, (key, title)) in inventory.iter().enumerate() {
                    let placed = entries
                        .iter()
                        .any(|entry| matches!(&entry.key, MenuKey::Windows(id) if id == key));
                    controls.push(
                        div()
                            .id(("menu-inventory-item", index))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .child(
                                div().flex_1().flex().flex_col().child(title.clone()).child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(color(Role::Muted))
                                        .child(key.clone()),
                                ),
                            )
                            .when(!placed, |row| {
                                row.child(self.menu_edit_button(
                                    "add",
                                    "個別に配置",
                                    Edit::AddWindows(key.clone()),
                                    cx,
                                ))
                            })
                            .into_any_element(),
                    );
                }
            }
        }
        controls
    }

    fn menu_edit_button(
        &self,
        id: impl Into<gpui::ElementId>,
        title: &'static str,
        edit: Edit,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        button(id, title, false, true).on_click(cx.listener(move |this, _, _, cx| {
            this.edit_menu_layout(edit.clone(), cx);
        }))
    }

    fn edit_menu_layout(&mut self, edit: Edit, cx: &mut Context<Self>) {
        let profile = self.menu_editor.profile;
        let surface = self.menu_editor.surface;
        if matches!(edit, Edit::Reset) {
            self.change_preferences(|prefs| prefs.context_layouts.reset(profile, surface), cx);
            return;
        }
        let mut entries = self.menu_editor.entries(&self.settings.0.0.borrow());
        if apply_edit(&mut entries, edit) {
            self.change_preferences(
                |prefs| prefs.context_layouts.set(profile, surface, entries),
                cx,
            );
        }
    }

    fn capture_menu_inventory(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.menu_editor.capture.is_some()
            || self.native_command_running()
            || self.operation.is_some()
        {
            return;
        }
        self.dismiss_menu();
        let surface = self.menu_editor.surface;
        let tab = self.current();
        let recycle_bin = tab.location == Some(Location::RecycleBin);
        let target = if tab.pending.is_some() {
            None
        } else {
            match surface {
                MenuSurface::Background if !recycle_bin => tab
                    .path()
                    .map(|path| MenuTarget::Background(path.to_path_buf())),
                MenuSurface::Selection
                    if !recycle_bin
                        && !tab.selected.is_empty()
                        && self.has_windows_menu_target() =>
                {
                    match tab.selected.iter().next() {
                        Some(ItemId::File(_)) => Some(MenuTarget::Paths(tab.selected_paths())),
                        Some(ItemId::Shell(_)) => Some(MenuTarget::Shell(self.selected_shell())),
                        None => None,
                    }
                }
                MenuSurface::Recycle if recycle_bin && !tab.selected.is_empty() => {
                    Some(MenuTarget::Shell(self.selected_shell()))
                }
                _ => None,
            }
        };
        let Some(target) = target else {
            self.menu_editor.status = Some(
                match surface {
                    MenuSurface::Selection => "同じ場所の項目を選択してから取得する",
                    MenuSurface::Background => "フォルダーを開いてから取得する",
                    MenuSurface::Recycle => "ごみ箱の項目を選択してから取得する",
                }
                .into(),
            );
            cx.notify();
            return;
        };
        let at = point(px(0.), px(0.));
        let owner = owner_hwnd(window);
        let Some(position) = (owner != 0)
            .then(|| screen_position(owner, at, window))
            .flatten()
        else {
            return;
        };
        let fallback = MenuFallback {
            at,
            key: tab.key(),
            query: tab.query_generation,
            selected: tab.selected.clone(),
            confirmed: false,
            themed: true,
            extended: false,
            windows_only: true,
            surface,
        };
        if let Some(token) = self.start_windows_menu(
            &fallback,
            MenuPresentation::Themed {
                canonical_verbs: true,
            },
            owner,
            position,
            target,
        ) {
            self.menu_editor.capture = Some((token, surface));
            self.menu_editor.status = Some("Windows の項目を読み込み中…".into());
        } else {
            self.menu_editor.status = Some("Windows の項目を取得できない".into());
        }
        cx.notify();
    }

    pub(super) fn is_menu_inventory(&self, token: u64) -> bool {
        self.menu_editor
            .capture
            .is_some_and(|(current, _)| current == token)
    }

    pub(super) fn cancel_menu_inventory(&mut self) {
        if self.menu_editor.capture.take().is_some() {
            self.menu_editor.status = Some("項目の取得を取り消した".into());
        }
    }

    pub(super) fn receive_menu_inventory(
        &mut self,
        result: Result<NativeOutcome, String>,
        in_scope: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((_, surface)) = self.menu_editor.capture.take() else {
            return;
        };
        self.menu_editor.status = Some(if !in_scope {
            "場所や選択が変わったため、項目の取得を取り消した".into()
        } else if let Ok(NativeOutcome::Themed(content)) = result {
            let items = canonical_items(content);
            let count = items.len();
            self.menu_editor.inventory.insert(surface, items);
            if count == 0 {
                "個別に配置できる項目がない".into()
            } else {
                format!("個別に配置できる項目 {count} 件").into()
            }
        } else {
            "Windows の項目を取得できない".into()
        });
        self.dismiss_menu();
        cx.notify();
    }
}

fn canonical_items(content: ThemedContent) -> BTreeMap<String, String> {
    content
        .rows
        .into_iter()
        .filter_map(|row| Some((row.canonical?, row.title)))
        .collect()
}

fn apply_edit(rows: &mut Vec<MenuEntry>, edit: Edit) -> bool {
    match edit {
        Edit::Move(key, delta) => {
            let Some(from) = rows.iter().position(|row| row.key == key) else {
                return false;
            };
            let Some(to) = from.checked_add_signed(delta).filter(|to| *to < rows.len()) else {
                return false;
            };
            rows.swap(from, to);
        }
        Edit::Toggle(key) => {
            let Some(row) = rows.iter_mut().find(|row| row.key == key) else {
                return false;
            };
            row.visible = !row.visible;
        }
        Edit::DeleteSeparator(key) => {
            let Some(index) = rows
                .iter()
                .position(|row| row.key == key && matches!(row.key, MenuKey::Separator(_)))
            else {
                return false;
            };
            rows.remove(index);
        }
        Edit::AddSeparator => {
            let Some(id) = (1..=u32::MAX)
                .find(|id| !rows.iter().any(|row| row.key == MenuKey::Separator(*id)))
            else {
                return false;
            };
            let index = rows.len().saturating_sub(1);
            rows.insert(
                index,
                MenuEntry {
                    key: MenuKey::Separator(id),
                    visible: true,
                },
            );
        }
        Edit::AddWindows(id) => {
            let key = MenuKey::Windows(id);
            if rows.iter().any(|row| row.key == key) {
                return false;
            }
            let index = rows
                .iter()
                .position(|row| row.key == MenuKey::WindowsGroup)
                .unwrap_or(rows.len());
            rows.insert(index, MenuEntry { key, visible: true });
        }
        Edit::Reset => return false,
    }
    true
}

fn button(
    id: impl Into<gpui::ElementId>,
    title: &'static str,
    active: bool,
    enabled: bool,
) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(color(Role::Border))
        .text_color(color(if active {
            Role::SelectionText
        } else if enabled {
            Role::Ink
        } else {
            Role::Muted
        }))
        .when(active, |button| button.bg(color(Role::Selected)))
        .when(enabled, |button| {
            button
                .tab_index(0)
                .cursor_pointer()
                .focus(|button| button.border_color(color(Role::Accent)))
                .when(!active, |button| {
                    button.hover(|button| button.bg(color(Role::Hover)))
                })
        })
        .child(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_separators_and_windows_ids_respect_boundaries() {
        let mut rows = vec![MenuEntry {
            key: MenuKey::WindowsGroup,
            visible: true,
        }];
        assert!(!apply_edit(
            &mut rows,
            Edit::Move(MenuKey::WindowsGroup, -1)
        ));
        assert!(!apply_edit(&mut rows, Edit::Move(MenuKey::WindowsGroup, 1)));
        assert!(apply_edit(&mut rows, Edit::AddWindows("copy".into())));
        assert!(!apply_edit(&mut rows, Edit::AddWindows("copy".into())));
        assert_eq!(rows[0].key, MenuKey::Windows("copy".into()));
        assert!(apply_edit(
            &mut rows,
            Edit::Toggle(MenuKey::Windows("copy".into()))
        ));
        assert!(!rows[0].visible);
        assert!(apply_edit(&mut rows, Edit::AddSeparator));
        assert!(apply_edit(
            &mut rows,
            Edit::DeleteSeparator(MenuKey::Separator(1))
        ));
        assert!(!apply_edit(
            &mut rows,
            Edit::DeleteSeparator(MenuKey::Separator(1))
        ));
    }
}
