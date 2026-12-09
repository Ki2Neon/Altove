//! Bounded lifetime for the elevated worker's read-only MFT candidate snapshot.

use std::{
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use super::resident::Resident;

const SNAPSHOT_LIFETIME: Duration = Duration::from_secs(30);
const FAILED_RETRY_DELAY: Duration = Duration::from_secs(10);

pub(super) struct WarmCache {
    state: Mutex<State>,
    generation: AtomicU64,
    changed: Condvar,
}

struct State {
    target: Option<Target>,
    ready: Option<Ready>,
    retired: Weak<Resident>,
    building: bool,
    retry_after: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    key: u64,
    limit: usize,
}

struct Ready {
    resident: Arc<Resident>,
    completed: Instant,
}

#[derive(Clone, Copy)]
pub(super) struct Ticket(u64);

impl State {
    fn can_build(&self, now: Instant) -> bool {
        self.target.is_some()
            && self.ready.is_none()
            && !self.building
            && self
                .retry_after
                .is_none_or(|retry_after| now >= retry_after)
    }
}

impl WarmCache {
    pub(super) const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                target: None,
                ready: None,
                retired: Weak::new(),
                building: false,
                retry_after: None,
            }),
            generation: AtomicU64::new(0),
            changed: Condvar::new(),
        }
    }

    pub(super) fn get(&self, key: u64, limit: usize) -> (Option<Arc<Resident>>, Option<Ticket>) {
        self.get_at(key, limit, Instant::now())
    }

    fn get_at(
        &self,
        key: u64,
        limit: usize,
        now: Instant,
    ) -> (Option<Arc<Resident>>, Option<Ticket>) {
        let target = (limit != 0).then_some(Target { key, limit });
        let (ready, ticket, retired) = {
            let mut state = self.state.lock().unwrap();
            let expired = state.ready.as_ref().is_some_and(|ready| {
                now.saturating_duration_since(ready.completed) >= SNAPSHOT_LIFETIME
            });
            let retired = if state.target != target || expired {
                state.target = target;
                self.invalidate(&mut state)
            } else {
                None
            };
            let ready = state
                .ready
                .as_ref()
                .map(|ready| Arc::clone(&ready.resident));
            let ticket = state
                .can_build(now)
                .then(|| Ticket(self.generation.load(Ordering::Relaxed)));
            (ready, ticket, retired)
        };
        drop(retired);
        (ready, ticket)
    }

    /// Called after the preview so the first search can enumerate immediately.
    /// The builder must return a snapshot only after a successful full scan.
    pub(super) fn prepare(
        &'static self,
        ticket: Ticket,
        build: impl FnOnce(&dyn Fn() -> bool) -> Option<Resident> + Send + 'static,
    ) {
        let Some(build_slot) = self.reserve(ticket, Instant::now()) else {
            return;
        };
        let _ = thread::Builder::new()
            .name("altove-mft-warm".into())
            .spawn(move || {
                let expires = if !build_slot.stopped()
                    && let Some(resident) = build(&|| build_slot.stopped())
                {
                    build_slot.publish(resident)
                } else {
                    None
                };
                drop(build_slot);
                if let Some(expires) = expires {
                    self.expire(ticket, expires);
                }
            });
    }

    pub(super) fn clear(&self) {
        let retired = {
            let mut state = self.state.lock().unwrap();
            state.target = None;
            self.invalidate(&mut state)
        };
        drop(retired);
    }

    fn invalidate(&self, state: &mut State) -> Option<Arc<Resident>> {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_all();
        state.retry_after = None;
        let resident = state.ready.take()?.resident;
        state.retired = Arc::downgrade(&resident);
        Some(resident)
    }

    fn expire(&self, ticket: Ticket, expires: Instant) {
        let mut state = self.state.lock().unwrap();
        while self.generation.load(Ordering::Relaxed) == ticket.0 {
            let remaining = expires.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let retired = self.invalidate(&mut state);
                drop(state);
                drop(retired);
                return;
            }
            state = self.changed.wait_timeout(state, remaining).unwrap().0;
        }
    }

    fn reserve(&self, ticket: Ticket, now: Instant) -> Option<BuildSlot<'_>> {
        let mut state = self.state.lock().unwrap();
        // Active searches may still hold a retired Arc. Wait for their leases
        // to end before allocating the replacement snapshot.
        if self.generation.load(Ordering::Relaxed) != ticket.0
            || !state.can_build(now)
            || state.retired.strong_count() != 0
        {
            return None;
        }
        let limit = state.target?.limit;
        state.building = true;
        Some(BuildSlot {
            cache: self,
            ticket,
            limit,
        })
    }
}

struct BuildSlot<'a> {
    cache: &'a WarmCache,
    ticket: Ticket,
    limit: usize,
}

impl BuildSlot<'_> {
    fn stopped(&self) -> bool {
        self.cache.generation.load(Ordering::Relaxed) != self.ticket.0
    }

    fn publish(&self, resident: Resident) -> Option<Instant> {
        if resident.is_empty() || resident.memory() > self.limit {
            return None;
        }
        let ready = Ready {
            resident: Arc::new(resident),
            completed: Instant::now(),
        };
        let expires = ready.completed + SNAPSHOT_LIFETIME;
        let mut state = self.cache.state.lock().unwrap();
        if self.stopped() {
            return None;
        }
        state.ready = Some(ready);
        self.cache.changed.notify_all();
        Some(expires)
    }
}

impl Drop for BuildSlot<'_> {
    fn drop(&mut self) {
        // The reservation is held until the builder and any rejected result
        // have unwound, including after thread creation failure and panic.
        let mut state = self.cache.state.lock().unwrap();
        state.building = false;
        if !self.stopped() && state.ready.is_none() {
            state.retry_after = Some(Instant::now() + FAILED_RETRY_DELAY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::matcher::Needle;

    use super::*;

    #[test]
    fn background_build_publishes_searchable_rows_and_reuses_the_same_allocation() {
        static CACHE: WarmCache = WarmCache::new();
        let (before, ticket) = CACHE.get(1, 1_024);
        assert!(before.is_none());
        CACHE.prepare(ticket.unwrap(), |stop| {
            assert!(!stop());
            Some(Resident::with_test_row())
        });

        let (state, _) = CACHE
            .changed
            .wait_timeout_while(
                CACHE.state.lock().unwrap(),
                Duration::from_secs(3),
                |state| state.ready.is_none(),
            )
            .unwrap();
        assert!(state.ready.is_some());
        drop(state);
        let (first, rebuild) = CACHE.get(1, 1_024);
        assert!(rebuild.is_none());
        let first = first.unwrap();
        let again = CACHE.get(1, 1_024).0.unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        let mut ids = Vec::new();
        assert!(again.visit(
            &Needle::new("報告", false),
            &|| false,
            &mut |file, parent, _, _| {
                ids.push((file, parent));
                true
            }
        ));
        assert_eq!(ids, [(2, 3)]);
        CACHE.clear();
        assert!(CACHE.get(1, 0).0.is_none());
    }

    #[test]
    fn target_changes_cancel_old_workers_and_ignore_stale_tickets() {
        let cache = WarmCache::new();
        let now = Instant::now();
        let (_, ticket) = cache.get_at(3, 1_024, now);
        let ticket = ticket.unwrap();
        let worker = cache.reserve(ticket, now).unwrap();
        assert!(!worker.stopped());
        assert!(cache.reserve(ticket, now).is_none());

        assert!(cache.get_at(8, 1_024, now).1.is_none());
        assert!(worker.stopped());
        assert!(cache.reserve(ticket, now).is_none());
        drop(worker);

        let (_, next) = cache.get_at(8, 1_024, now);
        let next = next.unwrap();
        let worker = cache.reserve(next, now).unwrap();
        cache.clear();
        assert!(worker.stopped());
        assert!(cache.get_at(8, 0, now).1.is_none());
        drop(worker);
        assert!(cache.reserve(next, now).is_none());
    }

    #[test]
    fn expiry_stops_serving_and_replacement_waits_for_the_last_lease() {
        let cache = WarmCache::new();
        let now = Instant::now();
        let (_, original) = cache.get_at(3, 1_024, now);
        cache.state.lock().unwrap().ready = Some(Ready {
            resident: Arc::new(Resident::default()),
            completed: now,
        });
        let (lease, next) =
            cache.get_at(3, 1_024, now + SNAPSHOT_LIFETIME - Duration::from_nanos(1));
        assert!(next.is_none());
        let lease = lease.unwrap();

        let expired = now + SNAPSHOT_LIFETIME;
        let (entry, next) = cache.get_at(3, 1_024, expired);
        let next = next.unwrap();
        assert!(entry.is_none());
        assert!(cache.reserve(next, expired).is_none());
        drop(lease);
        assert!(cache.reserve(original.unwrap(), expired).is_none());
        assert!(cache.reserve(next, expired).is_some());
    }

    #[test]
    fn failed_work_retries_at_boundary_or_when_budget_changes() {
        let cache = WarmCache::new();
        let now = Instant::now();
        let (_, ticket) = cache.get_at(3, 1_024, now);
        let worker = cache.reserve(ticket.unwrap(), now).unwrap();
        assert!(worker.publish(Resident::default()).is_none());
        drop(worker);
        let retry = cache.state.lock().unwrap().retry_after.unwrap();

        let before = retry - Duration::from_nanos(1);
        assert!(cache.get_at(3, 1_024, before).1.is_none());
        assert!(cache.get_at(3, 1_024, retry).1.is_some());
        assert!(cache.get_at(3, 512, before).1.is_some());
    }

    #[test]
    fn timer_releases_idle_resident_but_never_expires_a_different_target() {
        let cache = WarmCache::new();
        let now = Instant::now();
        let (_, old) = cache.get_at(3, 1_024, now);
        let (_, current) = cache.get_at(8, 1_024, now);
        let resident = Arc::new(Resident::default());
        let weak = Arc::downgrade(&resident);
        cache.state.lock().unwrap().ready = Some(Ready {
            resident,
            completed: now,
        });
        cache.expire(old.unwrap(), now);
        assert_eq!(weak.strong_count(), 1);
        cache.expire(current.unwrap(), now);
        assert_eq!(weak.strong_count(), 0);
    }
}
