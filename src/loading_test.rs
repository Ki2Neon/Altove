use std::{env, ffi::OsStr, path::Path, thread, time::Duration};

pub(crate) const DELAY: Duration = Duration::from_millis(1_400);

pub(crate) fn pause_path(path: &Path) {
    if requested("ALTOVE_TEST_PROGRESS_PATH", path.as_os_str()) {
        thread::sleep(DELAY);
    }
}

pub(crate) fn pause_search(query: &str) -> bool {
    requested("ALTOVE_TEST_PROGRESS_QUERY", OsStr::new(query))
}

fn requested(variable: &str, value: &OsStr) -> bool {
    env::var_os(variable).as_deref() == Some(value)
}
