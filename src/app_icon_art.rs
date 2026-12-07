use md_icons::outlined::{ICON_FOLDER, filled};
use resvg::{tiny_skia, usvg};

const ICON_SIZES: [u32; 8] = [16, 20, 24, 32, 48, 64, 128, 256];
// Both Material folder layers span the middle 800 units of the 960-unit square.
pub(crate) const APP_ICON_SCALE: f32 = 960.0 / 800.0;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Colors {
    pub(crate) fill: u32,
    pub(crate) outline: u32,
}

pub(crate) fn render_png(colors: Colors, size: u32) -> Result<Vec<u8>, String> {
    if !(1..=256).contains(&size) {
        return Err("Icon dimensions must be between 1 and 256 pixels".into());
    }
    if colors.fill > 0xFF_FFFF || colors.outline > 0xFF_FFFF {
        return Err("Icon colors must be RGB values".into());
    }
    let mut icon = tiny_skia::Pixmap::new(size, size)
        .ok_or_else(|| "Cannot allocate the icon bitmap".to_owned())?;
    draw_layer(filled::ICON_FOLDER, colors.fill, &mut icon)?;
    draw_layer(ICON_FOLDER, colors.outline, &mut icon)?;
    icon.encode_png().map_err(|error| error.to_string())
}

fn draw_layer(svg: &str, color: u32, icon: &mut tiny_skia::Pixmap) -> Result<(), String> {
    let svg = svg.replacen("<path ", &format!("<path fill=\"#{color:06X}\" "), 1);
    let tree =
        usvg::Tree::from_str(&svg, &usvg::Options::default()).map_err(|error| error.to_string())?;
    let size = icon.width() as f32;
    let scale = size * APP_ICON_SCALE / tree.size().width();
    let offset = size * (1.0 - APP_ICON_SCALE) / 2.0;
    let transform = tiny_skia::Transform::from_row(scale, 0., 0., scale, offset, offset);
    resvg::render(&tree, transform, &mut icon.as_mut());
    Ok(())
}

pub(crate) fn render_ico(colors: Colors) -> Result<Vec<u8>, String> {
    const DIRECTORY_SIZE: usize = 6 + 16 * ICON_SIZES.len();
    let mut directory = Vec::with_capacity(DIRECTORY_SIZE);
    directory.extend([0, 0, 1, 0]);
    directory.extend((ICON_SIZES.len() as u16).to_le_bytes());

    let mut images = Vec::new();
    for size in ICON_SIZES {
        let png = render_png(colors, size)?;
        // ICO stores 256-pixel dimensions as zero and the offsets are from the file start.
        directory.extend([size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
        directory.extend((png.len() as u32).to_le_bytes());
        directory.extend(((DIRECTORY_SIZE + images.len()) as u32).to_le_bytes());
        images.extend(png);
    }
    directory.extend(images);
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_uses_independent_colors_and_a_transparent_exterior() {
        let colors = Colors {
            fill: 0xFF_FFFF,
            outline: 0,
        };
        let png = render_png(colors, 48).unwrap();
        let image = tiny_skia::Pixmap::decode_png(&png).unwrap();
        assert_eq!((image.width(), image.height()), (48, 48));
        let rgba = |x, y| {
            let color = image.pixel(x, y).unwrap();
            [color.red(), color.green(), color.blue(), color.alpha()]
        };
        assert_eq!(rgba(0, 0), [0, 0, 0, 0]);
        assert_eq!(rgba(24, 24), [255, 255, 255, 255]);
        assert_eq!(rgba(0, 24), [0, 0, 0, 255]);
        assert_eq!(rgba(47, 24), [0, 0, 0, 255]);
        assert!(render_png(colors, 0).is_err());
        assert!(render_png(colors, 257).is_err());
        assert!(
            render_png(
                Colors {
                    fill: 0x100_0000,
                    ..colors
                },
                16
            )
            .is_err()
        );
    }

    #[test]
    fn packaged_icon_matches_the_light_theme_artwork() {
        let colors = Colors {
            fill: 0x12_6E70,
            outline: 0x18_3036,
        };
        let ico = render_ico(colors).unwrap();
        assert_eq!(ico, include_bytes!("../assets/altove.ico"));
        for (index, size) in ICON_SIZES.into_iter().enumerate() {
            let start = 6 + index * 16;
            let entry = &ico[start..start + 16];
            assert_eq!(&entry[..4], &[size as u8, size as u8, 0, 0]);
            let length = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
            let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
            let image = tiny_skia::Pixmap::decode_png(&ico[offset..offset + length]).unwrap();
            assert_eq!((image.width(), image.height()), (size, size));
            assert!(image.pixel(0, size / 2).unwrap().alpha() > 0);
            assert!(image.pixel(size - 1, size / 2).unwrap().alpha() > 0);
            assert_eq!(image.pixel(0, 0).unwrap().alpha(), 0);
            assert_eq!(image.pixel(size - 1, size - 1).unwrap().alpha(), 0);
        }
    }
}
