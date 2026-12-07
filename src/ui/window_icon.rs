use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::{
        HiDpi::GetSystemMetricsForDpi,
        WindowsAndMessaging::{
            CreateIconFromResourceEx, DestroyIcon, HICON, ICON_BIG, ICON_SMALL, LR_DEFAULTCOLOR,
            SM_CXICON, SM_CXSMICON, SendMessageW, WM_SETICON,
        },
    },
};

use crate::app_icon_art::{Colors, render_png};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct IconKey {
    pub(super) colors: Colors,
    pub(super) dpi: u32,
}

pub(super) struct WindowIcons {
    large: Icon,
    small: Icon,
}

impl WindowIcons {
    pub(super) fn new(key: IconKey) -> Result<Self, String> {
        // SAFETY: The metric constants and window DPI are valid Win32 inputs.
        let (large, small) = unsafe {
            (
                GetSystemMetricsForDpi(SM_CXICON, key.dpi),
                GetSystemMetricsForDpi(SM_CXSMICON, key.dpi),
            )
        };
        Ok(Self {
            large: Icon::new(key.colors, large.clamp(1, 256) as u32)?,
            small: Icon::new(key.colors, small.clamp(1, 256) as u32)?,
        })
    }

    pub(super) fn publish(&self, hwnd: HWND) {
        // SAFETY: The UI thread owns the HWND and keeps these icons alive while attached.
        unsafe {
            for (kind, icon) in [(ICON_BIG, &self.large), (ICON_SMALL, &self.small)] {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(kind as usize)),
                    Some(LPARAM(icon.0.0 as isize)),
                );
            }
        }
    }
}

struct Icon(HICON);

impl Icon {
    fn new(colors: Colors, size: u32) -> Result<Self, String> {
        let png = render_png(colors, size)?;
        let mut aligned = vec![0_u32; png.len().div_ceil(size_of::<u32>())];
        // SAFETY: The initialized allocation has enough capacity for png.len() bytes.
        let data =
            unsafe { std::slice::from_raw_parts_mut(aligned.as_mut_ptr().cast::<u8>(), png.len()) };
        data.copy_from_slice(&png);
        // SAFETY: Win32 reads the DWORD-aligned PNG during the call and returns an owned HICON.
        unsafe {
            CreateIconFromResourceEx(
                data,
                true,
                0x0003_0000,
                size as i32,
                size as i32,
                LR_DEFAULTCOLOR,
            )
        }
        .map(Self)
        .map_err(|error| error.to_string())
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: The handle is owned exclusively by this value.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{
        Graphics::Gdi::{BITMAP, DeleteObject, GetObjectW, HGDIOBJ},
        UI::WindowsAndMessaging::{GetIconInfo, ICONINFO},
    };

    #[test]
    fn windows_decodes_the_app_icon_at_caption_and_task_switcher_sizes() {
        let colors = Colors {
            fill: 0x000000,
            outline: 0xffffff,
        };
        for size in [16, 32, 48, 64] {
            let icon = Icon::new(colors, size).unwrap();
            let mut info = ICONINFO::default();
            let mut bitmap = BITMAP::default();
            // SAFETY: GetIconInfo returns owned bitmap handles and initializes the output.
            let bytes = unsafe {
                GetIconInfo(icon.0, &mut info).unwrap();
                let bytes = GetObjectW(
                    HGDIOBJ(info.hbmColor.0),
                    size_of::<BITMAP>() as i32,
                    Some((&mut bitmap as *mut BITMAP).cast()),
                );
                let _ = DeleteObject(info.hbmColor.into());
                let _ = DeleteObject(info.hbmMask.into());
                bytes
            };
            assert_eq!(bytes as usize, size_of::<BITMAP>());
            assert_eq!(
                (bitmap.bmWidth, bitmap.bmHeight),
                (size as i32, size as i32)
            );
        }
    }
}
