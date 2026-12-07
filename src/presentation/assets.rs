use std::fs::File;
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::ptr;

use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
use windows::Storage::StorageFile;
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
use windows::Win32::Foundation::{GENERIC_READ, SIZE};
use windows::Win32::Graphics::Gdi::{DeleteObject, HBITMAP, HGDIOBJ, HPALETTE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmapSource, IWICImagingFactory,
    IWICPalette, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeCustom, WICBitmapUsePremultipliedAlpha, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_REPARSE_POINT,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SIIGBF_ICONONLY, SIIGBF_INCACHEONLY, SIIGBF_RESIZETOFIT,
    SIIGBF_THUMBNAILONLY,
};
use windows::core::{HSTRING, Interface, PCWSTR};

use super::{AssetTarget, IconImage, Preview, namespace};

const MAX_PREVIEW_SIZE: u32 = 1_200;
const MAX_TEXT_BYTES: u64 = 256 * 1024;
const MAX_PDF_RENDER_BYTES: u64 = 16 * 1024 * 1024;
const OFFLINE: u32 = FILE_ATTRIBUTE_OFFLINE.0
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0
    | FILE_ATTRIBUTE_RECALL_ON_OPEN.0;

struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(self.0.0));
        }
    }
}

fn imaging_factory() -> windows::core::Result<IWICImagingFactory> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
}

pub(super) fn icon(target: &AssetTarget, size: u32, thumbnail: bool) -> Result<IconImage, String> {
    #[cfg(feature = "ui-test-visuals")]
    if thumbnail && let AssetTarget::Path(path) = target {
        crate::loading_test::pause_path(path);
    }
    let limit = size.clamp(16, 256);
    let size = SIZE {
        cx: limit.cast_signed(),
        cy: limit.cast_signed(),
    };
    let cache_only = match target {
        AssetTarget::Path(path) => std::fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.file_attributes() & (OFFLINE | FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        }),
        AssetTarget::Shell(_) | AssetTarget::Place(_) => true,
    };
    let render = || -> windows::core::Result<IconImage> {
        let item = namespace::shell_item(target)?.cast::<IShellItemImageFactory>()?;
        let bitmap = Bitmap(unsafe {
            if thumbnail {
                let flags = SIIGBF_THUMBNAILONLY
                    | if cache_only {
                        SIIGBF_INCACHEONLY
                    } else {
                        SIIGBF_RESIZETOFIT
                    };
                item.GetImage(size, flags)
                    .or_else(|_| item.GetImage(size, SIIGBF_ICONONLY))?
            } else {
                item.GetImage(size, SIIGBF_ICONONLY)?
            }
        });
        let factory = imaging_factory()?;
        let image = unsafe {
            factory.CreateBitmapFromHBITMAP(
                bitmap.0,
                HPALETTE::default(),
                WICBitmapUsePremultipliedAlpha,
            )?
        };
        decode_bitmap(&factory, &image, limit)
    };
    render().map_err(|err| err.to_string())
}

fn is_offline(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_attributes() & OFFLINE != 0)
}

pub(super) fn preview(path: &Path, page: u32) -> Result<Preview, String> {
    #[cfg(feature = "ui-test-visuals")]
    crate::loading_test::pause_path(path);

    let attrs = std::fs::symlink_metadata(path)
        .map_err(|err| err.to_string())?
        .file_attributes();
    if attrs & OFFLINE != 0 {
        return Err("ファイルがオフライン".into());
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        // Check a link's target before opening it, so a linked cloud placeholder stays offline.
        let target = std::fs::canonicalize(path).map_err(|err| err.to_string())?;
        if is_offline(&target) {
            return Err("リンク先がオフライン".into());
        }
    }
    let extension = extension(path);
    match extension.as_str() {
        "pdf" => pdf(path, page).map_err(|err| err.to_string()),
        ext if image_extension(ext) => image(path)
            .map(Preview::Image)
            .map_err(|err| err.to_string()),
        "txt" | "log" | "md" | "csv" | "tsv" | "json" | "toml" | "xml" | "yaml" | "yml" | "ini"
        | "rs" | "ps1" | "cmd" | "bat" | "sh" | "html" | "htm" | "css" | "js" | "ts" | "py"
        | "c" | "h" | "cpp" | "hpp" | "sql" => {
            text(path).map(Preview::Text).map_err(|err| err.to_string())
        }
        _ => Err("この形式のプレビューは利用できない".into()),
    }
}

pub(crate) fn is_image_preview(path: &Path) -> bool {
    image_extension(&extension(path))
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn image_extension(extension: &str) -> bool {
    matches!(
        extension,
        "png"
            | "jpg"
            | "jpeg"
            | "jfif"
            | "bmp"
            | "gif"
            | "ico"
            | "tif"
            | "tiff"
            | "webp"
            | "heic"
            | "heif"
            | "avif"
            | "jxr"
    )
}

fn text(path: &Path) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > MAX_TEXT_BYTES as usize;
    bytes.truncate(MAX_TEXT_BYTES as usize);
    let mut decoded = decode_text(&bytes);
    if truncated {
        decoded.push_str("\n…");
    }
    Ok(decoded)
}

fn decode_text(bytes: &[u8]) -> String {
    match bytes {
        [0xff, 0xfe, utf16 @ ..] => String::from_utf16_lossy(
            &utf16
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>(),
        ),
        [0xfe, 0xff, utf16 @ ..] => String::from_utf16_lossy(
            &utf16
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>(),
        ),
        [0xef, 0xbb, 0xbf, utf8 @ ..] => String::from_utf8_lossy(utf8).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn image(path: &Path) -> windows::core::Result<IconImage> {
    let factory = imaging_factory()?;
    let path = namespace::wide_path(path);
    unsafe {
        let decoder = factory.CreateDecoderFromFilename(
            PCWSTR(path.as_ptr()),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        decode_bitmap(&factory, &frame, MAX_PREVIEW_SIZE)
    }
}

fn pdf(path: &Path, page: u32) -> windows::core::Result<Preview> {
    let pdf_path = path.as_os_str().encode_wide().collect::<Vec<_>>();
    let storage = StorageFile::GetFileFromPathAsync(&HSTRING::from_wide(&pdf_path))?.get()?;
    let doc = PdfDocument::LoadFromFileAsync(&storage)?.get()?;
    let pages = doc.PageCount()?;
    let selected = doc.GetPage(page)?;
    let size = selected.Size()?;
    let options = PdfPageRenderOptions::new()?;
    let (width, height) = fit_size(
        size.Width.ceil() as u32,
        size.Height.ceil() as u32,
        MAX_PREVIEW_SIZE,
    );
    options.SetDestinationWidth(width)?;
    options.SetDestinationHeight(height)?;
    let stream = InMemoryRandomAccessStream::new()?;
    selected
        .RenderWithOptionsToStreamAsync(&stream, &options)?
        .get()?;
    let len = stream.Size()?;
    if len == 0 || len > MAX_PDF_RENDER_BYTES {
        return Err(windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "PDF ページの画像サイズが上限外",
        ));
    }
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    let len = reader.LoadAsync(len as u32)?.get()?;
    let mut bytes = vec![0; len as usize];
    reader.ReadBytes(&mut bytes)?;
    let factory = imaging_factory()?;
    let image = unsafe {
        let stream = factory.CreateStream()?;
        stream.InitializeFromMemory(&bytes)?;
        let decoder = factory.CreateDecoderFromStream(
            &stream,
            ptr::null(),
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        decode_bitmap(&factory, &frame, MAX_PREVIEW_SIZE)?
    };
    Ok(Preview::Pdf { image, pages })
}

fn fit_size(width: u32, height: u32, limit: u32) -> (u32, u32) {
    let longest = width.max(height).max(limit);
    let scale = |dimension: u32| {
        ((u64::from(dimension) * u64::from(limit)) / u64::from(longest)).max(1) as u32
    };
    (scale(width), scale(height))
}

fn decode_bitmap(
    factory: &IWICImagingFactory,
    source: &IWICBitmapSource,
    limit: u32,
) -> windows::core::Result<IconImage> {
    unsafe {
        let mut width = 0;
        let mut height = 0;
        source.GetSize(&mut width, &mut height)?;
        let (target_width, target_height) = fit_size(width, height, limit);
        let convert = factory.CreateFormatConverter()?;
        let scaler;
        let source = if (width, height) != (target_width, target_height) {
            scaler = factory.CreateBitmapScaler()?;
            scaler.Initialize(
                source,
                target_width,
                target_height,
                WICBitmapInterpolationModeFant,
            )?;
            &*scaler
        } else {
            source
        };
        convert.Initialize(
            source,
            &GUID_WICPixelFormat32bppBGRA,
            WICBitmapDitherTypeNone,
            None::<&IWICPalette>,
            0.0,
            WICBitmapPaletteTypeCustom,
        )?;
        let stride = target_width * 4;
        let mut bgra = vec![0; (stride * target_height) as usize];
        convert.CopyPixels(ptr::null(), stride, &mut bgra)?;
        Ok(IconImage {
            width: target_width,
            height: target_height,
            bgra,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_text, fit_size};

    #[test]
    fn text_decodes_utf8_and_both_utf16_byte_orders() {
        assert_eq!(decode_text(b"\xef\xbb\xbfhello"), "hello");
        assert_eq!(decode_text(&[0xff, 0xfe, 0x42, 0x30]), "あ");
        assert_eq!(decode_text(&[0xfe, 0xff, 0x30, 0x42]), "あ");
    }

    #[test]
    fn fit_preserves_aspect_ratio_and_nonzero_dimensions() {
        assert_eq!(fit_size(2_400, 600, 1_200), (1_200, 300));
        assert_eq!(fit_size(1, u32::MAX, 1_200), (1, 1_200));
        assert_eq!(fit_size(64, 128, 128), (64, 128));
    }
}
