use std::cell::Cell;

use gpui::{Rgba, Window, WindowAppearance, rgb};
use windows::Win32::{
    Graphics::Gdi::{
        COLOR_BTNFACE, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW,
        COLOR_WINDOWFRAME, COLOR_WINDOWTEXT, GetSysColor, SYS_COLOR_INDEX,
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        WindowsAndMessaging::{
            SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        },
    },
};

#[derive(Clone, Copy)]
pub(crate) enum Role {
    Surface,
    Panel,
    Bar,
    Border,
    Ink,
    Muted,
    Accent,
    Selected,
    SelectionText,
    Hover,
}

#[derive(Clone, Copy)]
enum ColorTheme {
    Light,
    Dark,
    Contrast,
}

thread_local! {
    static ACTIVE: Cell<ColorTheme> = const { Cell::new(ColorTheme::Light) };
}

pub(crate) fn update(window: &Window) {
    let mut config = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    let active = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            config.cbSize,
            Some((&mut config as *mut HIGHCONTRASTW).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok()
        && config.dwFlags.0 & HCF_HIGHCONTRASTON.0 != 0;
    let theme = if active {
        ColorTheme::Contrast
    } else {
        match window.appearance() {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => ColorTheme::Dark,
            WindowAppearance::Light | WindowAppearance::VibrantLight => ColorTheme::Light,
        }
    };
    ACTIVE.set(theme);
}

pub(crate) fn color(role: Role) -> Rgba {
    use Role::*;
    let value = match ACTIVE.get() {
        ColorTheme::Light => match role {
            Surface => 0xffffff,
            Panel => 0xf3f7f8,
            Bar => 0xeaf2f4,
            Border => 0xcadadd,
            Ink | SelectionText => 0x183036,
            Muted => 0x536c71,
            Accent => 0x126e70,
            Selected => 0xd9eeed,
            Hover => 0xeff7f7,
        },
        ColorTheme::Dark => match role {
            Surface => 0x161f22,
            Panel => 0x1c282b,
            Bar => 0x213034,
            Border => 0x465b60,
            Ink | SelectionText => 0xe8f0f0,
            Muted => 0xa5b9bd,
            Accent => 0x79d4d1,
            Selected => 0x315a5b,
            Hover => 0x283e42,
        },
        ColorTheme::Contrast => system_color(match role {
            Surface | Hover => COLOR_WINDOW,
            Panel | Bar => COLOR_BTNFACE,
            Border => COLOR_WINDOWFRAME,
            Ink | Accent => COLOR_WINDOWTEXT,
            Muted => COLOR_GRAYTEXT,
            Selected => COLOR_HIGHLIGHT,
            SelectionText => COLOR_HIGHLIGHTTEXT,
        }),
    };
    rgb(value)
}

fn system_color(index: SYS_COLOR_INDEX) -> u32 {
    let bgr = unsafe { GetSysColor(index) };
    (bgr & 0xff) << 16 | bgr & 0xff00 | (bgr >> 16) & 0xff
}
