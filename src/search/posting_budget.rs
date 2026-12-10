use std::sync::atomic::{AtomicU32, Ordering};

static DISK_MIB: AtomicU32 = AtomicU32::new(super::DEFAULT_DISK_INDEX_GIB * 1_024);

pub(super) fn set_budget_mib(mib: u32) {
    DISK_MIB.store(mib, Ordering::Relaxed);
}

pub(super) fn budget() -> u64 {
    u64::from(DISK_MIB.load(Ordering::Relaxed)) * 1_024 * 1_024
}
