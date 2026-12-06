use std::{mem::size_of, ptr};

use resvg::{tiny_skia, usvg};
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, COLOR_MENUTEXT, CreateDIBSection, DIB_RGB_COLORS,
            DeleteObject, GetSysColor, HBITMAP, HGDIOBJ,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                GetMenuItemCount, HMENU, InsertMenuItemW, MENUINFO, MENUITEMINFOW, MIIM_BITMAP,
                MIIM_ID, MIIM_STRING, MIM_STYLE, MNS_CHECKORBMP, SetMenuInfo,
            },
        },
    },
    core::PWSTR,
};

pub(super) struct BitmapItems {
    size: u32,
    color: u32,
    images: Vec<Bitmap>,
}

impl BitmapItems {
    pub(super) fn new(owner: HWND) -> Self {
        let dpi = unsafe { GetDpiForWindow(owner) };
        let dpi = if dpi == 0 { 96 } else { dpi };
        Self {
            size: (dpi * 16).div_ceil(96),
            color: unsafe { GetSysColor(COLOR_MENUTEXT) },
            images: Vec::new(),
        }
    }

    pub(super) fn share_check_and_icon_column(menu: HMENU) -> Result<(), String> {
        let info = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_STYLE,
            dwStyle: MNS_CHECKORBMP,
            ..Default::default()
        };
        unsafe { SetMenuInfo(menu, &info) }.map_err(|error| error.to_string())
    }

    pub(super) fn append(
        &mut self,
        menu: HMENU,
        id: u32,
        label: &str,
        svg: &str,
    ) -> Result<(), String> {
        let image = bitmap(svg, self.size, self.color);
        let mut label: Vec<_> = label.encode_utf16().chain([0]).collect();
        let mut item = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_ID | MIIM_STRING,
            wID: id,
            dwTypeData: PWSTR(label.as_mut_ptr()),
            ..Default::default()
        };
        if let Some(image) = &image {
            item.fMask |= MIIM_BITMAP;
            item.hbmpItem = image.0;
        }
        let index = unsafe { GetMenuItemCount(Some(menu)) };
        unsafe { InsertMenuItemW(menu, index as u32, true, &item) }
            .map_err(|error| error.to_string())?;
        self.images.extend(image);
        Ok(())
    }
}

struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        let _ = unsafe { DeleteObject(HGDIOBJ(self.0.0)) };
    }
}

fn rasterize(svg: &str, size: u32, color: u32) -> Option<Vec<u8>> {
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size)?;
    let scale = size as f32 / tree.size().width();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );

    let [red, green, blue, _] = color.to_le_bytes();
    let mut bgra = Vec::with_capacity(pixmap.data().len());
    for pixel in pixmap.pixels() {
        let alpha = pixel.alpha();
        let premultiply = |channel: u8| ((u16::from(channel) * u16::from(alpha) + 127) / 255) as u8;
        bgra.extend([
            premultiply(blue),
            premultiply(green),
            premultiply(red),
            alpha,
        ]);
    }
    Some(bgra)
}

fn bitmap(svg: &str, size: u32, color: u32) -> Option<Bitmap> {
    let pixels = rasterize(svg, size, color)?;
    let size = i32::try_from(size).ok()?;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut output = ptr::null_mut();
    let bitmap = Bitmap(
        unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut output, None, 0) }.ok()?,
    );
    if output.is_null() {
        return None;
    }
    // CreateDIBSection allocated exactly one top-down 32-bit bitmap for these dimensions.
    unsafe { ptr::copy_nonoverlapping(pixels.as_ptr(), output.cast(), pixels.len()) };
    Some(bitmap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use md_icons::outlined::ICON_REFRESH;

    #[test]
    fn native_menu_art_uses_premultiplied_system_tint_and_transparency() {
        let art = rasterize(ICON_REFRESH, 16, 0x0032_64c8).unwrap();
        assert_eq!(art.len(), 16 * 16 * 4);
        assert!(art.chunks_exact(4).any(|pixel| pixel == [0, 0, 0, 0]));
        assert!(
            art.chunks_exact(4)
                .any(|pixel| pixel == [50, 100, 200, 255])
        );
        assert!(rasterize("<bad-svg>", 16, 0).is_none());
    }

    #[test]
    fn native_altove_items_keep_their_command_and_attach_the_bitmap() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreatePopupMenu, GetMenuInfo, GetMenuItemInfoW,
        };

        let mut images = BitmapItems::new(HWND::default());
        let menu = super::super::Popup(unsafe { CreatePopupMenu() }.unwrap());
        BitmapItems::share_check_and_icon_column(menu.0).unwrap();
        images
            .append(menu.0, 42, "再読み込み", ICON_REFRESH)
            .unwrap();
        let mut item = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_ID | MIIM_BITMAP,
            ..Default::default()
        };
        unsafe { GetMenuItemInfoW(menu.0, 0, true, &mut item) }.unwrap();
        assert_eq!(item.wID, 42);
        assert_ne!(item.hbmpItem, HBITMAP::default());
        let mut info = MENUINFO {
            cbSize: size_of::<MENUINFO>() as u32,
            fMask: MIM_STYLE,
            ..Default::default()
        };
        unsafe { GetMenuInfo(menu.0, &mut info) }.unwrap();
        assert_eq!(info.dwStyle, MNS_CHECKORBMP);
    }
}
