use std::time::Instant;

use windows::Win32::{
    Foundation::FILETIME,
    System::Threading::{GetCurrentProcess, GetProcessTimes},
};

fn process_cpu_ms() -> f64 {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // The current process pseudo-handle and the four output pointers remain valid for the call.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }
    .expect("read process CPU time");
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks(kernel) + ticks(user)) as f64 / 10_000.0
}

pub(super) struct PhaseTiming {
    wall: Instant,
    cpu_ms: f64,
}

impl PhaseTiming {
    pub(super) fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu_ms: process_cpu_ms(),
        }
    }

    pub(super) fn report(&mut self, phase: &str) {
        let previous = std::mem::replace(self, Self::start());
        let wall_ms = (self.wall - previous.wall).as_secs_f64() * 1_000.0;
        let cpu_ms = self.cpu_ms - previous.cpu_ms;
        eprintln!("search phase {phase}: {wall_ms:.3} ms wall, {cpu_ms:.3} ms CPU");
    }
}
