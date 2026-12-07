use std::path::PathBuf;

use gpui::{
    Context, Div, ElementId, FocusHandle, KeyDownEvent, Stateful, Window, deferred, div,
    prelude::*, px,
};

use crate::{
    prefs::{ExplorerMigrationPrefs, OpenClick, Preferences, Startup},
    presentation::{Request, explorer_migration::Snapshot},
    theme::{Role, color, scrim},
};

use super::{
    Explorer, action_style,
    icons::{Icon, action_icon, icon},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_ROWS: usize = 8;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Suppress {
    #[default]
    None,
    UntilUpdate,
    Never,
}

impl Suppress {
    fn store(self, prefs: &mut ExplorerMigrationPrefs, applied: bool) {
        match self {
            Self::Never => prefs.never_show = true,
            Self::UntilUpdate => {
                prefs.never_show = false;
                prefs.last_version = Some(VERSION.into());
            }
            Self::None if applied => prefs.last_version = Some(VERSION.into()),
            Self::None => {}
        }
    }
}

enum Change {
    Extensions(bool),
    Hidden(bool),
    System(bool),
    Checkboxes(bool),
    OpenClick(OpenClick),
    Recents(bool),
    Startup(Startup),
    Pins(Vec<PathBuf>),
}

impl Change {
    fn title(&self) -> &'static str {
        match self {
            Self::Extensions(_) => "ファイルの拡張子",
            Self::Hidden(_) => "隠しファイルとフォルダー",
            Self::System(_) => "保護されたシステム ファイル",
            Self::Checkboxes(_) => "項目選択のチェックボックス",
            Self::OpenClick(_) => "開くクリック回数",
            Self::Recents(_) => "最近使った項目",
            Self::Startup(_) => "次回の起動時の場所",
            Self::Pins(_) => "クイックアクセスのピン留め",
        }
    }

    fn summary(&self, prefs: &Preferences) -> String {
        let visibility = |visible| if visible { "表示" } else { "非表示" };
        let clicks = |click| match click {
            OpenClick::Single => "1クリック",
            OpenClick::Double => "ダブルクリック",
        };
        let startup = |place| match place {
            Startup::Home => "ホーム",
            Startup::ThisPc => "PC",
            Startup::Last => "最後のフォルダー",
        };
        let (before, after) = match self {
            Self::Extensions(value) => (visibility(prefs.show_extensions), visibility(*value)),
            Self::Hidden(value) => (visibility(prefs.show_hidden), visibility(*value)),
            Self::System(value) => (visibility(prefs.show_system), visibility(*value)),
            Self::Checkboxes(value) => (visibility(prefs.checkboxes), visibility(*value)),
            Self::Recents(value) => (visibility(prefs.show_recents), visibility(*value)),
            Self::Startup(value) => (startup(prefs.startup), startup(*value)),
            Self::OpenClick(value) => {
                return format!(
                    "ファイル {}・フォルダー {} → 両方 {}",
                    clicks(prefs.open_click(false)),
                    clicks(prefs.open_click(true)),
                    clicks(*value),
                );
            }
            Self::Pins(paths) => return format!("{} 件を末尾に追加", paths.len()),
        };
        format!("{before} → {after}")
    }

    fn apply(self, prefs: &mut Preferences) {
        match self {
            Self::Extensions(value) => prefs.show_extensions = value,
            Self::Hidden(value) => prefs.show_hidden = value,
            Self::System(value) => prefs.show_system = value,
            Self::Checkboxes(value) => prefs.checkboxes = value,
            Self::Recents(value) => prefs.show_recents = value,
            Self::Startup(value) => prefs.startup = value,
            Self::OpenClick(value) => {
                prefs.set_open_click(false, value);
                prefs.set_open_click(true, value);
            }
            Self::Pins(paths) => prefs.edit_quick_access(|access| {
                for path in paths {
                    access.add_folder(&path);
                }
            }),
        }
    }
}

struct Row {
    change: Change,
    selected: bool,
}

struct Dialog {
    token: Option<u64>,
    manual: bool,
    rows: Vec<Row>,
    notes: Vec<String>,
    suppress: Suppress,
}

impl Dialog {
    fn can_apply(&self) -> bool {
        self.rows.iter().any(|row| row.selected)
    }
}

pub(super) struct Migration {
    pub(super) launcher: FocusHandle,
    choices: [FocusHandle; MAX_ROWS],
    until: FocusHandle,
    never: FocusHandle,
    later: FocusHandle,
    apply: FocusHandle,
    dialog: Option<Dialog>,
}

impl Migration {
    pub(super) fn new(cx: &mut Context<Explorer>) -> Self {
        Self {
            launcher: cx.focus_handle(),
            choices: std::array::from_fn(|_| cx.focus_handle()),
            until: cx.focus_handle(),
            never: cx.focus_handle(),
            later: cx.focus_handle(),
            apply: cx.focus_handle(),
            dialog: None,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.dialog.is_some()
    }
}

impl Explorer {
    pub(super) fn offer_explorer_migration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .settings
            .0
            .0
            .borrow()
            .explorer_migration
            .should_offer(VERSION)
        {
            self.open_explorer_migration(false, window, cx);
        }
    }

    pub(super) fn open_explorer_migration(
        &mut self,
        manual: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.explorer_migration.is_open() {
            return;
        }
        self.dismiss_menu();
        self.cancel_marquee(window, cx);
        let token = self.request_id();
        let request = self
            .presentation
            .try_send(Request::ExplorerMigration { token });
        self.explorer_migration.dialog = Some(Dialog {
            token: request.as_ref().ok().map(|()| token),
            manual,
            rows: Vec::new(),
            notes: request.err().into_iter().collect(),
            suppress: Suppress::None,
        });
        window.focus(&self.explorer_migration.later);
        cx.notify();
    }

    pub(super) fn explorer_migration_result(
        &mut self,
        token: u64,
        result: Result<Snapshot, String>,
        cx: &mut Context<Self>,
    ) {
        if self
            .explorer_migration
            .dialog
            .as_ref()
            .and_then(|dialog| dialog.token)
            != Some(token)
        {
            return;
        }
        let (rows, notes) = match result {
            Ok(snapshot) => self.explorer_migration_changes(snapshot),
            Err(error) => (
                Vec::new(),
                vec![format!("Explorer の設定を読み込めません · {error}")],
            ),
        };
        if let Some(dialog) = &mut self.explorer_migration.dialog {
            dialog.token = None;
            dialog.rows = rows;
            dialog.notes = notes;
        }
        cx.notify();
    }

    fn explorer_migration_changes(&self, snapshot: Snapshot) -> (Vec<Row>, Vec<String>) {
        let prefs = self.settings.0.0.borrow();
        let options = snapshot.options;
        let open_click = options.double_click.map(|double| {
            if double {
                OpenClick::Double
            } else {
                OpenClick::Single
            }
        });
        let choices = [
            options
                .show_extensions
                .filter(|value| *value != prefs.show_extensions)
                .map(Change::Extensions),
            options
                .show_hidden
                .filter(|value| *value != prefs.show_hidden)
                .map(Change::Hidden),
            options
                .show_system
                .filter(|value| *value != prefs.show_system)
                .map(Change::System),
            options
                .checkboxes
                .filter(|value| *value != prefs.checkboxes)
                .map(Change::Checkboxes),
            open_click
                .filter(|value| {
                    *value != prefs.open_click(false) || *value != prefs.open_click(true)
                })
                .map(Change::OpenClick),
            options
                .show_recents
                .filter(|value| *value != prefs.show_recents)
                .map(Change::Recents),
            options
                .startup
                .filter(|value| *value != prefs.startup)
                .map(Change::Startup),
        ];
        let mut rows = choices
            .into_iter()
            .flatten()
            .map(|change| Row {
                change,
                selected: true,
            })
            .collect::<Vec<_>>();
        let mut notes = Vec::new();
        let unavailable = [
            options.show_extensions.is_none(),
            options.show_hidden.is_none(),
            options.show_system.is_none(),
            options.checkboxes.is_none(),
            options.double_click.is_none(),
            options.show_recents.is_none(),
            options.startup.is_none(),
        ]
        .into_iter()
        .filter(|value| *value)
        .count();
        if unavailable != 0 {
            notes.push(format!(
                "読み込めない設定 {unavailable} 件は現在の設定を維持します"
            ));
        }
        drop(prefs);
        match snapshot.pins {
            Ok(pins) => {
                if pins.skipped != 0 {
                    notes.push(format!(
                        "固定済みのフォルダーとして取り込めない項目 {0} 件を除外しました",
                        pins.skipped
                    ));
                }
                let folders = pins
                    .folders
                    .into_iter()
                    .filter(|path| self.quick_access_id(path).is_none())
                    .collect::<Vec<_>>();
                if !folders.is_empty() {
                    rows.push(Row {
                        change: Change::Pins(folders),
                        selected: true,
                    });
                }
            }
            Err(error) => notes.push(format!("Explorer のピン留めを読み込めません · {error}")),
        }
        (rows, notes)
    }

    fn finish_explorer_migration(
        &mut self,
        applied: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = &self.explorer_migration.dialog else {
            return;
        };
        if applied && !dialog.can_apply() {
            return;
        }
        let dialog = self
            .explorer_migration
            .dialog
            .take()
            .expect("checked above");
        if let Some(token) = dialog.token {
            self.presentation.cancel(token);
        }
        if applied || dialog.suppress != Suppress::None {
            let mut changes = dialog
                .rows
                .into_iter()
                .filter(|row| applied && row.selected)
                .map(|row| row.change)
                .collect::<Vec<_>>();
            for change in &mut changes {
                if let Change::Pins(paths) = change {
                    paths.retain(|path| self.quick_access_id(path).is_none());
                }
            }
            self.change_preferences(
                |prefs| {
                    for change in changes {
                        change.apply(prefs);
                    }
                    dialog
                        .suppress
                        .store(&mut prefs.explorer_migration, applied);
                },
                cx,
            );
        }
        window.focus(if dialog.manual {
            &self.explorer_migration.launcher
        } else {
            &self.list_focus
        });
        cx.notify();
    }

    fn select_migration_suppression(&mut self, value: Suppress, cx: &mut Context<Self>) {
        if let Some(dialog) = &mut self.explorer_migration.dialog {
            dialog.suppress = if value == dialog.suppress {
                Suppress::None
            } else {
                value
            };
            cx.notify();
        }
    }

    fn explorer_migration_keys(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let migration = &self.explorer_migration;
        let Some(dialog) = &migration.dialog else {
            return;
        };
        match event.keystroke.key.as_str() {
            "escape" => self.finish_explorer_migration(false, window, cx),
            "tab" => {
                let mut order = migration.choices[..dialog.rows.len()]
                    .iter()
                    .collect::<Vec<_>>();
                order.extend([&migration.until, &migration.never, &migration.later]);
                if dialog.can_apply() {
                    order.push(&migration.apply);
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
            _ => return,
        }
        cx.stop_propagation();
        window.prevent_default();
    }

    pub(super) fn render_explorer_migration(&self, cx: &Context<Self>) -> impl IntoElement {
        let migration = &self.explorer_migration;
        let dialog = migration.dialog.as_ref().expect("migration dialog is open");
        let prefs = self.settings.0.0.borrow();
        let entries = dialog.rows.iter().enumerate().map(|(index, row)| {
            let item = check_button(
                ("explorer-migration-option", index),
                &migration.choices[index],
                row.selected,
            )
            .child(div().flex_1().min_w_0().child(row.change.title()))
            .child(
                div()
                    .text_sm()
                    .text_color(color(Role::Muted))
                    .child(row.change.summary(&prefs)),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(row) = this
                    .explorer_migration
                    .dialog
                    .as_mut()
                    .and_then(|dialog| dialog.rows.get_mut(index))
                {
                    row.selected = !row.selected;
                    cx.notify();
                }
            }));
            if let Change::Pins(paths) = &row.change {
                let labels = paths
                    .iter()
                    .map(|path| crate::presentation::explorer_migration::folder_name(path))
                    .collect::<Vec<_>>();
                let mut preview = labels[..labels.len().min(2)].join("、");
                if labels.len() > 2 {
                    preview.push_str(&format!(" ほか {} 件", labels.len() - 2));
                }
                return div()
                    .flex()
                    .flex_col()
                    .child(item.tooltip(move |_, app| {
                        app.new(|_| super::layout::LabelTooltip(labels.join("、").into()))
                            .into()
                    }))
                    .child(
                        div()
                            .pl_8()
                            .pr_2()
                            .text_sm()
                            .text_color(color(Role::Muted))
                            .truncate()
                            .child(preview),
                    )
                    .into_any_element();
            }
            item.into_any_element()
        });
        let until = check_button(
            "explorer-migration-until",
            &migration.until,
            dialog.suppress == Suppress::UntilUpdate,
        )
        .child("更新まで表示しない")
        .on_click(cx.listener(|this, _, _, cx| {
            this.select_migration_suppression(Suppress::UntilUpdate, cx)
        }));
        let never = check_button(
            "explorer-migration-never",
            &migration.never,
            dialog.suppress == Suppress::Never,
        )
        .child("今後一切表示しない")
        .on_click(
            cx.listener(|this, _, _, cx| this.select_migration_suppression(Suppress::Never, cx)),
        );
        let later =
            dialog_button("explorer-migration-later", &migration.later, true)
                .child(action_icon(Icon::Close, px(16.)))
                .child("見送る")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.finish_explorer_migration(false, window, cx)
                }));
        let apply = dialog_button(
            "explorer-migration-apply",
            &migration.apply,
            dialog.can_apply(),
        )
        .child("選択内容を適用")
        .when(dialog.can_apply(), |button| {
            button.on_click(
                cx.listener(|this, _, window, cx| this.finish_explorer_migration(true, window, cx)),
            )
        });

        deferred(
            div()
                .id("explorer-migration-backdrop")
                .absolute()
                .inset_0()
                .p_4()
                .flex()
                .items_center()
                .justify_center()
                .occlude()
                .bg(scrim())
                .on_key_down(cx.listener(Self::explorer_migration_keys))
                .child(
                    div()
                        .w_full()
                        .max_w(px(650.))
                        .h_full()
                        .max_h(px(488.))
                        .border_1()
                        .border_color(color(Role::Border))
                        .bg(color(Role::Surface))
                        .rounded_lg()
                        .shadow_lg()
                        .p_4()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(div().text_lg().child("Explorer の設定を取り込む"))
                        .child(
                            div()
                                .text_sm()
                                .text_color(color(Role::Muted))
                                .child("Altove に適用する変更を選択"),
                        )
                        .child(
                            div()
                                .id("explorer-migration-options")
                                .flex_1()
                                .min_h_0()
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .children(entries)
                                .when(dialog.token.is_some(), |body| {
                                    body.child("Explorer の設定を読み込み中…")
                                })
                                .when(dialog.token.is_none() && dialog.rows.is_empty(), |body| {
                                    body.child("適用できる変更はありません")
                                })
                                .children(dialog.notes.iter().cloned().map(|note| {
                                    div().text_sm().text_color(color(Role::Muted)).child(note)
                                })),
                        )
                        .child(div().flex().flex_wrap().gap_2().child(until).child(never))
                        .child(div().flex().justify_end().gap_2().child(later).child(apply)),
                ),
        )
        .priority(2)
    }
}

fn check_button(id: impl Into<ElementId>, focus: &FocusHandle, checked: bool) -> Stateful<Div> {
    div()
        .id(id)
        .track_focus(focus)
        .tab_index(0)
        .flex()
        .items_center()
        .flex_shrink_0()
        .gap_2()
        .px_2()
        .py_1()
        .border_1()
        .border_color(color(Role::Surface))
        .rounded_md()
        .cursor_pointer()
        .focus(|row| row.border_color(color(Role::Accent)))
        .hover(|row| row.bg(color(Role::Hover)))
        .child(
            div()
                .size(px(16.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .border_1()
                .border_color(color(Role::Border))
                .when(checked, |indicator| {
                    indicator.bg(color(Role::Selected)).child(icon(
                        Icon::Check,
                        px(13.),
                        color(Role::SelectionText),
                    ))
                }),
        )
}

fn dialog_button(id: &'static str, focus: &FocusHandle, enabled: bool) -> Stateful<Div> {
    div()
        .id(id)
        .track_focus(focus)
        .tab_index(0)
        .tab_stop(enabled)
        .flex()
        .items_center()
        .gap_1()
        .px_3()
        .py_1()
        .border_1()
        .border_color(color(Role::Border))
        .rounded_md()
        .text_color(color(if enabled { Role::Ink } else { Role::Muted }))
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .when(id == "explorer-migration-later", action_style::highlight)
                .when(id == "explorer-migration-apply", |button| {
                    button
                        .bg(color(Role::Selected))
                        .text_color(color(Role::SelectionText))
                        .focus(|button| button.border_color(color(Role::Accent)))
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_skip_keeps_offer_and_suppression_honors_version_or_never() {
        let mut prefs = ExplorerMigrationPrefs::default();
        Suppress::None.store(&mut prefs, false);
        assert!(prefs.should_offer(VERSION));
        Suppress::UntilUpdate.store(&mut prefs, false);
        assert!(!prefs.should_offer(VERSION));
        assert!(prefs.should_offer("999.0.0"));
        Suppress::Never.store(&mut prefs, false);
        assert!(!prefs.should_offer("999.0.0"));
        Suppress::UntilUpdate.store(&mut prefs, false);
        assert!(prefs.should_offer("999.0.0"));
        let mut applied = ExplorerMigrationPrefs::default();
        Suppress::None.store(&mut applied, true);
        assert!(!applied.should_offer(VERSION));
        assert!(applied.should_offer("999.0.0"));
    }
}
