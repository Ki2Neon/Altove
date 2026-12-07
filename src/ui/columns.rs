use std::time::{Duration, Instant};

use gpui::{
    Context, CursorStyle, Div, Font, MouseButton, MouseDownEvent, Pixels, Stateful, TextRun,
    Window, div, font, prelude::*, px,
};

use crate::{
    prefs::{Column, ColumnPrefs, Layout, ViewPrefs},
    theme::{Role, color},
};

use super::{
    Explorer, Item, Items,
    controls::column_label,
    views::{format_date, format_size, item_kind, item_name},
    window_chrome,
};

pub(super) const CELL_PADDING: f32 = 4.;
pub(super) const HEADER_BORDER: f32 = 1.;
const HEADER_SORT_ICON: f32 = 14.;
const HEADER_GAP: f32 = 4.;
const ITEM_ICON: f32 = 18.;
pub(super) const ITEM_GAP: f32 = 8.;
const CHECKBOX: f32 = 16.;
const COLUMNS: usize = 5;
const MEASUREMENT_BUDGET: Duration = Duration::from_millis(2);
const MEASUREMENT_BATCH: usize = 128;

#[derive(Default)]
pub(super) struct DetailsColumns {
    measurement: Option<Measurement>,
    drag: Option<Resize>,
    next_resize: u64,
}

#[derive(PartialEq)]
struct MeasurementKey {
    tab: (u64, u64, u64),
    rows: (usize, usize),
    columns: [bool; COLUMNS],
    font: Font,
    font_size: Pixels,
    cell_padding: Pixels,
    header_gap: Pixels,
    item_gap: Pixels,
    sort: Column,
    checkboxes: bool,
    extensions: bool,
}

struct Measurement {
    key: MeasurementKey,
    widths: [u16; COLUMNS],
    measured: usize,
}

struct Resize {
    id: u64,
    view: u64,
    generation: u64,
    column: Column,
    widths: [u16; COLUMNS],
    start: Pixels,
    threshold: Pixels,
    moving: bool,
    width: u16,
}

fn auto_width(text: f32, extra: f32, padding: Pixels) -> u16 {
    (text + 2. * f32::from(padding) + extra)
        .ceil()
        .clamp(0., f32::from(ColumnPrefs::MAX_WIDTH)) as u16
}

fn manual_width(start: u16, distance: Pixels) -> u16 {
    (f32::from(start) + f32::from(distance)).round().clamp(
        f32::from(ColumnPrefs::MIN_MANUAL_WIDTH),
        f32::from(ColumnPrefs::MAX_WIDTH),
    ) as u16
}

fn text_width(window: &Window, key: &MeasurementKey, text: gpui::SharedString) -> f32 {
    let run = TextRun {
        len: text.len(),
        font: key.font.clone(),
        color: color(Role::Ink).into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text, key.font_size, &[run], None)
        .width
        .into()
}

fn cell_text(item: Item<'_>, column: Column, extensions: bool) -> gpui::SharedString {
    match column {
        Column::Name => item_name(item, extensions),
        Column::Kind => item_kind(item),
        Column::Modified => format_date(item.modified()),
        Column::Created => format_date(item.created()),
        Column::Size => format_size(item.size()),
    }
    .into()
}

fn item_padding(column: Column, checkboxes: bool, gap: Pixels) -> f32 {
    if column == Column::Name {
        let gap = f32::from(gap);
        ITEM_ICON + gap + if checkboxes { CHECKBOX + gap } else { 0. }
    } else {
        0.
    }
}

impl DetailsColumns {
    pub(super) fn invalidate(&mut self) {
        self.measurement = None;
    }

    pub(super) fn measured_width(&self, column: Column) -> Option<u16> {
        self.measurement
            .as_ref()
            .filter(|measurement| measurement.key.columns[column as usize])
            .map(|measurement| measurement.widths[column as usize])
    }
}

impl Explorer {
    /// The resolved widths are used for this frame only; preferences retain the width mode.
    pub(super) fn resolve_detail_columns(
        &mut self,
        view: &mut ViewPrefs,
        family: &str,
        window: &Window,
    ) {
        let tab = &self.tabs[self.active];
        if self.details_columns.drag.as_ref().is_some_and(|drag| {
            drag.view != tab.id
                || drag.generation != tab.generation
                || view.layout != Layout::Details
                || self.layout.list.icons_only
                || self.modal_settings
                || self.popup.is_some()
        }) {
            self.details_columns.drag = None;
            window_chrome::set_column_resize_capture(window, None);
        }
        if view.layout != Layout::Details || self.layout.list.icons_only {
            return;
        }
        if let Some(drag) = &self.details_columns.drag {
            for column in &mut view.columns {
                column.width = if column.column == drag.column {
                    drag.width
                } else {
                    drag.widths[column.column as usize]
                };
            }
            return;
        }
        let mut automatic = [false; COLUMNS];
        for column in &view.columns {
            automatic[column.column as usize] = column.visible && column.automatic;
        }
        if !automatic.contains(&true) {
            self.details_columns.invalidate();
            return;
        }
        let items = tab.displayed();
        let ptr = match items {
            Items::Files(rows) => rows.as_ptr().cast::<()>() as usize,
            Items::Shell(rows) => rows.as_ptr().cast::<()>() as usize,
        };
        let prefs = self.settings.0.0.borrow();
        let key = MeasurementKey {
            tab: (tab.id, tab.generation, tab.query_generation),
            rows: (ptr, items.len()),
            columns: automatic,
            font: font(family.to_owned()),
            font_size: px(self.layout.list.size),
            cell_padding: self.layout.list.space(CELL_PADDING, 1.),
            header_gap: self.layout.list.space(HEADER_GAP, 1.),
            item_gap: self.layout.list.space(ITEM_GAP, 2.),
            sort: view.sort,
            checkboxes: prefs.checkboxes,
            extensions: prefs.show_extensions,
        };
        drop(prefs);
        if self
            .details_columns
            .measurement
            .as_ref()
            .is_none_or(|measurement| measurement.key != key)
        {
            let mut widths = [0; COLUMNS];
            for column in view
                .columns
                .iter()
                .filter(|column| column.visible && column.automatic)
            {
                let kind = column.column;
                let arrow = if kind == view.sort {
                    HEADER_SORT_ICON + f32::from(key.header_gap)
                } else {
                    0.
                };
                let text = text_width(window, &key, column_label(kind).into());
                widths[kind as usize] = auto_width(text, HEADER_BORDER + arrow, key.cell_padding);
            }
            self.details_columns.measurement = Some(Measurement {
                key,
                widths,
                measured: 0,
            });
        }
        let measurement = self.details_columns.measurement.as_mut().unwrap();
        let deadline = Instant::now() + MEASUREMENT_BUDGET;
        let end = (measurement.measured + MEASUREMENT_BATCH).min(items.len());
        while measurement.measured < end {
            if let Some(item) = items.get(measurement.measured) {
                for column in view
                    .columns
                    .iter()
                    .filter(|column| column.visible && column.automatic)
                {
                    let kind = column.column;
                    let width = &mut measurement.widths[kind as usize];
                    if *width == ColumnPrefs::MAX_WIDTH {
                        continue;
                    }
                    let text = cell_text(item, kind, measurement.key.extensions);
                    let text = text_width(window, &measurement.key, text);
                    *width = (*width).max(auto_width(
                        text,
                        item_padding(kind, measurement.key.checkboxes, measurement.key.item_gap),
                        measurement.key.cell_padding,
                    ));
                }
            }
            measurement.measured += 1;
            if Instant::now() >= deadline {
                break;
            }
        }
        for column in view
            .columns
            .iter_mut()
            .filter(|column| column.visible && column.automatic)
        {
            column.width = measurement.widths[column.column as usize];
        }
        if measurement.measured < items.len() {
            window.request_animation_frame();
        }
    }

    pub(super) fn column_grip(
        &self,
        view: &ViewPrefs,
        column: Column,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let mut widths = [0; COLUMNS];
        for prefs in &view.columns {
            widths[prefs.column as usize] = prefs.width;
        }
        let resizing = self
            .details_columns
            .drag
            .as_ref()
            .is_some_and(|drag| drag.column == column);
        div()
            .id(("column-grip", column as usize))
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(px(6.))
            .occlude()
            .cursor(CursorStyle::ResizeColumn)
            .when(resizing, |grip| grip.bg(color(Role::Selected)))
            .hover(|grip| grip.bg(color(Role::Selected)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if this.current().pending.is_some() {
                        return;
                    }
                    if event.click_count == 2 {
                        this.finish_column_resize(true, window, cx);
                        this.apply_view(
                            |view| {
                                if let Some(prefs) =
                                    view.columns.iter_mut().find(|prefs| prefs.column == column)
                                {
                                    prefs.automatic = true;
                                }
                            },
                            cx,
                        );
                        return;
                    }
                    let tab = this.current();
                    let (view, generation) = (tab.id, tab.generation);
                    this.details_columns.next_resize =
                        this.details_columns.next_resize.wrapping_add(1);
                    let id = this.details_columns.next_resize;
                    this.details_columns.drag = Some(Resize {
                        id,
                        view,
                        generation,
                        column,
                        widths,
                        start: event.position.x,
                        threshold: window_chrome::marquee_threshold(window).x,
                        moving: false,
                        width: widths[column as usize],
                    });
                    window_chrome::set_column_resize_capture(window, Some(id));
                    cx.notify();
                }),
            )
    }

    pub(super) fn move_column_resize(&mut self, x: Pixels, cx: &mut Context<Self>) -> bool {
        let Some(drag) = &mut self.details_columns.drag else {
            return false;
        };
        let distance = x - drag.start;
        if drag.moving || distance.abs() >= drag.threshold {
            drag.moving = true;
            let width = manual_width(drag.widths[drag.column as usize], distance);
            if width != drag.width {
                drag.width = width;
                cx.notify();
            }
        }
        true
    }

    pub(super) fn finish_column_resize(
        &mut self,
        cancel: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(drag) = self.details_columns.drag.take() else {
            return false;
        };
        window_chrome::set_column_resize_capture(window, None);
        if !cancel
            && drag.moving
            && self.current().id == drag.view
            && self.current().generation == drag.generation
        {
            self.apply_view(
                |view| {
                    if let Some(column) = view
                        .columns
                        .iter_mut()
                        .find(|column| column.column == drag.column)
                    {
                        column.set_manual_width(drag.width);
                    }
                },
                cx,
            );
        }
        cx.notify();
        true
    }

    pub(super) fn column_resize_capture_lost(
        &mut self,
        id: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .details_columns
            .drag
            .as_ref()
            .is_some_and(|drag| drag.id == id)
        {
            self.finish_column_resize(true, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_round_up_for_content_and_keep_manual_limits() {
        assert_eq!(auto_width(40.0, 0., px(4.)), 48);
        assert_eq!(auto_width(40.1, 0., px(4.)), 49);
        assert_eq!(auto_width(2040.1, 0., px(4.)), 2048);
        assert_eq!(auto_width(40., 0., px(1.)), 42);
        assert_eq!(manual_width(100, px(-90.)), ColumnPrefs::MIN_MANUAL_WIDTH);
        assert_eq!(manual_width(2000, px(70.)), ColumnPrefs::MAX_WIDTH);
    }
}
