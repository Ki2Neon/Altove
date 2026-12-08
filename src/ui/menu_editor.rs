use std::{
    collections::{BTreeMap, HashMap},
    rc::Rc,
};

use gpui::{
    AnyElement, Context, CursorStyle, SharedString, Stateful, Window, div, point, prelude::*, px,
};

use crate::{
    native_menu::{MenuPresentation, MenuTarget, NativeOutcome, ThemedContent},
    prefs::{
        DisplayMode,
        context_layouts::{MenuEntry, MenuKey, MenuProfile, MenuSurface},
    },
    theme::{Role, color},
    ui::{
        action_style,
        icons::{Icon, icon},
        layout::LabelTooltip,
    },
};

use super::{
    Explorer, ItemId, Location, MenuFallback,
    context_layout::menu_entries,
    owner_hwnd, screen_position,
    settings::{ItemModeKey, ItemModeRow},
};

#[derive(Default)]
pub(in crate::ui) struct MenuEditor {
    profile: MenuProfile,
    surface: MenuSurface,
    inventory: BTreeMap<MenuSurface, BTreeMap<String, String>>,
    status: Option<SharedString>,
    capture: Option<(u64, MenuSurface)>,
    pub(super) show_defaults: bool,
}

#[derive(Clone)]
struct MenuDrag {
    profile: MenuProfile,
    surface: MenuSurface,
    key: MenuKey,
}

#[derive(Clone)]
enum Edit {
    Move(MenuKey, isize),
    Insert {
        source: MenuKey,
        target: MenuKey,
        after: bool,
    },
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
        let prefs = self.settings.0.0.borrow();
        let entries = menu_entries(&prefs, profile, surface);
        let keys: Rc<[ItemModeKey]> = entries
            .iter()
            .filter(|entry| matches!(entry.key, MenuKey::Altove(_) | MenuKey::Windows(_)))
            .map(|entry| ItemModeKey::Menu(profile, surface, entry.key.clone()))
            .collect();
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
                            this.reset_item_mode_selection();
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
                            this.reset_item_mode_selection();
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
        let mut mode_index = 0;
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
            let drag = MenuDrag {
                profile,
                surface,
                key: key.clone(),
            };
            let title: SharedString = title.to_owned().into();
            let preview = title.clone();
            let mode = entry.mode(&prefs.appearance);
            let item_mode =
                matches!(entry.key, MenuKey::Altove(_) | MenuKey::Windows(_)).then(|| {
                    let item = ItemModeRow {
                        keys: keys.clone(),
                        index: mode_index,
                    };
                    mode_index += 1;
                    item
                });
            let row = div()
                .id(("menu-editor-item", index))
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .child(
                    div()
                        .id("menu-move-handle")
                        .p_1()
                        .flex_shrink_0()
                        .cursor(CursorStyle::OpenHand)
                        .child(icon(Icon::DragIndicator, px(16.), color(Role::Muted)))
                        .tooltip(|_, app| {
                            app.new(|_| LabelTooltip("ドラッグして並べ替え".into()))
                                .into()
                        })
                        .on_drag(drag, move |_, _, _, app| {
                            app.new(|_| LabelTooltip(preview.clone()))
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(118.))
                        .flex()
                        .flex_col()
                        .text_color(color(if mode != DisplayMode::Hidden {
                            Role::Ink
                        } else {
                            Role::Muted
                        }))
                        .child(title)
                        .when_some(canonical, |label, key| {
                            label.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(color(Role::Muted))
                                    .child(key.to_owned()),
                            )
                        }),
                )
                .child(
                    reorder_button("up", "上へ", Icon::ArrowUp, index > 0).on_click(cx.listener(
                        move |this, _, _, cx| this.edit_menu_layout(Edit::Move(up.clone(), -1), cx),
                    )),
                )
                .child(
                    reorder_button("down", "下へ", Icon::ArrowDown, index + 1 < entries.len())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.edit_menu_layout(Edit::Move(down.clone(), 1), cx)
                        })),
                )
                .when_some(item_mode.clone(), |row, item| {
                    row.children(self.display_mode_buttons(&item, mode, cx))
                        .on_mouse_move(cx.listener(move |this, event, _, cx| {
                            this.paint_item_mode(&item, event, cx)
                        }))
                })
                .when(item_mode.is_none(), |row| {
                    row.child(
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
                })
                .when(separator, |row| {
                    row.child(self.menu_edit_button(
                        "delete",
                        "削除",
                        Edit::DeleteSeparator(key.clone()),
                        cx,
                    ))
                });
            controls.push(
                div()
                    .id(("menu-row-drop", index))
                    .relative()
                    .flex_shrink_0()
                    .child(row)
                    .child(menu_drop_zone(profile, surface, key.clone(), false, cx))
                    .child(menu_drop_zone(profile, surface, key, true, cx))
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
        controls.push(
            button(
                "menu-defaults",
                "サブメニュー・共通の既定表示",
                editor.show_defaults,
                true,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.reset_item_mode_selection();
                this.menu_editor.show_defaults = !this.menu_editor.show_defaults;
                cx.notify();
            }))
            .into_any_element(),
        );
        controls
    }

    fn menu_edit_button(
        &self,
        id: impl Into<gpui::ElementId>,
        title: &'static str,
        edit: Edit,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let red = matches!(edit, Edit::DeleteSeparator(_) | Edit::Reset);
        styled_button(id, title, false, true, red).on_click(cx.listener(move |this, _, _, cx| {
            this.edit_menu_layout(edit.clone(), cx);
        }))
    }

    fn edit_menu_layout(&mut self, edit: Edit, cx: &mut Context<Self>) {
        self.reset_item_mode_selection();
        let profile = self.menu_editor.profile;
        let surface = self.menu_editor.surface;
        if matches!(edit, Edit::Reset) {
            self.change_preferences(|prefs| prefs.context_layouts.reset(profile, surface), cx);
            return;
        }
        let mut entries = menu_entries(&self.settings.0.0.borrow(), profile, surface);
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
            sidebar: None,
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
        Edit::Insert {
            source,
            target,
            after,
        } => {
            let Some(from) = rows.iter().position(|row| row.key == source) else {
                return false;
            };
            let Some(target) = rows.iter().position(|row| row.key == target) else {
                return false;
            };
            let to = target + usize::from(after) - usize::from(from < target);
            if from == target || from == to {
                return false;
            }
            let row = rows.remove(from);
            rows.insert(to, row);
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
            rows.insert(index, MenuEntry::new(MenuKey::Separator(id)));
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
            rows.insert(index, MenuEntry::new(key));
        }
        Edit::Reset => return false,
    }
    true
}

fn menu_drop_zone(
    profile: MenuProfile,
    surface: MenuSurface,
    key: MenuKey,
    after: bool,
    cx: &Context<Explorer>,
) -> Stateful<gpui::Div> {
    let target = key.clone();
    div()
        .id(if after {
            "menu-insert-after"
        } else {
            "menu-insert-before"
        })
        .absolute()
        .left_0()
        .right_0()
        .h(px(7.))
        .when(after, |zone| zone.bottom_0())
        .when(!after, |zone| zone.top_0())
        .can_drop(move |drag, _, _| {
            drag.downcast_ref::<MenuDrag>().is_some_and(|drag| {
                drag.profile == profile && drag.surface == surface && drag.key != target
            })
        })
        .drag_over::<MenuDrag>(move |style, _, _, _| {
            let style = style.border_color(color(Role::Accent));
            if after {
                style.border_b_2()
            } else {
                style.border_t_2()
            }
        })
        .on_drop(cx.listener(move |this, drag: &MenuDrag, _, cx| {
            if this.menu_editor.profile == drag.profile && this.menu_editor.surface == drag.surface
            {
                this.edit_menu_layout(
                    Edit::Insert {
                        source: drag.key.clone(),
                        target: key.clone(),
                        after,
                    },
                    cx,
                );
            }
        }))
}

fn reorder_button(
    id: &'static str,
    title: &'static str,
    glyph: Icon,
    enabled: bool,
) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .p_1()
        .flex_shrink_0()
        .rounded_md()
        .when(enabled, |button| {
            button
                .tab_index(0)
                .cursor_pointer()
                .hover(|button| button.bg(color(Role::Hover)))
                .focus(|button| button.bg(color(Role::Selected)))
        })
        .tooltip(move |_, app| app.new(|_| LabelTooltip(title.into())).into())
        .child(icon(
            glyph,
            px(14.),
            color(if enabled { Role::Ink } else { Role::Muted }),
        ))
}

fn button(
    id: impl Into<gpui::ElementId>,
    title: &'static str,
    active: bool,
    enabled: bool,
) -> Stateful<gpui::Div> {
    styled_button(id, title, active, enabled, false)
}

fn styled_button(
    id: impl Into<gpui::ElementId>,
    title: &'static str,
    active: bool,
    enabled: bool,
    red: bool,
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
                .when(red, action_style::highlight)
                .when(!red, |button| {
                    button
                        .focus(|button| button.border_color(color(Role::Accent)))
                        .when(!active, |button| {
                            button.hover(|button| button.bg(color(Role::Hover)))
                        })
                })
        })
        .child(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_separators_and_windows_ids_respect_boundaries() {
        let mut rows = vec![MenuEntry::new(MenuKey::WindowsGroup)];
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

    #[test]
    fn editor_moves_by_key_across_hidden_rows_and_separators() {
        let first = MenuKey::Altove("menu:open".into());
        let separator = MenuKey::Separator(1);
        let last = MenuKey::Windows("properties".into());
        let mut rows = [first.clone(), separator.clone(), last.clone()]
            .map(MenuEntry::new)
            .to_vec();
        rows[0].set_mode(DisplayMode::IconOnly);
        rows[2].set_mode(DisplayMode::Hidden);
        assert!(apply_edit(
            &mut rows,
            Edit::Insert {
                source: first.clone(),
                target: last.clone(),
                after: true
            }
        ));
        assert_eq!(rows[0].key, separator);
        assert_eq!(rows[1].key, last);
        assert!(!rows[1].visible);
        assert_eq!(rows[2].display_mode, Some(DisplayMode::IconOnly));
        assert!(!apply_edit(
            &mut rows,
            Edit::Insert {
                source: first.clone(),
                target: last,
                after: true
            }
        ));
        assert!(apply_edit(
            &mut rows,
            Edit::Insert {
                source: first.clone(),
                target: separator,
                after: false
            }
        ));
        assert_eq!(rows[0].key, first);
    }
}
