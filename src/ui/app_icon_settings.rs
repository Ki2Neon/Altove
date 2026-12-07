use std::thread;

use gpui::{AnyElement, Context, Entity, Window, div, prelude::*, px, rgb};
use windows::Win32::{
    Foundation::{COLORREF, HWND},
    UI::{
        Controls::Dialogs::{
            CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW, CommDlgExtendedError,
        },
        WindowsAndMessaging::IsWindow,
    },
};

use crate::{
    input::{Input, InputEvent},
    prefs::AppIconPrefs,
    theme::{Role, color, parse_rgb},
    ui::{icons::app_icon, layout::LabelTooltip, owner_hwnd},
};

use super::{Choice, Control, Explorer};

#[derive(Clone, Copy)]
pub(in crate::ui::controls) enum AppIconLayer {
    Fill,
    Outline,
}

impl AppIconLayer {
    const ALL: [Self; 2] = [Self::Fill, Self::Outline];

    fn index(self) -> usize {
        match self {
            Self::Fill => 0,
            Self::Outline => 1,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Fill => "塗り色",
            Self::Outline => "輪郭色",
        }
    }

    fn get(self, prefs: AppIconPrefs) -> Option<u32> {
        match self {
            Self::Fill => prefs.fill,
            Self::Outline => prefs.outline,
        }
    }

    fn set(self, prefs: &mut AppIconPrefs, color: Option<u32>) {
        match self {
            Self::Fill => prefs.fill = color,
            Self::Outline => prefs.outline = color,
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::ui::controls) enum AppIconAction {
    Apply,
    Reset(AppIconLayer),
}

pub(super) struct AppIconEditor {
    fields: [Entity<Input>; 2],
    baseline: AppIconPrefs,
    picker_open: bool,
    picker_error: bool,
    custom_colors: [COLORREF; 16],
}

impl AppIconEditor {
    pub(super) fn new(window: &Window, cx: &mut Context<Explorer>) -> Self {
        let fields = AppIconLayer::ALL.map(|layer| {
            let field = cx.new(|cx| Input::new("テーマ色", cx));
            cx.subscribe_in(&field, window, move |this, _, event, _, cx| {
                if !this.modal_settings {
                    return;
                }
                match event {
                    InputEvent::Changed => {
                        this.settings_panel.app_icon.picker_error = false;
                        cx.notify();
                    }
                    InputEvent::Commit => this.apply_app_icon(cx),
                    InputEvent::Revert => {
                        let editor = &mut this.settings_panel.app_icon;
                        editor.set(layer, layer.get(editor.baseline), cx);
                    }
                }
            })
            .detach();
            field
        });
        Self {
            fields,
            baseline: AppIconPrefs::default(),
            picker_open: false,
            picker_error: false,
            custom_colors: [COLORREF(0xffffff); 16],
        }
    }

    fn field(&self, layer: AppIconLayer) -> &Entity<Input> {
        &self.fields[layer.index()]
    }

    fn read(&self, layer: AppIconLayer, cx: &Context<Explorer>) -> Result<Option<u32>, ()> {
        let field = self.field(layer).read(cx);
        if field.is_composing() {
            return Err(());
        }
        parse_field(field.value())
    }

    fn set(&self, layer: AppIconLayer, color: Option<u32>, cx: &mut Context<Explorer>) {
        let text = color.map_or_else(String::new, |color| format!("#{color:06X}"));
        self.field(layer)
            .update(cx, |field, cx| field.set(text, cx));
        cx.notify();
    }

    pub(super) fn reload(
        &mut self,
        stored: AppIconPrefs,
        preserve_edits: bool,
        cx: &mut Context<Explorer>,
    ) {
        for layer in AppIconLayer::ALL {
            if !preserve_edits || self.read(layer, cx) == Ok(layer.get(self.baseline)) {
                self.set(layer, layer.get(stored), cx);
            }
        }
        self.baseline = stored;
        self.picker_error = false;
    }

    fn draft(&self, cx: &Context<Explorer>) -> Option<AppIconPrefs> {
        Some(AppIconPrefs {
            fill: self.read(AppIconLayer::Fill, cx).ok()?,
            outline: self.read(AppIconLayer::Outline, cx).ok()?,
        })
    }

    fn preview(&self, cx: &Context<Explorer>) -> AppIconPrefs {
        AppIconPrefs {
            fill: self
                .read(AppIconLayer::Fill, cx)
                .unwrap_or(self.baseline.fill),
            outline: self
                .read(AppIconLayer::Outline, cx)
                .unwrap_or(self.baseline.outline),
        }
    }
}

fn parse_field(value: &str) -> Result<Option<u32>, ()> {
    if value.trim().is_empty() {
        Ok(None)
    } else {
        parse_rgb(value).map(Some).ok_or(())
    }
}

impl Explorer {
    pub(in crate::ui) fn reconcile_app_icon_settings(
        &mut self,
        stored: AppIconPrefs,
        cx: &mut Context<Self>,
    ) {
        if self.modal_settings {
            self.settings_panel.app_icon.reload(stored, true, cx);
        }
    }

    pub(in crate::ui::controls) fn use_app_icon_action(
        &mut self,
        action: AppIconAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            AppIconAction::Apply => self.apply_app_icon(cx),
            AppIconAction::Reset(layer) => self.settings_panel.app_icon.set(layer, None, cx),
        }
    }

    fn apply_app_icon(&mut self, cx: &mut Context<Self>) {
        let editor = &self.settings_panel.app_icon;
        let Some(draft) = editor.draft(cx) else {
            return;
        };
        let baseline = editor.baseline;
        if draft != baseline {
            self.change_preferences(
                |prefs| {
                    for layer in AppIconLayer::ALL {
                        if layer.get(draft) != layer.get(baseline) {
                            layer.set(&mut prefs.appearance.app_icon, layer.get(draft));
                        }
                    }
                },
                cx,
            );
        }
        let stored = self.settings.0.0.borrow().appearance.app_icon;
        self.settings_panel.app_icon.reload(stored, false, cx);
    }

    fn pick_app_icon_color(
        &mut self,
        layer: AppIconLayer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = &mut self.settings_panel.app_icon;
        if editor.picker_open {
            return;
        }
        let preview = editor.preview(cx).resolve();
        let initial = match layer {
            AppIconLayer::Fill => preview.fill,
            AppIconLayer::Outline => preview.outline,
        };
        let owner = owner_hwnd(window);
        let custom_colors = editor.custom_colors;
        let (send, result) = flume::bounded(1);
        // The common dialog pumps messages, so run its modal loop outside GPUI's event callback.
        let worker = thread::Builder::new()
            .name("altove-color-picker".into())
            .spawn(move || {
                let mut custom_colors = custom_colors;
                let result = choose_color(owner, initial, &mut custom_colors);
                let _ = send.send((result, custom_colors));
            });
        editor.picker_open = worker.is_ok();
        editor.picker_error = worker.is_err();
        cx.notify();
        if worker.is_err() {
            return;
        }
        cx.spawn_in(window, async move |view, cx| {
            let result = result.recv_async().await;
            let _ = view.update_in(cx, |this, _, cx| {
                let editor = &mut this.settings_panel.app_icon;
                editor.picker_open = false;
                if this.modal_settings {
                    match result {
                        Ok((Ok(picked), custom_colors)) => {
                            editor.custom_colors = custom_colors;
                            if let Some(color) = picked {
                                editor.set(layer, Some(color), cx);
                            }
                        }
                        _ => editor.picker_error = true,
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn app_icon_settings(&self, cx: &Context<Self>) -> AnyElement {
        let editor = &self.settings_panel.app_icon;
        let preview = editor.preview(cx).resolve();
        let rows = AppIconLayer::ALL.map(|layer| {
            let index = layer.index();
            let read = editor.read(layer, cx);
            let swatch = match layer {
                AppIconLayer::Fill => preview.fill,
                AppIconLayer::Outline => preview.outline,
            };
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w(px(60.)).child(layer.label()))
                .child(
                    div()
                        .id(("app-icon-swatch", index))
                        .size(px(28.))
                        .flex_shrink_0()
                        .border_1()
                        .border_color(color(Role::Border))
                        .rounded_md()
                        .bg(rgb(swatch))
                        .when(!editor.picker_open, |button| {
                            button
                                .cursor_pointer()
                                .tab_index(0)
                                .focus(|button| button.border_color(color(Role::Ink)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.pick_app_icon_color(layer, window, cx);
                                }))
                        })
                        .tooltip(move |_, app| {
                            app.new(|_| LabelTooltip(format!("{}を選ぶ", layer.label()).into()))
                                .into()
                        }),
                )
                .child(div().w(px(132.)).child(editor.field(layer).clone()))
                .child(
                    self.control_button(
                        ("reset-app-icon-color", index),
                        Choice::new("既定に戻す", Control::AppIcon(AppIconAction::Reset(layer)))
                            .if_enabled(read != Ok(None) && !editor.picker_open),
                        cx,
                    ),
                )
        });
        let draft = editor.draft(cx);
        let hint = if editor.picker_error {
            "色の選択画面を開けなかった"
        } else if draft.is_none() {
            "#RRGGBB で入力する"
        } else {
            "空欄はテーマ色。色見本からも選べる。"
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .size(px(96.))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .border_1()
                            .border_color(color(Role::Border))
                            .bg(color(Role::Panel))
                            .child(app_icon(px(72.), preview)),
                    )
                    .child(div().flex().flex_col().gap_2().children(rows)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_color(color(Role::Muted)).text_xs().child(hint))
                    .child(self.control_button(
                        "apply-app-icon-colors",
                        Choice::new("適用", Control::AppIcon(AppIconAction::Apply)).if_enabled(
                            draft.is_some_and(|draft| draft != editor.baseline)
                                && !editor.picker_open,
                        ),
                        cx,
                    )),
            )
            .into_any_element()
    }
}

fn choose_color(
    owner: isize,
    initial: u32,
    custom_colors: &mut [COLORREF; 16],
) -> Result<Option<u32>, ()> {
    let owner = HWND(owner as *mut _);
    // SAFETY: IsWindow accepts an arbitrary handle, and the main window owns this dialog.
    if !unsafe { IsWindow(Some(owner)) }.as_bool() {
        return Err(());
    }
    let mut dialog = CHOOSECOLORW {
        lStructSize: std::mem::size_of::<CHOOSECOLORW>() as u32,
        hwndOwner: owner,
        rgbResult: COLORREF(swap_red_blue(initial)),
        lpCustColors: custom_colors.as_mut_ptr(),
        Flags: CC_FULLOPEN | CC_RGBINIT,
        ..Default::default()
    };
    // SAFETY: The dialog and its mutable custom color array live throughout this blocking call.
    if unsafe { ChooseColorW(&mut dialog) }.as_bool() {
        Ok(Some(swap_red_blue(dialog.rgbResult.0)))
    // SAFETY: The dialog error is retrieved on the same thread as the failed call.
    } else if unsafe { CommDlgExtendedError() }.0 == 0 {
        Ok(None)
    } else {
        Err(())
    }
}

fn swap_red_blue(rgb: u32) -> u32 {
    rgb.swap_bytes() >> 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_icon_color_input_handles_boundaries_and_invalid_values() {
        assert_eq!(parse_field(""), Ok(None));
        assert_eq!(parse_field("#000000"), Ok(Some(0)));
        assert_eq!(parse_field(" #ffFFff "), Ok(Some(0xffffff)));
        assert_eq!(parse_field("#AbCdEF"), Ok(Some(0xabcdef)));
        for invalid in ["000000", "#00000", "#1000000", "#00000G", "#１２３４５６"] {
            assert_eq!(parse_field(invalid), Err(()), "{invalid}");
        }
        assert_eq!(swap_red_blue(0xa35d11), 0x115da3);
        assert_eq!(swap_red_blue(0x115da3), 0xa35d11);
    }
}
