use std::cell::Cell;

use gpui::{Rgba, Window, WindowAppearance, rgb};
use serde::{Deserialize, Serialize};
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

impl Role {
    pub(crate) const ALL: [Self; 10] = [
        Self::Surface,
        Self::Panel,
        Self::Bar,
        Self::Border,
        Self::Ink,
        Self::Muted,
        Self::Accent,
        Self::Selected,
        Self::SelectionText,
        Self::Hover,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Surface => "背景",
            Self::Panel => "パネル",
            Self::Bar => "ツールバー",
            Self::Border => "境界線",
            Self::Ink => "本文",
            Self::Muted => "補助文字",
            Self::Accent => "アクセント",
            Self::Selected => "選択背景",
            Self::SelectionText => "選択文字",
            Self::Hover => "ホバー背景",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Theme {
    Light,
    Dark,
    Monokai,
    #[serde(rename = "github_light")]
    GitHubLight,
    #[serde(rename = "github_dark")]
    GitHubDark,
    VisualStudioLight,
    VisualStudioDark,
    NightOwl,
    LightOwl,
    Dracula,
    OneDark,
    Nord,
    SolarizedLight,
    SolarizedDark,
    #[default]
    #[serde(other)]
    System,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ThemeKind {
    System,
    Light,
    Dark,
}

impl Theme {
    pub(crate) const ALL: [Self; 15] = [
        Self::System,
        Self::Light,
        Self::Dark,
        Self::Monokai,
        Self::GitHubLight,
        Self::GitHubDark,
        Self::VisualStudioLight,
        Self::VisualStudioDark,
        Self::NightOwl,
        Self::LightOwl,
        Self::Dracula,
        Self::OneDark,
        Self::Nord,
        Self::SolarizedLight,
        Self::SolarizedDark,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::System => "システム",
            Self::Light => "ライト",
            Self::Dark => "ダーク",
            Self::Monokai => "Monokai",
            Self::GitHubLight => "GitHub Light",
            Self::GitHubDark => "GitHub Dark",
            Self::VisualStudioLight => "Visual Studio Light",
            Self::VisualStudioDark => "Visual Studio Dark",
            Self::NightOwl => "Night Owl",
            Self::LightOwl => "Light Owl",
            Self::Dracula => "Dracula",
            Self::OneDark => "One Dark",
            Self::Nord => "Nord",
            Self::SolarizedLight => "Solarized Light",
            Self::SolarizedDark => "Solarized Dark",
        }
    }

    pub(crate) const fn kind(self) -> ThemeKind {
        match self {
            Self::System => ThemeKind::System,
            Self::Light
            | Self::GitHubLight
            | Self::VisualStudioLight
            | Self::LightOwl
            | Self::SolarizedLight => ThemeKind::Light,
            Self::Dark
            | Self::Monokai
            | Self::GitHubDark
            | Self::VisualStudioDark
            | Self::NightOwl
            | Self::Dracula
            | Self::OneDark
            | Self::Nord
            | Self::SolarizedDark => ThemeKind::Dark,
        }
    }

    pub(crate) const fn search_terms(self) -> &'static str {
        match self {
            Self::VisualStudioLight => "vs vscode ライト 明るい",
            Self::VisualStudioDark => "vs vscode ダーク 暗い",
            _ => match self.kind() {
                ThemeKind::System => "system windows 自動 OS 既定",
                ThemeKind::Light => "light ライト 明るい",
                ThemeKind::Dark => "dark ダーク 暗い",
            },
        }
    }

    pub(crate) fn swatches(self) -> [Rgba; 3] {
        let palette = self.palette();
        [palette.surface, palette.ink, palette.accent].map(rgb)
    }

    const fn palette(self) -> Palette {
        match self {
            Self::System | Self::Light => Palette {
                surface: 0xffffff,
                panel: 0xf3f7f8,
                bar: 0xeaf2f4,
                border: 0xcadadd,
                ink: 0x183036,
                muted: 0x536c71,
                accent: 0x126e70,
                selected: 0xd9eeed,
                hover: 0xeff7f7,
            },
            Self::Dark => Palette {
                surface: 0x161f22,
                panel: 0x1c282b,
                bar: 0x213034,
                border: 0x465b60,
                ink: 0xe8f0f0,
                muted: 0xa5b9bd,
                accent: 0x79d4d1,
                selected: 0x315a5b,
                hover: 0x283e42,
            },
            Self::Monokai => Palette {
                surface: 0x272822,
                panel: 0x20211c,
                bar: 0x30312b,
                border: 0x55564a,
                ink: 0xf8f8f2,
                muted: 0xb9b9ac,
                accent: 0xa6e22e,
                selected: 0x444638,
                hover: 0x35362e,
            },
            Self::GitHubLight => Palette {
                surface: 0xffffff,
                panel: 0xf6f8fa,
                bar: 0xeef1f4,
                border: 0xd0d7de,
                ink: 0x1f2328,
                muted: 0x53606b,
                accent: 0x075ebf,
                selected: 0xddf4ff,
                hover: 0xeff3f6,
            },
            Self::GitHubDark => Palette {
                surface: 0x0d1117,
                panel: 0x161b22,
                bar: 0x21262d,
                border: 0x424b55,
                ink: 0xe6edf3,
                muted: 0x9da7b3,
                accent: 0x58a6ff,
                selected: 0x25384f,
                hover: 0x1b222c,
            },
            Self::VisualStudioLight => Palette {
                surface: 0xffffff,
                panel: 0xf3f3f3,
                bar: 0xe8e8e8,
                border: 0xc9c9c9,
                ink: 0x202020,
                muted: 0x505050,
                accent: 0x005a9c,
                selected: 0xcce8ff,
                hover: 0xe9f2fb,
            },
            Self::VisualStudioDark => Palette {
                surface: 0x1e1e1e,
                panel: 0x252526,
                bar: 0x2d2d2d,
                border: 0x505050,
                ink: 0xd4d4d4,
                muted: 0xa6a6a6,
                accent: 0x75beff,
                selected: 0x264f78,
                hover: 0x2a2d2e,
            },
            Self::NightOwl => Palette {
                surface: 0x011627,
                panel: 0x081e31,
                bar: 0x10293e,
                border: 0x365063,
                ink: 0xd6deeb,
                muted: 0x9aaec2,
                accent: 0x82aaff,
                selected: 0x1d3b53,
                hover: 0x0d2638,
            },
            Self::LightOwl => Palette {
                surface: 0xfbfbfb,
                panel: 0xf0f0f0,
                bar: 0xeaeaea,
                border: 0xc9c9d2,
                ink: 0x403f53,
                muted: 0x58596a,
                accent: 0x0550ae,
                selected: 0xdce5f0,
                hover: 0xecf1f6,
            },
            Self::Dracula => Palette {
                surface: 0x282a36,
                panel: 0x21222c,
                bar: 0x343746,
                border: 0x565a70,
                ink: 0xf8f8f2,
                muted: 0xbfc0cf,
                accent: 0xbd93f9,
                selected: 0x44475a,
                hover: 0x343746,
            },
            Self::OneDark => Palette {
                surface: 0x282c34,
                panel: 0x21252b,
                bar: 0x303540,
                border: 0x545b69,
                ink: 0xabb2bf,
                muted: 0x9da5b5,
                accent: 0x61afef,
                selected: 0x3e4451,
                hover: 0x333842,
            },
            Self::Nord => Palette {
                surface: 0x2e3440,
                panel: 0x292e39,
                bar: 0x3b4252,
                border: 0x5a657a,
                ink: 0xeceff4,
                muted: 0xb9c5d8,
                accent: 0x88c0d0,
                selected: 0x434c5e,
                hover: 0x3b4252,
            },
            Self::SolarizedLight => Palette {
                surface: 0xfdf6e3,
                panel: 0xeee8d5,
                bar: 0xe8e2cf,
                border: 0xc7c0a9,
                ink: 0x334c52,
                muted: 0x4e6468,
                accent: 0x005f8f,
                selected: 0xd5e7e7,
                hover: 0xe9efdc,
            },
            Self::SolarizedDark => Palette {
                surface: 0x002b36,
                panel: 0x00242e,
                bar: 0x073642,
                border: 0x38616a,
                ink: 0xa6b6b4,
                muted: 0x93a1a1,
                accent: 0x68bef3,
                selected: 0x124a55,
                hover: 0x0b3844,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
struct Palette {
    surface: u32,
    panel: u32,
    bar: u32,
    border: u32,
    ink: u32,
    muted: u32,
    accent: u32,
    selected: u32,
    hover: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum ThemeChoice {
    Preset(Theme),
    Custom { custom: u64 },
}

impl Default for ThemeChoice {
    fn default() -> Self {
        Self::Preset(Theme::System)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub(crate) struct CustomTheme {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) palette: CustomPalette,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub(crate) struct CustomPalette {
    #[serde(flatten)]
    palette: Palette,
    selection_text: u32,
}

impl CustomPalette {
    pub(crate) fn from_preset(preset: Theme, dark: bool) -> Self {
        let preset = if preset == Theme::System {
            if dark { Theme::Dark } else { Theme::Light }
        } else {
            preset
        };
        let palette = preset.palette();
        Self {
            palette,
            selection_text: palette.ink,
        }
    }

    pub(crate) fn for_choice(choice: ThemeChoice, customs: &[CustomTheme], dark: bool) -> Self {
        match choice {
            ThemeChoice::Preset(preset) => Self::from_preset(preset, dark),
            ThemeChoice::Custom { custom } => {
                customs.iter().find(|theme| theme.id == custom).map_or_else(
                    || Self::from_preset(Theme::System, dark),
                    |theme| theme.palette,
                )
            }
        }
    }

    pub(crate) fn color(self, role: Role) -> u32 {
        if role == Role::SelectionText {
            self.selection_text
        } else {
            self.palette.color(role)
        }
    }

    pub(crate) fn set_color(&mut self, role: Role, value: u32) {
        *match role {
            Role::Surface => &mut self.palette.surface,
            Role::Panel => &mut self.palette.panel,
            Role::Bar => &mut self.palette.bar,
            Role::Border => &mut self.palette.border,
            Role::Ink => &mut self.palette.ink,
            Role::Muted => &mut self.palette.muted,
            Role::Accent => &mut self.palette.accent,
            Role::Selected => &mut self.palette.selected,
            Role::SelectionText => &mut self.selection_text,
            Role::Hover => &mut self.palette.hover,
        } = value;
    }

    pub(crate) fn swatches(self) -> [Rgba; 3] {
        [Role::Surface, Role::Ink, Role::Accent].map(|role| rgb(self.color(role)))
    }

    pub(crate) fn is_valid(self) -> bool {
        Role::ALL
            .into_iter()
            .all(|role| self.color(role) <= 0xff_ffff)
    }

    pub(crate) fn has_low_text_contrast(self) -> bool {
        [
            (Role::Ink, Role::Surface),
            (Role::Ink, Role::Panel),
            (Role::Ink, Role::Bar),
            (Role::Ink, Role::Hover),
            (Role::Muted, Role::Surface),
            (Role::SelectionText, Role::Selected),
        ]
        .into_iter()
        .any(|(ink, background)| contrast(self.color(ink), self.color(background)) < 4.5)
    }
}

pub(crate) fn parse_rgb(value: &str) -> Option<u32> {
    let value = value.trim().strip_prefix('#')?;
    if value.len() != 6 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(value, 16).ok()
}

fn contrast(a: u32, b: u32) -> f32 {
    let luminance = |rgb: u32| {
        let channel = |shift: u32| {
            let srgb = ((rgb >> shift) & 0xff) as f32 / 255.;
            if srgb <= 0.04045 {
                srgb / 12.92
            } else {
                ((srgb + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    };
    let a = luminance(a);
    let b = luminance(b);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

impl Palette {
    fn color(self, role: Role) -> u32 {
        match role {
            Role::Surface => self.surface,
            Role::Panel => self.panel,
            Role::Bar => self.bar,
            Role::Border => self.border,
            Role::Ink | Role::SelectionText => self.ink,
            Role::Muted => self.muted,
            Role::Accent => self.accent,
            Role::Selected => self.selected,
            Role::Hover => self.hover,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ColorTheme {
    Preset(Theme),
    Custom(CustomPalette),
    Contrast,
}

impl ColorTheme {
    fn resolve(
        preferred: ThemeChoice,
        customs: &[CustomTheme],
        dark: bool,
        contrast: bool,
    ) -> Self {
        if contrast {
            return Self::Contrast;
        }
        let system = || Self::Preset(if dark { Theme::Dark } else { Theme::Light });
        match preferred {
            ThemeChoice::Preset(Theme::System) => system(),
            ThemeChoice::Preset(preset) => Self::Preset(preset),
            ThemeChoice::Custom { custom } => customs
                .iter()
                .find(|theme| theme.id == custom)
                .map_or_else(system, |theme| Self::Custom(theme.palette)),
        }
    }
}

thread_local! {
    static ACTIVE: Cell<ColorTheme> = const { Cell::new(ColorTheme::Preset(Theme::Light)) };
}

pub(crate) fn resolve(
    window: &Window,
    preferred: ThemeChoice,
    customs: &[CustomTheme],
) -> ColorTheme {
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
    ColorTheme::resolve(preferred, customs, window_is_dark(window), active)
}

pub(crate) fn window_is_dark(window: &Window) -> bool {
    matches!(
        window.appearance(),
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    )
}

pub(crate) fn set_active(theme: ColorTheme) {
    ACTIVE.set(theme);
}

pub(crate) fn color(role: Role) -> Rgba {
    rgb(color_value(role))
}

pub(crate) fn color_value(role: Role) -> u32 {
    use Role::*;
    match ACTIVE.get() {
        ColorTheme::Preset(theme) => theme.palette().color(role),
        ColorTheme::Custom(palette) => palette.color(role),
        ColorTheme::Contrast => system_color(match role {
            Surface | Hover => COLOR_WINDOW,
            Panel | Bar => COLOR_BTNFACE,
            Border => COLOR_WINDOWFRAME,
            Ink | Accent => COLOR_WINDOWTEXT,
            Muted => COLOR_GRAYTEXT,
            Selected => COLOR_HIGHLIGHT,
            SelectionText => COLOR_HIGHLIGHTTEXT,
        }),
    }
}

pub(crate) fn action_highlight() -> (Rgba, Rgba) {
    if matches!(ACTIVE.get(), ColorTheme::Contrast) {
        return (color(Role::Selected), color(Role::SelectionText));
    }
    let ink = color_value(Role::Ink);
    let background = action_background(ink);
    (rgb(background), rgb(ink))
}

fn action_background(ink: u32) -> u32 {
    // Labels keep their theme ink when hovered. Pick a red that contrasts with it.
    [0xc42b1c, 0xffc8c2, 0x771911, 0xfff1ef, 0x360906]
        .into_iter()
        .find(|background| contrast(*background, ink) >= 4.5)
        .unwrap_or_else(|| {
            if contrast(0x170000, ink) >= contrast(0xfffefe, ink) {
                0x170000
            } else {
                0xfffefe
            }
        })
}

pub(crate) fn scrim() -> Rgba {
    Rgba {
        a: 0.46,
        ..rgb(0x000000)
    }
}

fn system_color(index: SYS_COLOR_INDEX) -> u32 {
    let bgr = unsafe { GetSysColor(index) };
    (bgr & 0xff) << 16 | bgr & 0xff00 | (bgr >> 16) & 0xff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_action_highlight_contrasts_with_every_preset_ink() {
        for theme in Theme::ALL {
            let ink = theme.palette().ink;
            assert!(contrast(action_background(ink), ink) >= 4.5, "{theme:?}");
        }
        assert_eq!(action_background(0xf8f8f2), 0xc42b1c);
        assert_eq!(action_background(0x183036), 0xffc8c2);

        let previous = ACTIVE.replace(ColorTheme::Contrast);
        assert_eq!(
            action_highlight(),
            (color(Role::Selected), color(Role::SelectionText))
        );
        ACTIVE.set(previous);
    }

    #[test]
    fn windows_contrast_takes_precedence_and_system_follows_appearance() {
        assert_eq!(
            ColorTheme::resolve(ThemeChoice::default(), &[], false, false),
            ColorTheme::Preset(Theme::Light)
        );
        assert_eq!(
            ColorTheme::resolve(ThemeChoice::default(), &[], true, false),
            ColorTheme::Preset(Theme::Dark)
        );
        assert_eq!(
            ColorTheme::resolve(ThemeChoice::Preset(Theme::Nord), &[], false, false),
            ColorTheme::Preset(Theme::Nord)
        );
        for preferred in Theme::ALL {
            assert_eq!(
                ColorTheme::resolve(ThemeChoice::Preset(preferred), &[], true, true),
                ColorTheme::Contrast
            );
        }
    }

    #[test]
    fn custom_color_boundaries_and_selection_text() {
        for (hex, expected) in [
            ("#000000", 0),
            ("#FFFFFF", 0xffffff),
            (" #aA00bB ", 0xaa00bb),
        ] {
            assert_eq!(parse_rgb(hex), Some(expected));
        }
        for hex in [
            "",
            "000000",
            "#12345",
            "#1234567",
            "#１２３４５６",
            "#00000X",
        ] {
            assert_eq!(parse_rgb(hex), None);
        }
        let mut palette = CustomPalette::from_preset(Theme::Light, false);
        palette.set_color(Role::SelectionText, palette.color(Role::Selected));
        assert!(palette.has_low_text_contrast());
        let themes = [CustomTheme {
            id: 1,
            name: "Custom".into(),
            palette,
        }];
        let selected = ThemeChoice::Custom { custom: 1 };
        assert_eq!(
            ColorTheme::resolve(selected, &themes, false, false),
            ColorTheme::Custom(palette)
        );
        assert_eq!(
            ColorTheme::resolve(selected, &themes, false, true),
            ColorTheme::Contrast
        );
        assert_eq!(
            ColorTheme::resolve(selected, &[], true, false),
            ColorTheme::Preset(Theme::Dark)
        );
    }

    #[test]
    fn preset_text_is_readable_on_the_main_surfaces() {
        for theme in Theme::ALL {
            let palette = theme.palette();
            for (foreground, background) in [
                (palette.ink, palette.surface),
                (palette.ink, palette.panel),
                (palette.ink, palette.bar),
                (palette.ink, palette.selected),
                (palette.muted, palette.surface),
                (palette.muted, palette.panel),
                (palette.accent, palette.panel),
            ] {
                assert!(
                    contrast_ratio(foreground, background) >= 4.5,
                    "{}: {foreground:06x} on {background:06x}",
                    theme.label()
                );
            }
        }
    }

    fn contrast_ratio(foreground: u32, background: u32) -> f64 {
        fn luminance(rgb: u32) -> f64 {
            let channel = |shift| {
                let value = f64::from((rgb >> shift) & 0xff_u32) / 255.;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
        }
        let a = luminance(foreground);
        let b = luminance(background);
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }
}
