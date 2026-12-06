use std::{env, mem::size_of_val};

use windows::Win32::{
    Foundation::{HANDLE, HWND},
    System::{
        StationsAndDesktops::{
            CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation,
            GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
        },
        Threading::GetCurrentThreadId,
    },
    UI::WindowsAndMessaging::GetWindowThreadProcessId,
};

pub(super) fn allows_background_menu(parent: HWND) -> bool {
    check_private_desktop(parent).unwrap_or(false)
}

fn check_private_desktop(parent: HWND) -> Option<bool> {
    let expected = env::var("ALTOVE_UI_TEST_DESKTOP").ok()?;
    let (expected_station, expected_desktop) = expected.split_once('\\')?;
    if !is_fixture_name(expected_desktop) {
        return Some(false);
    }

    let station = unsafe { GetProcessWindowStation() }.ok()?;
    if object_name(HANDLE(station.0))? != expected_station {
        return Some(false);
    }

    let parent_thread = unsafe { GetWindowThreadProcessId(parent, None) };
    if parent_thread == 0 {
        return Some(false);
    }

    // GetThreadDesktop returns borrowed handles. Only the input-desktop handle is owned.
    let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    let parent = unsafe { GetThreadDesktop(parent_thread) }.ok()?;
    if object_name(HANDLE(current.0))? != expected_desktop
        || object_name(HANDLE(parent.0))? != expected_desktop
    {
        return Some(false);
    }

    let input =
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }.ok()?;
    let input_name = object_name(HANDLE(input.0));
    unsafe { CloseDesktop(input) }.ok()?;
    Some(input_name? != expected_desktop)
}

fn object_name(object: HANDLE) -> Option<String> {
    let mut name = [0_u16; 256];
    unsafe {
        GetUserObjectInformationW(
            object,
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    }
    .ok()?;
    let end = name.iter().position(|&unit| unit == 0)?;
    String::from_utf16(&name[..end]).ok()
}

fn is_fixture_name(name: &str) -> bool {
    name.strip_prefix("AltoveTest-").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

#[cfg(test)]
mod tests {
    use super::is_fixture_name;

    #[test]
    fn confines_background_override_to_generated_fixture_names() {
        assert!(is_fixture_name(
            "AltoveTest-0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_fixture_name("Default"));
        assert!(!is_fixture_name(
            "AltoveTest-0123456789abcdef0123456789abcde"
        ));
        assert!(!is_fixture_name(
            "AltoveTest-0123456789abcdef0123456789abcdeg"
        ));
        assert!(!is_fixture_name(
            "WinSta0\\AltoveTest-0123456789abcdef0123456789abcdef"
        ));
    }
}
