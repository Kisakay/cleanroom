//! Image decoding, EXIF, orientation, grayscale and downscaling.

use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};
use image::{DynamicImage, GrayImage, ImageReader, RgbImage};

use super::util::{self, suffix_lower};

/// Panoramas often exceed the default limits: accept up to 600 MP.
pub const MAX_PIXELS: u64 = 600_000_000;

pub const HEIF_EXTENSIONS: &[&str] = &[".heic", ".heif", ".avif"];

// --------------------------------------------------------------------------- EXIF

#[derive(Clone, Debug, Default)]
pub struct ExifData {
    pub orientation: Option<u32>,
    pub make: Option<String>,
    pub model: Option<String>,
    pub datetime_original: Option<String>,
    pub datetime_digitized: Option<String>,
    pub datetime: Option<String>,
    pub subsec_original: Option<String>,
    pub subsec_digitized: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub lens: Option<String>,
    pub fnumber: Option<f64>,
    pub exposure: Option<f64>,
    pub iso: Option<u32>,
    pub focal: Option<f64>,
    pub focal35: Option<u32>,
    pub flash: Option<u32>,
    pub software: Option<String>,
    pub pixel_width: Option<u32>,
    pub pixel_height: Option<u32>,
}

fn ascii(exif: &exif::Exif, tag: exif::Tag) -> Option<String> {
    let field = exif.get_field(tag, exif::In::PRIMARY)?;
    let text = match &field.value {
        exif::Value::Ascii(parts) => parts
            .iter()
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect::<Vec<_>>()
            .join(" "),
        other => other.display_as(tag).to_string(),
    };
    let text = text.trim().trim_matches('\0').trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn uint(exif: &exif::Exif, tag: exif::Tag) -> Option<u32> {
    exif.get_field(tag, exif::In::PRIMARY)?.value.get_uint(0)
}

fn rational(exif: &exif::Exif, tag: exif::Tag) -> Option<f64> {
    match &exif.get_field(tag, exif::In::PRIMARY)?.value {
        exif::Value::Rational(values) => values.first().map(|v| v.to_f64()),
        exif::Value::SRational(values) => values.first().map(|v| v.to_f64()),
        other => other.get_uint(0).map(f64::from),
    }
}

fn gps_degrees(exif: &exif::Exif, tag: exif::Tag) -> Option<f64> {
    match &exif.get_field(tag, exif::In::PRIMARY)?.value {
        exif::Value::Rational(values) if values.len() >= 3 => {
            let parts: Vec<f64> = values.iter().take(3).map(|v| v.to_f64()).collect();
            if parts.iter().any(|v| !v.is_finite()) {
                return None;
            }
            Some(parts[0] + parts[1] / 60.0 + parts[2] / 3600.0)
        }
        _ => None,
    }
}

fn gps(exif: &exif::Exif) -> (Option<f64>, Option<f64>) {
    let (Some(mut lat), Some(mut lon)) =
        (gps_degrees(exif, exif::Tag::GPSLatitude), gps_degrees(exif, exif::Tag::GPSLongitude))
    else {
        return (None, None);
    };
    if ascii(exif, exif::Tag::GPSLatitudeRef).is_some_and(|r| r.to_uppercase().starts_with('S')) {
        lat = -lat;
    }
    if ascii(exif, exif::Tag::GPSLongitudeRef).is_some_and(|r| r.to_uppercase().starts_with('W')) {
        lon = -lon;
    }
    if lat.abs() > 90.0 || lon.abs() > 180.0 || (lat == 0.0 && lon == 0.0) {
        return (None, None);
    }
    let round = |v: f64| (v * 1e6).round() / 1e6;
    (Some(round(lat)), Some(round(lon)))
}

pub fn read_exif(path: &Path) -> Option<ExifData> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;
    let (lat, lon) = gps(&exif);
    Some(ExifData {
        orientation: uint(&exif, exif::Tag::Orientation),
        make: ascii(&exif, exif::Tag::Make),
        model: ascii(&exif, exif::Tag::Model),
        datetime_original: ascii(&exif, exif::Tag::DateTimeOriginal),
        datetime_digitized: ascii(&exif, exif::Tag::DateTimeDigitized),
        datetime: ascii(&exif, exif::Tag::DateTime),
        subsec_original: ascii(&exif, exif::Tag::SubSecTimeOriginal),
        subsec_digitized: ascii(&exif, exif::Tag::SubSecTimeDigitized),
        lat,
        lon,
        lens: ascii(&exif, exif::Tag::LensModel),
        fnumber: rational(&exif, exif::Tag::FNumber),
        exposure: rational(&exif, exif::Tag::ExposureTime),
        iso: uint(&exif, exif::Tag::PhotographicSensitivity),
        focal: rational(&exif, exif::Tag::FocalLength),
        focal35: uint(&exif, exif::Tag::FocalLengthIn35mmFilm),
        flash: uint(&exif, exif::Tag::Flash),
        software: ascii(&exif, exif::Tag::Software),
        pixel_width: uint(&exif, exif::Tag::PixelXDimension),
        pixel_height: uint(&exif, exif::Tag::PixelYDimension),
    })
}

impl ExifData {
    /// "apple iphone 12": make and model, in lowercase.
    pub fn camera(&self) -> Option<String> {
        let parts: Vec<&str> = [self.make.as_deref(), self.model.as_deref()]
            .into_iter()
            .flatten()
            .map(|p| p.trim().trim_matches('\0'))
            .filter(|p| !p.is_empty())
            .collect();
        let value = parts.join(" ").to_lowercase();
        (!value.is_empty()).then_some(value)
    }
}

// --------------------------------------------------------------------------- orientation

pub fn apply_orientation(image: DynamicImage, orientation: Option<u32>) -> DynamicImage {
    match orientation {
        Some(2) => image.fliph(),
        Some(3) => image.rotate180(),
        Some(4) => image.flipv(),
        Some(5) => image.rotate90().fliph(),
        Some(6) => image.rotate90(),
        Some(7) => image.rotate270().fliph(),
        Some(8) => image.rotate270(),
        _ => image,
    }
}

pub fn orient_gray(image: GrayImage, orientation: Option<u32>) -> GrayImage {
    match apply_orientation(DynamicImage::ImageLuma8(image), orientation) {
        DynamicImage::ImageLuma8(gray) => gray,
        other => other.to_luma8(),
    }
}

pub fn swaps_dimensions(orientation: Option<u32>) -> bool {
    matches!(orientation, Some(5..=8))
}

// --------------------------------------------------------------------------- decoding

fn is_jpeg(path: &Path) -> bool {
    let mut header = [0u8; 3];
    File::open(path).and_then(|mut f| f.read_exact(&mut header)).is_ok() && header == [0xFF, 0xD8, 0xFF]
}

/// JPEG decoded directly at reduced size (1/2, 1/4, 1/8), like Pillow's Image.draft.
fn decode_jpeg_scaled(path: &Path, want: (u16, u16)) -> Result<DynamicImage> {
    let file = File::open(path)?;
    let mut decoder = jpeg_decoder::Decoder::new(BufReader::new(file));
    decoder.read_info()?;
    let info = decoder.info().ok_or_else(|| anyhow!("unreadable JPEG"))?;
    if u64::from(info.width) * u64::from(info.height) > MAX_PIXELS {
        return Err(anyhow!("image too large"));
    }
    let (width, height) = decoder.scale(want.0.max(1), want.1.max(1))?;
    let pixels = decoder.decode()?;
    let info = decoder.info().ok_or_else(|| anyhow!("unreadable JPEG"))?;
    let (w, h) = (u32::from(width), u32::from(height));
    let image = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => {
            DynamicImage::ImageLuma8(GrayImage::from_raw(w, h, pixels).ok_or_else(|| anyhow!("truncated JPEG"))?)
        }
        jpeg_decoder::PixelFormat::L16 => {
            let gray: Vec<u8> = pixels.as_chunks::<2>().0.iter().map(|c| c[0]).collect();
            DynamicImage::ImageLuma8(GrayImage::from_raw(w, h, gray).ok_or_else(|| anyhow!("truncated JPEG"))?)
        }
        jpeg_decoder::PixelFormat::RGB24 => {
            DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, pixels).ok_or_else(|| anyhow!("truncated JPEG"))?)
        }
        jpeg_decoder::PixelFormat::CMYK32 => {
            // Adobe stores CMYK inverted: approximate conversion, good enough for fingerprints.
            let rgb: Vec<u8> = pixels
                .as_chunks::<4>().0.iter()
                .flat_map(|p| {
                    let k = u32::from(p[3]);
                    [p[0], p[1], p[2]].map(|c| ((u32::from(c) * k) / 255) as u8)
                })
                .collect();
            DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, rgb).ok_or_else(|| anyhow!("truncated JPEG"))?)
        }
    };
    Ok(image)
}

fn decode_generic(path: &Path) -> Result<DynamicImage> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_PIXELS * 8);
    reader.limits(limits);
    Ok(reader.decode()?)
}

#[cfg(feature = "heif")]
fn decode_heif(path: &Path) -> Result<DynamicImage> {
    use libheif_rs::{ColorSpace, HeifContext, LibHeif, RgbChroma};
    let lib = LibHeif::new();
    let context = HeifContext::read_from_file(&path.to_string_lossy())?;
    let handle = context.primary_image_handle()?;
    // libheif already applies the rotation (irot/imir): the EXIF one must not be applied a second time.
    let decoded = lib.decode(&handle, ColorSpace::Rgb(RgbChroma::Rgb), None)?;
    let plane = decoded.planes().interleaved.ok_or_else(|| anyhow!("HEIF without an RGB plane"))?;
    let (width, height) = (plane.width, plane.height);
    let mut data = Vec::with_capacity((width * height * 3) as usize);
    for row in 0..height as usize {
        let start = row * plane.stride;
        data.extend_from_slice(&plane.data[start..start + width as usize * 3]);
    }
    Ok(DynamicImage::ImageRgb8(RgbImage::from_raw(width, height, data).ok_or_else(|| anyhow!("truncated HEIF"))?))
}

/// HEIC/HEIF/AVIF without libheif: ffmpeg converts the primary image to a temporary PNG.
fn decode_with_ffmpeg(path: &Path) -> Result<DynamicImage> {
    let ffmpeg = util::which("ffmpeg").ok_or_else(|| anyhow!("cannot read HEIC (ffmpeg missing)"))?;
    let temporary = tempfile::Builder::new().prefix("cleanroom-").suffix(".png").tempfile()?;
    let output = temporary.path().to_path_buf();
    let status = util::command(&ffmpeg)
        .args(["-nostdin", "-loglevel", "error", "-threads", "1", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-y"])
        .arg(&output)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(anyhow!("ffmpeg could not read the image"));
    }
    decode_generic(&output)
}

/// HEIF decoders apply the orientation themselves: the EXIF one must not be applied again.
pub fn decoder_orients(path: &Path) -> bool {
    HEIF_EXTENSIONS.contains(&suffix_lower(path).as_str())
}

/// Decodes an image. `want`: minimum size wanted (reduced JPEG decoding when possible).
pub fn decode(path: &Path, want: Option<(u32, u32)>) -> Result<DynamicImage> {
    // A decode reads the file: it counts against the allowed disk throughput.
    util::throttle(std::fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0));
    let extension = suffix_lower(path);
    if HEIF_EXTENSIONS.contains(&extension.as_str()) {
        #[cfg(feature = "heif")]
        if let Ok(image) = decode_heif(path) {
            return Ok(image);
        }
        if let Ok(image) = decode_generic(path) {
            return Ok(image);
        }
        return decode_with_ffmpeg(path).with_context(|| util::file_name(path));
    }
    if let Some((w, h)) = want {
        if is_jpeg(path) {
            if let Ok(image) = decode_jpeg_scaled(path, (w.min(65535) as u16, h.min(65535) as u16)) {
                return Ok(image);
            }
        }
    }
    decode_generic(path)
}

/// Dimensions without decoding the pixels (except HEIF without a readable header).
pub fn dimensions(path: &Path) -> Option<(u32, u32)> {
    if !decoder_orients(path) {
        if let Ok(reader) = ImageReader::open(path).and_then(|r| r.with_guessed_format()) {
            if let Ok(size) = reader.into_dimensions() {
                return Some(size);
            }
        }
    }
    heif_dimensions(path)
}

/// Size of a HEIF/AVIF image: "ispe" box of the primary image (the largest one).
fn heif_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let length = file.seek(std::io::SeekFrom::End(0)).ok()?;
    file.rewind().ok()?;
    let mut data = vec![0u8; length.min(4 * 1024 * 1024) as usize];
    file.read_exact(&mut data).ok()?;
    let mut best: Option<(u32, u32)> = None;
    let mut index = 0;
    while index + 20 <= data.len() {
        if &data[index..index + 4] == b"ispe" {
            let width = u32::from_be_bytes(data[index + 8..index + 12].try_into().ok()?);
            let height = u32::from_be_bytes(data[index + 12..index + 16].try_into().ok()?);
            if best.is_none_or(|(w, h)| u64::from(width) * u64::from(height) > u64::from(w) * u64::from(h)) {
                best = Some((width, height));
            }
        }
        index += 1;
    }
    best.filter(|(w, h)| *w > 0 && *h > 0)
}

// --------------------------------------------------------------------------- grayscale

/// Pillow's "L" conversion (ITU-R 601-2): L = R*299/1000 + G*587/1000 + B*114/1000.
pub fn to_gray(image: &DynamicImage) -> GrayImage {
    match image {
        DynamicImage::ImageLuma8(gray) => gray.clone(),
        DynamicImage::ImageLumaA8(_) | DynamicImage::ImageLuma16(_) | DynamicImage::ImageLumaA16(_) => {
            image.to_luma8()
        }
        _ => {
            let rgb = image.to_rgb8();
            let (w, h) = rgb.dimensions();
            let data = rgb
                .pixels()
                .map(|p| {
                    let [r, g, b] = p.0;
                    ((u32::from(r) * 19595 + u32::from(g) * 38470 + u32::from(b) * 7471 + 0x8000) >> 16) as u8
                })
                .collect();
            GrayImage::from_raw(w, h, data).expect("consistent dimensions")
        }
    }
}

/// Size of an image reduced to fit in (max_w, max_h), never enlarging (Image.thumbnail).
pub fn fit_size(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if width <= max_w && height <= max_h {
        return (width, height);
    }
    let scale = (f64::from(max_w) / f64::from(width)).min(f64::from(max_h) / f64::from(height));
    (((f64::from(width) * scale).round() as u32).max(1), ((f64::from(height) * scale).round() as u32).max(1))
}

/// Area-average downscaling (Image.Resampling.BOX), exact for non-integer ratios.
pub fn box_resize(gray: &GrayImage, new_w: u32, new_h: u32) -> GrayImage {
    let (w, h) = gray.dimensions();
    if (w, h) == (new_w, new_h) {
        return gray.clone();
    }
    let source = gray.as_raw();
    let weights = |from: u32, to: u32| -> Vec<Vec<(usize, f64)>> {
        let scale = f64::from(from) / f64::from(to);
        (0..to)
            .map(|i| {
                let start = f64::from(i) * scale;
                let end = start + scale;
                let mut taps = Vec::new();
                let mut x = start.floor() as u32;
                while f64::from(x) < end && x < from {
                    let left = start.max(f64::from(x));
                    let right = end.min(f64::from(x + 1));
                    if right > left {
                        taps.push((x as usize, (right - left) / scale));
                    }
                    x += 1;
                }
                taps
            })
            .collect()
    };
    let columns = weights(w, new_w);
    let rows = weights(h, new_h);
    // Horizontal pass, then vertical.
    let mut horizontal = vec![0f64; (new_w * h) as usize];
    for y in 0..h as usize {
        let row = &source[y * w as usize..(y + 1) * w as usize];
        for (x, taps) in columns.iter().enumerate() {
            horizontal[y * new_w as usize + x] = taps.iter().map(|(i, weight)| f64::from(row[*i]) * weight).sum();
        }
    }
    let mut data = vec![0u8; (new_w * new_h) as usize];
    for (y, taps) in rows.iter().enumerate() {
        for x in 0..new_w as usize {
            let value: f64 = taps.iter().map(|(i, weight)| horizontal[i * new_w as usize + x] * weight).sum();
            data[y * new_w as usize + x] = value.round().clamp(0.0, 255.0) as u8;
        }
    }
    GrayImage::from_raw(new_w, new_h, data).expect("consistent dimensions")
}

/// In-place reduction like Image.thumbnail(BOX).
pub fn box_thumbnail(gray: &GrayImage, max_w: u32, max_h: u32) -> GrayImage {
    let (w, h) = gray.dimensions();
    let (nw, nh) = fit_size(w, h, max_w, max_h);
    box_resize(gray, nw, nh)
}

/// Reduced (<= max) and oriented grayscale image, decoded at the smallest sufficient size.
pub fn gray_preview(path: &Path, draft: u32, max: u32) -> Result<(GrayImage, Option<u32>)> {
    let exif = read_exif(path);
    let orientation = if decoder_orients(path) { None } else { exif.as_ref().and_then(|e| e.orientation) };
    let gray = {
        let _slot = util::DECODE_SLOTS.acquire();
        let image = decode(path, Some((draft, draft)))?;
        box_thumbnail(&to_gray(&image), max, max)
    };
    Ok((orient_gray(gray, orientation), orientation))
}

/// Long side, in pixels, a picture is reduced to before being blown up again by [`obscure`].
pub const OBSCURE_PIXELS: u32 = 14;

/// A picture made unrecognisable (sensitive photos): reduced to [`OBSCURE_PIXELS`] on its long side, then enlarged
/// back to its size with smooth interpolation.
pub fn obscure<I>(picture: &I) -> image::ImageBuffer<I::Pixel, Vec<<I::Pixel as image::Pixel>::Subpixel>>
where
    I: image::GenericImageView,
    I::Pixel: 'static,
{
    let (w, h) = picture.dimensions();
    let scale = OBSCURE_PIXELS as f32 / w.max(h).max(1) as f32;
    let tiny = image::imageops::resize(picture, ((w as f32 * scale) as u32).max(1), ((h as f32 * scale) as u32).max(1),
                                       image::imageops::FilterType::Triangle);
    image::imageops::resize(&tiny, w.max(1), h.max(1), image::imageops::FilterType::Triangle)
}

/// Encodes an image as JPEG at a libjpeg-style `quality` (0 to 100).
///
/// On Linux this is jpegli, Google's JPEG encoder from libjxl: measured on real photos with SSIMULACRA2, it gives
/// the look of the `image` crate's encoder with 10 % smaller thumbnails and 17 % smaller 1600 px previews, two to
/// three times faster. Its scale is about 3 points stricter, so `quality` is raised by 3 to keep the same look.
/// Elsewhere, or should jpegli fail, the `image` crate's encoder.
pub fn encode_jpeg(image: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        let jpegli = std::panic::catch_unwind(|| -> std::io::Result<Vec<u8>> {
            let mut compress = jpegli::Compress::new(jpegli::ColorSpace::JCS_RGB);
            compress.set_size(image.width() as usize, image.height() as usize);
            compress.set_quality(f32::from(quality.saturating_add(3).min(100)));
            compress.set_optimize_coding(true);
            let mut started = compress.start_compress(Vec::new())?;
            started.write_scanlines(image.as_raw())?;
            started.finish()
        });
        if let Ok(Ok(data)) = jpegli {
            return Ok(data);
        }
        log::warn!("jpegli could not encode a {}×{} image; using the built-in encoder", image.width(), image.height());
    }
    let mut data = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, quality).encode_image(image)?;
    Ok(data)
}

/// Writes a JPEG atomically (through a temporary file).
pub fn save_jpeg(image: &RgbImage, target: &Path, quality: u8) -> Result<()> {
    let data = encode_jpeg(image, quality)?;
    let temporary: PathBuf = util::with_added_suffix(target, ".tmp");
    std::fs::write(&temporary, data)?;
    util::replace(&temporary, target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obscured_pictures_keep_their_size_and_lose_their_detail() {
        // A fine checkerboard: every detail is two pixels wide.
        let picture = RgbImage::from_fn(400, 300, |x, y| if (x / 2 + y / 2) % 2 == 0 { image::Rgb([255; 3]) } else { image::Rgb([0; 3]) });
        let obscured = obscure(&picture);
        assert_eq!(obscured.dimensions(), picture.dimensions());
        // Neighbouring pixels end up nearly the same grey: nothing of the pattern is left.
        let spread = obscured.pixels().map(|p| p[0]).fold((255u8, 0u8), |(lo, hi), v| (lo.min(v), hi.max(v)));
        assert!(spread.1 - spread.0 < 40, "{spread:?}");
        assert_eq!(obscure(&RgbImage::new(1, 1)).dimensions(), (1, 1));
    }

    #[test]
    fn encoded_jpegs_decode_to_the_same_picture() {
        let picture = RgbImage::from_fn(320, 240, |x, y| image::Rgb([(x * 255 / 320) as u8, (y * 255 / 240) as u8, 128]));
        let data = encode_jpeg(&picture, 82).unwrap();
        assert_eq!(&data[..2], &[0xFF, 0xD8], "a JPEG");
        let back = image::load_from_memory(&data).unwrap().to_rgb8();
        assert_eq!(back.dimensions(), picture.dimensions());
        let error: u64 = picture.as_raw().iter().zip(back.as_raw()).map(|(a, b)| a.abs_diff(*b) as u64).sum();
        assert!(error / (picture.as_raw().len() as u64) < 3, "mean error {}", error / picture.as_raw().len() as u64);
    }

    #[test]
    fn fit() {
        assert_eq!(fit_size(4000, 3000, 256, 256), (256, 192));
        assert_eq!(fit_size(100, 50, 256, 256), (100, 50));
    }

    #[test]
    fn box_average() {
        let gray = GrayImage::from_raw(4, 2, vec![0, 255, 0, 255, 0, 255, 0, 255]).unwrap();
        let small = box_resize(&gray, 2, 1);
        assert_eq!(small.as_raw(), &vec![128, 128]);
    }
}
