use std::{
    ops::Range,
    time::{Duration, Instant},
};

use gpui::{Context, IntoElement, Render, Rgba, Window, div, prelude::*, px};

use crate::theme::{Role, color};

const REVEAL_DELAY: Duration = Duration::from_millis(150);
const ANIMATION_INTERVAL: Duration = Duration::from_millis(33);
const TRACK_WIDTH: f32 = 80.;
const SEGMENT_WIDTH: f32 = 24.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kind {
    Folder,
    Search,
    Preview,
    Thumbnails,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Folder => "フォルダーを読み込み中",
            Self::Search => "検索中",
            Self::Preview => "プレビューを読み込み中",
            Self::Thumbnails => "サムネイルを読み込み中",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Work {
    kind: Kind,
    pub(super) started: Instant,
    processed: usize,
    total: Option<usize>,
}

impl Work {
    pub(super) fn new(kind: Kind, started: Instant, total: Option<usize>) -> Self {
        Self {
            kind,
            started,
            processed: 0,
            total,
        }
    }

    pub(super) fn record(&mut self, processed: usize) -> bool {
        let current = self.total.map_or(processed, |total| processed.min(total));
        if current <= self.processed {
            return false;
        }
        self.processed = current;
        true
    }

    fn count_label(self) -> String {
        match self.total {
            Some(total) => format!("{} / {total} 件", self.processed),
            None => format!("{} / — 件", self.processed),
        }
    }

    fn reveal_at(self) -> Instant {
        self.started + REVEAL_DELAY
    }

    fn fill(self, elapsed: Duration) -> (f32, f32) {
        if let Some(total) = self.total {
            let fraction = self.processed as f32 / total.max(1) as f32;
            (0., TRACK_WIDTH * fraction)
        } else {
            let phase = (elapsed.as_secs_f32() / 0.65) % 2.;
            (
                (TRACK_WIDTH - SEGMENT_WIDTH) * (1. - (phase - 1.).abs()),
                SEGMENT_WIDTH,
            )
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ThumbnailView {
    pub(super) projection: u64,
    pub(super) size: u32,
}

#[derive(PartialEq)]
pub(super) struct ThumbnailProgress {
    pub(super) rows: Range<usize>,
    pub(super) work: Work,
}

#[derive(Default)]
pub(super) struct Indicator {
    primary: Option<Work>,
    viewport: Option<ThumbnailView>,
    thumbnails: Option<ThumbnailProgress>,
    colors: Option<(Rgba, Rgba)>,
    redraw_at: Option<Instant>,
}

impl Indicator {
    pub(super) fn update(
        &mut self,
        work: Option<Work>,
        viewport: Option<ThumbnailView>,
        cx: &mut Context<Self>,
    ) {
        let colors = (color(Role::Border), color(Role::Accent));
        if self.primary != work || self.viewport != viewport || self.colors != Some(colors) {
            if self.viewport != viewport {
                self.thumbnails = None;
            }
            self.primary = work;
            self.viewport = viewport;
            self.colors = Some(colors);
            cx.notify();
        }
    }

    pub(super) fn update_thumbnails(
        &mut self,
        viewport: ThumbnailView,
        mut progress: Option<ThumbnailProgress>,
    ) -> bool {
        if self.viewport != Some(viewport) {
            return false;
        }
        if let (Some(next), Some(previous)) = (&mut progress, &self.thumbnails)
            && next.rows == previous.rows
            && next.work.total == previous.work.total
        {
            next.work.started = next.work.started.min(previous.work.started);
        }
        if self.thumbnails == progress {
            return false;
        }
        self.thumbnails = progress;
        true
    }

    fn work(&self) -> Option<Work> {
        self.primary
            .or_else(|| self.thumbnails.as_ref().map(|progress| progress.work))
    }

    fn wake_at(&mut self, redraw_at: Instant, cx: &mut Context<Self>) {
        if self.redraw_at.is_none_or(|pending| pending > redraw_at) {
            self.redraw_at = Some(redraw_at);
            let timer = cx
                .background_executor()
                .timer(redraw_at.saturating_duration_since(Instant::now()));
            cx.spawn(async move |indicator, cx| {
                timer.await;
                let _ = indicator.update(cx, |indicator, cx| {
                    if indicator.redraw_at == Some(redraw_at) {
                        indicator.redraw_at = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }
}

impl Render for Indicator {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (Some(work), Some((track, fill))) = (self.work(), self.colors) else {
            self.redraw_at = None;
            return div().into_any_element();
        };
        let now = Instant::now();
        if now < work.reveal_at() {
            self.wake_at(work.reveal_at(), cx);
            return div().into_any_element();
        }
        if work.total.is_none() {
            self.wake_at(now + ANIMATION_INTERVAL, cx);
        } else {
            self.redraw_at = None;
        }
        let (left, width) = work.fill(now - work.reveal_at());
        div()
            .id("loading-progress")
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap_2()
            .pl_4()
            .child(work.kind.label())
            .child(work.count_label())
            .child(
                div()
                    .relative()
                    .w(px(TRACK_WIDTH))
                    .h(px(6.))
                    .rounded_full()
                    .overflow_hidden()
                    .bg(track)
                    .child(
                        div()
                            .absolute()
                            .left(px(left))
                            .h_full()
                            .w(px(width))
                            .rounded_full()
                            .bg(fill),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_displays_actual_counts_and_clamps_to_a_known_total() {
        let now = Instant::now();
        let mut empty = Work::new(Kind::Search, now, Some(0));
        assert!(!empty.record(1));
        assert_eq!(empty.count_label(), "0 / 0 件");
        assert_eq!(empty.fill(Duration::ZERO), (0., 0.));

        let mut listing = Work::new(Kind::Search, now, Some(4));
        assert!(listing.record(1));
        assert!(!listing.record(0));
        assert_eq!(listing.count_label(), "1 / 4 件");
        assert_eq!(listing.fill(Duration::ZERO), (0., 20.));
        assert!(listing.record(5));
        assert!(!listing.record(4));
        assert_eq!(listing.count_label(), "4 / 4 件");
        assert_eq!(listing.fill(Duration::ZERO), (0., TRACK_WIDTH));

        let mut recursive = Work::new(Kind::Search, now, None);
        assert!(recursive.record(3));
        assert!(!recursive.record(2));
        assert_eq!(recursive.count_label(), "3 / — 件");
        assert_eq!(recursive.fill(Duration::ZERO), (0., SEGMENT_WIDTH));
    }

    #[test]
    fn primary_progress_takes_precedence_and_unknown_work_stays_in_the_track() {
        let now = Instant::now();
        let folder = Work::new(Kind::Folder, now, None);
        let mut indicator = Indicator {
            primary: Some(folder),
            thumbnails: Some(ThumbnailProgress {
                rows: 0..1,
                work: Work::new(Kind::Thumbnails, now, Some(1)),
            }),
            ..Indicator::default()
        };
        assert_eq!(indicator.work().unwrap().kind, Kind::Folder);
        assert_eq!(folder.reveal_at(), now + Duration::from_millis(150));
        assert_eq!(folder.fill(Duration::ZERO), (0., SEGMENT_WIDTH));
        assert_eq!(
            folder.fill(Duration::from_millis(650)),
            (TRACK_WIDTH - SEGMENT_WIDTH, SEGMENT_WIDTH)
        );
        indicator.primary = None;
        assert_eq!(indicator.work().unwrap().kind, Kind::Thumbnails);
        indicator.thumbnails = None;
        assert!(indicator.work().is_none());
    }

    #[test]
    fn thumbnail_updates_keep_the_timer_for_the_same_visible_rows() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let viewport = ThumbnailView {
            projection: 1,
            size: 84,
        };
        let mut indicator = Indicator {
            viewport: Some(viewport),
            ..Indicator::default()
        };
        let batch = |rows, started, completed| {
            let mut work = Work::new(Kind::Thumbnails, started, Some(2));
            work.record(completed);
            Some(ThumbnailProgress { rows, work })
        };
        assert!(indicator.update_thumbnails(viewport, batch(0..2, now, 0)));
        assert!(indicator.update_thumbnails(viewport, batch(0..2, later, 1)));
        assert_eq!(indicator.work().unwrap().started, now);
        assert_eq!(indicator.work().unwrap().count_label(), "1 / 2 件");
        assert!(indicator.update_thumbnails(viewport, batch(2..4, later, 0)));
        assert_eq!(indicator.work().unwrap().started, later);
        assert!(indicator.update_thumbnails(viewport, None));
        assert!(indicator.work().is_none());
    }
}
