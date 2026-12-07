use std::time::{Duration, Instant};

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
            Self::Preview => "画像を読み込み中",
            Self::Thumbnails => "サムネイルを読み込み中",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Work {
    kind: Kind,
    started: Instant,
    fraction: Option<f32>,
}

impl Work {
    pub(super) fn indeterminate(kind: Kind, started: Instant) -> Self {
        Self {
            kind,
            started,
            fraction: None,
        }
    }

    fn reveal_at(self) -> Instant {
        self.started + REVEAL_DELAY
    }

    fn fill(self, elapsed: Duration) -> (f32, f32) {
        if let Some(fraction) = self.fraction {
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

#[derive(Clone, Copy)]
pub(super) struct SearchRun {
    pub(super) started: Instant,
    counts: Option<(usize, usize)>,
}

impl SearchRun {
    pub(super) fn new(total: Option<usize>) -> Self {
        Self {
            started: Instant::now(),
            counts: total.map(|total| (0, total)),
        }
    }

    pub(super) fn record(&mut self, processed: usize) -> bool {
        let Some((previous, total)) = &mut self.counts else {
            return false;
        };
        let current = processed.min(*total);
        if current <= *previous {
            return false;
        }
        *previous = current;
        true
    }

    pub(super) fn work(self) -> Work {
        Work {
            kind: Kind::Search,
            started: self.started,
            fraction: self
                .counts
                .map(|(processed, total)| processed as f32 / total.max(1) as f32),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ThumbnailView {
    pub(super) projection: u64,
    pub(super) size: u32,
}

#[derive(Default)]
pub(super) struct Indicator {
    primary: Option<Work>,
    viewport: Option<ThumbnailView>,
    thumbnail_started: Option<Instant>,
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
                self.thumbnail_started = None;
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
        first_started: Option<Instant>,
    ) -> bool {
        if self.viewport == Some(viewport) && self.thumbnail_started != first_started {
            self.thumbnail_started = first_started;
            return true;
        }
        false
    }

    fn work(&self) -> Option<Work> {
        self.primary.or_else(|| {
            self.thumbnail_started
                .map(|started| Work::indeterminate(Kind::Thumbnails, started))
        })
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
        if work.fraction.is_none() {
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
    fn search_progress_handles_empty_stale_and_complete_counts() {
        let mut empty = SearchRun::new(Some(0));
        assert!(!empty.record(1));
        assert_eq!(empty.work().fill(Duration::ZERO), (0., 0.));

        let mut listing = SearchRun::new(Some(4));
        assert!(listing.record(1));
        assert!(!listing.record(0));
        assert_eq!(listing.work().fill(Duration::ZERO), (0., 20.));
        assert!(listing.record(5));
        assert!(!listing.record(4));
        assert_eq!(listing.work().fill(Duration::ZERO), (0., TRACK_WIDTH));

        let mut recursive = SearchRun::new(None);
        assert!(!recursive.record(1));
        assert_eq!(recursive.work().fill(Duration::ZERO), (0., SEGMENT_WIDTH));
    }

    #[test]
    fn primary_progress_takes_precedence_and_unknown_work_stays_in_the_track() {
        let now = Instant::now();
        let folder = Work::indeterminate(Kind::Folder, now);
        let mut indicator = Indicator {
            primary: Some(folder),
            thumbnail_started: Some(now),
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
        indicator.thumbnail_started = None;
        assert!(indicator.work().is_none());
    }
}
