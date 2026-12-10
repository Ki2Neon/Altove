//! Samples the Windows API calls of one catalogue scan on its I/O threads.

#[derive(Clone, Copy)]
pub(super) enum Api {
    Open,
    Tag,
    Read,
    Close,
}

#[cfg(not(all(test, feature = "search-perf")))]
#[inline]
pub(super) fn measure<T>(_: Api, operation: impl FnOnce() -> T) -> T {
    operation()
}

#[cfg(all(test, feature = "search-perf"))]
mod sampled {
    use std::{
        cell::{Cell, RefCell},
        sync::Mutex,
        time::{Duration, Instant},
    };

    use super::Api;

    const STRIDE: u8 = 64;

    thread_local! {
        static POSITION: Cell<u8> = const { Cell::new(0) };
        static SAMPLE: RefCell<Option<[Calls; 4]>> = const { RefCell::new(None) };
    }

    #[derive(Clone, Copy, Default)]
    struct Calls {
        count: u64,
        elapsed: Duration,
    }

    #[derive(Default)]
    struct Totals {
        directories: u64,
        calls: [Calls; 4],
    }

    #[derive(Default)]
    pub(in crate::search) struct ScanProfile {
        totals: Mutex<Totals>,
    }

    impl ScanProfile {
        pub(in crate::search) fn enabled() -> Option<Self> {
            std::env::var_os("ALTOVE_TEST_DIRECTORY_IO_PROFILE")
                .is_some_and(|value| value == "1")
                .then(Self::default)
        }

        pub(in crate::search) fn sample<T>(&self, read: impl FnOnce() -> T) -> T {
            let sampled = POSITION.with(|position| {
                let index = position.get();
                position.set((index + 1) % STRIDE);
                index == 0
            });
            if !sampled {
                return read();
            }
            SAMPLE.with(|sample| sample.replace(Some([Calls::default(); 4])));
            let _guard = FinishSample(self);
            read()
        }

        pub(in crate::search) fn log(&self) {
            let totals = self.totals.lock().unwrap();
            eprintln!(
                "altove_perf search_catalogue_io_sample {} {STRIDE}",
                totals.directories,
            );
            for (api, phase) in [
                (Api::Open, "open"),
                (Api::Tag, "tag"),
                (Api::Read, "read"),
                (Api::Close, "close"),
            ] {
                let calls = totals.calls[api as usize];
                eprintln!(
                    "altove_perf search_catalogue_io {phase} {} {:.3}",
                    calls.count,
                    calls.elapsed.as_secs_f64() * 1_000.0,
                );
            }
        }
    }

    struct FinishSample<'a>(&'a ScanProfile);

    impl Drop for FinishSample<'_> {
        fn drop(&mut self) {
            let calls = SAMPLE.with(|sample| sample.take()).unwrap();
            let mut totals = self.0.totals.lock().unwrap();
            totals.directories += 1;
            for (all, sampled) in totals.calls.iter_mut().zip(calls) {
                all.count += sampled.count;
                all.elapsed += sampled.elapsed;
            }
        }
    }

    pub(in crate::search::local_directory) fn measure<T>(
        api: Api,
        operation: impl FnOnce() -> T,
    ) -> T {
        SAMPLE.with(|sample| {
            let mut sample = sample.borrow_mut();
            let Some(calls) = sample.as_mut() else {
                return operation();
            };
            let started = Instant::now();
            let result = operation();
            let call = &mut calls[api as usize];
            call.count += 1;
            call.elapsed += started.elapsed();
            result
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn directory_api_samples_are_isolated_and_keep_their_call_counts() {
            POSITION.set(0);
            let first = ScanProfile::default();
            let second = ScanProfile::default();
            for _ in 0..STRIDE {
                first.sample(|| {
                    measure(Api::Open, || 7);
                    measure(Api::Read, || ());
                    measure(Api::Read, || ());
                });
            }
            measure(Api::Open, || ());
            assert_eq!(second.sample(|| measure(Api::Tag, || 9)), 9);
            let first = first.totals.lock().unwrap();
            let second = second.totals.lock().unwrap();
            assert_eq!(first.directories, 1);
            assert_eq!(first.calls.map(|calls| calls.count), [1, 0, 2, 0]);
            assert_eq!(second.directories, 1);
            assert_eq!(second.calls.map(|calls| calls.count), [0, 1, 0, 0]);
        }
    }
}

#[cfg(all(test, feature = "search-perf"))]
pub(in crate::search) use sampled::ScanProfile;
#[cfg(all(test, feature = "search-perf"))]
pub(super) use sampled::measure;
