//! Background decoding of PNG, ICO and SVG icons into GPUI images.

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use gpui::{DevicePixels, RenderImage, SvgRenderer, SvgSize};
use image::imageops::FilterType;
use image::{Frame, RgbaImage};

use super::resolve::{FileKind, MAX_ICON_FILE_BYTES, read_file_capped};

pub(crate) const MAX_RENDER_PX: u32 = 512;
pub(crate) const MAX_IMAGE_DIM: u32 = 2048;
pub(crate) const MAX_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_RGBA_DIM: u32 = 2048;
pub(crate) const MAX_RGBA_BYTES: usize = 16 * 1024 * 1024;
/// Light foreground used for symbolic icons on the dark bar.
pub(crate) const SYMBOLIC_RGB: [u8; 3] = [0xe6, 0xe9, 0xef];

fn fit_down(width: u32, height: u32, target: u32) -> (u32, u32) {
    let target = target.clamp(1, MAX_RENDER_PX);
    if width == 0 || height == 0 {
        return (0, 0);
    }
    if width.max(height) <= target {
        return (width, height);
    }
    if width >= height {
        let scaled = ((u64::from(height) * u64::from(target) + u64::from(width) / 2)
            / u64::from(width)) as u32;
        (target, scaled.max(1))
    } else {
        let scaled = ((u64::from(width) * u64::from(target) + u64::from(height) / 2)
            / u64::from(height)) as u32;
        (scaled.max(1), target)
    }
}

/// GPUI stores images as straight BGRA bytes. `image::Frame` wraps the raw
/// buffer, so reinterpreting the BGRA byte order as an `RgbaImage` matches what
/// GPUI's own decoders hand to `RenderImage`.
fn render_image_from_rgba(rgba: RgbaImage) -> Result<Arc<RenderImage>, ()> {
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return Err(());
    }
    let mut bytes = rgba.into_raw();
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let buffer = RgbaImage::from_raw(width, height, bytes).ok_or(())?;
    Ok(Arc::new(RenderImage::new(vec![Frame::new(buffer)])))
}

fn tint_render_image(image: &Arc<RenderImage>) -> Result<Arc<RenderImage>, ()> {
    let size = image.size(0);
    let width = size.width.0;
    let height = size.height.0;
    if width <= 0 || height <= 0 {
        return Err(());
    }
    let width = width as u32;
    let height = height as u32;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(())?;
    let source = image.as_bytes(0).ok_or(())?;
    if source.len() < expected {
        return Err(());
    }
    let mut bytes = Vec::with_capacity(expected);
    // GPUI bytes are BGRA. Preserve the alpha mask and replace the color.
    for pixel in source[..expected].as_chunks::<4>().0 {
        bytes.extend_from_slice(&[SYMBOLIC_RGB[2], SYMBOLIC_RGB[1], SYMBOLIC_RGB[0], pixel[3]]);
    }
    let buffer = RgbaImage::from_raw(width, height, bytes).ok_or(())?;
    Ok(Arc::new(RenderImage::new(vec![Frame::new(buffer)])))
}

fn tint_rgba(rgba: &mut RgbaImage) {
    for pixel in rgba.pixels_mut() {
        pixel.0 = [
            SYMBOLIC_RGB[0],
            SYMBOLIC_RGB[1],
            SYMBOLIC_RGB[2],
            pixel.0[3],
        ];
    }
}

fn decode_raster(
    bytes: &[u8],
    format: image::ImageFormat,
    target_px: u32,
    symbolic: bool,
) -> Result<Arc<RenderImage>, ()> {
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|_| ())?.into_rgba8();
    let (width, height) = decoded.dimensions();
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIM
        || height > MAX_IMAGE_DIM
        || (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .is_none_or(|size| size as u64 > MAX_DECODE_ALLOC)
    {
        return Err(());
    }
    let (new_width, new_height) = fit_down(width, height, target_px);
    let mut resized = if (new_width, new_height) != (width, height) {
        image::imageops::resize(&decoded, new_width, new_height, FilterType::Triangle)
    } else {
        decoded
    };
    if symbolic {
        tint_rgba(&mut resized);
    }
    render_image_from_rgba(resized)
}

fn sniff_kind(bytes: &[u8]) -> Option<FileKind> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some(FileKind::Png);
    }
    if bytes.starts_with(&[0, 0, 1, 0]) {
        return Some(FileKind::Ico);
    }
    let trimmed = bytes
        .strip_prefix(&[0xef, 0xbb, 0xbf])
        .unwrap_or(bytes)
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .collect::<Vec<_>>();
    if trimmed.starts_with(b"<svg")
        || trimmed.starts_with(b"<?xml")
        || trimmed.windows(4).take(256).any(|window| window == b"<svg")
    {
        return Some(FileKind::Svg);
    }
    None
}

pub(crate) fn decode_file(
    path: &Path,
    kind: FileKind,
    target_px: u32,
    symbolic: bool,
    svg: &SvgRenderer,
) -> Result<Arc<RenderImage>, ()> {
    let bytes = read_file_capped(path, MAX_ICON_FILE_BYTES).map_err(|_| ())?;
    if bytes.is_empty() {
        return Err(());
    }
    let kind = match kind {
        FileKind::Auto => sniff_kind(&bytes).ok_or(())?,
        other => other,
    };
    let target_px = target_px.clamp(1, MAX_RENDER_PX);
    match kind {
        FileKind::Svg => {
            let parsed = svg.parse_svg(&bytes).map_err(|_| ())?;
            let requested = gpui::size(
                DevicePixels(target_px as i32),
                DevicePixels(target_px as i32),
            );
            let rendered = svg
                .render_parsed(&parsed, SvgSize::Size(requested))
                .map_err(|_| ())?;
            let size = rendered.size(0);
            if size.width.0 <= 0
                || size.height.0 <= 0
                || size.width.0 > MAX_IMAGE_DIM as i32
                || size.height.0 > MAX_IMAGE_DIM as i32
            {
                return Err(());
            }
            if symbolic {
                tint_render_image(&rendered)
            } else {
                Ok(rendered)
            }
        }
        FileKind::Png => decode_raster(&bytes, image::ImageFormat::Png, target_px, symbolic),
        FileKind::Ico => decode_raster(&bytes, image::ImageFormat::Ico, target_px, symbolic),
        FileKind::Auto => Err(()),
    }
}

pub(crate) fn decode_rgba(
    width: u32,
    height: u32,
    pixels: &[u8],
    target_px: u32,
) -> Result<Arc<RenderImage>, ()> {
    if width == 0 || height == 0 || width > MAX_RGBA_DIM || height > MAX_RGBA_DIM {
        return Err(());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(())?;
    if expected != pixels.len() || expected > MAX_RGBA_BYTES {
        return Err(());
    }
    let rgba = RgbaImage::from_raw(width, height, pixels.to_vec()).ok_or(())?;
    let (new_width, new_height) = fit_down(width, height, target_px);
    let rgba = if (new_width, new_height) != (width, height) {
        image::imageops::resize(&rgba, new_width, new_height, FilterType::Triangle)
    } else {
        rgba
    };
    render_image_from_rgba(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icons::resolve::{FileKind, MAX_ICON_FILE_BYTES};
    use std::io::Write;

    fn svg_renderer() -> SvgRenderer {
        SvgRenderer::new(Arc::new(()))
    }

    fn encode_png(rgba: &RgbaImage) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut cursor = Cursor::new(&mut bytes);
        image::DynamicImage::ImageRgba8(rgba.clone())
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[test]
    fn decodes_png_to_bgra_and_downscales_preserving_aspect() {
        let mut image = RgbaImage::new(64, 32);
        for pixel in image.pixels_mut() {
            pixel.0 = [255, 0, 10, 200];
        }
        let png = encode_png(&image);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("icon.png");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&png)
            .unwrap();
        let decoded = decode_file(&path, FileKind::Png, 16, false, &svg_renderer()).unwrap();
        let size = decoded.size(0);
        assert_eq!((size.width.0, size.height.0), (16, 8));
        let bytes = decoded.as_bytes(0).unwrap();
        assert_eq!(&bytes[..4], &[10, 0, 255, 200]);
    }

    #[test]
    fn symbolic_png_is_tinted_light_preserving_alpha() {
        let mut image = RgbaImage::new(8, 8);
        for (index, pixel) in image.pixels_mut().enumerate() {
            pixel.0 = if index == 0 {
                [46, 52, 54, 128]
            } else {
                [46, 52, 54, 255]
            };
        }
        let png = encode_png(&image);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("icon.png");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&png)
            .unwrap();
        let decoded = decode_file(&path, FileKind::Png, 8, true, &svg_renderer()).unwrap();
        let bytes = decoded.as_bytes(0).unwrap();
        assert_eq!(
            &bytes[..4],
            &[SYMBOLIC_RGB[2], SYMBOLIC_RGB[1], SYMBOLIC_RGB[0], 128]
        );
        assert_eq!(
            &bytes[4..8],
            &[SYMBOLIC_RGB[2], SYMBOLIC_RGB[1], SYMBOLIC_RGB[0], 255]
        );
    }

    #[test]
    fn decodes_svg_at_target_size_and_tints_symbolic_dark_paths() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><rect width="16" height="16" fill="#2e3436"/></svg>"##;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("icon.svg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(svg)
            .unwrap();
        let decoded = decode_file(&path, FileKind::Svg, 32, false, &svg_renderer()).unwrap();
        let size = decoded.size(0);
        assert_eq!((size.width.0, size.height.0), (32, 32));
        let bytes = decoded.as_bytes(0).unwrap();
        assert_eq!(bytes[3], 255);
        assert!(bytes[0] < 80 && bytes[1] < 80 && bytes[2] < 80);
        let tinted = decode_file(&path, FileKind::Svg, 32, true, &svg_renderer()).unwrap();
        let bytes = tinted.as_bytes(0).unwrap();
        assert_eq!(
            &bytes[..4],
            &[SYMBOLIC_RGB[2], SYMBOLIC_RGB[1], SYMBOLIC_RGB[0], 255]
        );
    }

    #[test]
    fn symbolic_svg_with_current_color_is_legible() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path fill="currentColor" d="M2 2h12v12H2z"/></svg>"##;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("symbol.svg");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(svg)
            .unwrap();
        let tinted = decode_file(&path, FileKind::Svg, 16, true, &svg_renderer()).unwrap();
        let bytes = tinted.as_bytes(0).unwrap();
        let center = (8 * 16 + 8) * 4;
        assert_eq!(
            &bytes[center..center + 4],
            &[SYMBOLIC_RGB[2], SYMBOLIC_RGB[1], SYMBOLIC_RGB[0], 255]
        );
    }

    #[test]
    fn rejects_bad_or_oversized_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("bad.png");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(b"not an image")
            .unwrap();
        assert!(decode_file(&path, FileKind::Png, 16, false, &svg_renderer()).is_err());
        assert!(decode_file(&path, FileKind::Auto, 16, false, &svg_renderer()).is_err());
        let big = temp.path().join("big.svg");
        let mut file = std::fs::File::create(&big).unwrap();
        file.write_all(&vec![b' '; MAX_ICON_FILE_BYTES as usize + 1])
            .unwrap();
        drop(file);
        assert!(decode_file(&big, FileKind::Svg, 16, false, &svg_renderer()).is_err());
    }

    #[test]
    fn decodes_rgba_tray_pixels_and_validates_shape() {
        let pixels: Vec<u8> = std::iter::repeat_n([1u8, 2, 3, 4], 32 * 16)
            .flatten()
            .collect();
        let image = decode_rgba(32, 16, &pixels, 16).unwrap();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (16, 8));
        let bytes = image.as_bytes(0).unwrap();
        assert_eq!(&bytes[..4], &[3, 2, 1, 4]);

        assert!(decode_rgba(0, 1, &[], 16).is_err());
        assert!(decode_rgba(2, 2, &[0; 15], 16).is_err());
        assert!(decode_rgba(u32::MAX, 1, &[], 16).is_err());
        assert!(decode_rgba(MAX_RGBA_DIM + 1, 1, &[], 16).is_err());
        let too_big_len = (MAX_RGBA_DIM as usize + 1).saturating_mul(4);
        assert!(decode_rgba(MAX_RGBA_DIM + 1, 1, &vec![0; too_big_len], 16).is_err());
    }

    #[test]
    fn rgba_small_icon_is_kept_without_upscaling() {
        let pixels = [9u8, 8, 7, 6].repeat(4);
        let image = decode_rgba(2, 2, &pixels, 32).unwrap();
        let size = image.size(0);
        assert_eq!((size.width.0, size.height.0), (2, 2));
        assert_eq!(&image.as_bytes(0).unwrap()[..4], &[7, 8, 9, 6]);
    }
}
