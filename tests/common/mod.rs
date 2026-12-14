//! Fixtures shared by the integration tests.
#![allow(dead_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use cleanroom::core::sorter::{PhotoSorter, SorterOptions};
use serde_json::Value;

// --------------------------------------------------------------------------- images

/// Synthetic "photographic" image: gradient + blurred shapes, deterministic.
pub fn scene(seed: u64) -> RgbImage {
    scene_with(seed, (1600, 1200), 0)
}

pub fn scene_sized(seed: u64, size: (u32, u32)) -> RgbImage {
    scene_with(seed, size, 0)
}

pub fn scene_with(seed: u64, size: (u32, u32), shift: i32) -> RgbImage {
    let mut rnd = fastrand::Rng::with_seed(seed);
    let (w, h) = (size.0 as i32, size.1 as i32);
    let mut image = RgbImage::new(size.0, size.1);
    for y in 0..h {
        let colour = Rgb([
            (rnd.i32(0..=3) + y * 200 / h).clamp(0, 255) as u8,
            90,
            (160 - y * 100 / h).clamp(0, 255) as u8,
        ]);
        for x in 0..w {
            image.put_pixel(x as u32, y as u32, colour);
        }
    }
    for _ in 0..40 {
        let x = rnd.i32(-100..=w);
        let y = rnd.i32(-100..=h);
        let radius = rnd.i32(20..=220);
        let colour = Rgb([rnd.u8(..), rnd.u8(..), rnd.u8(..)]);
        fill_ellipse(&mut image, x + shift, y, x + radius + shift, y + radius, colour);
    }
    image::imageops::blur(&image, 2.0)
}

fn fill_ellipse(image: &mut RgbImage, x0: i32, y0: i32, x1: i32, y1: i32, colour: Rgb<u8>) {
    let (cx, cy) = ((x0 + x1) as f64 / 2.0, (y0 + y1) as f64 / 2.0);
    let (rx, ry) = (((x1 - x0) as f64 / 2.0).max(0.5), ((y1 - y0) as f64 / 2.0).max(0.5));
    let (w, h) = (image.width() as i32, image.height() as i32);
    for y in y0.max(0)..=y1.min(h - 1) {
        for x in x0.max(0)..=x1.min(w - 1) {
            let (dx, dy) = ((x as f64 - cx) / rx, (y as f64 - cy) / ry);
            if dx * dx + dy * dy <= 1.0 {
                image.put_pixel(x as u32, y as u32, colour);
            }
        }
    }
}

pub fn fill_rect(image: &mut RgbImage, x0: u32, y0: u32, x1: u32, y1: u32, colour: Rgb<u8>) {
    for y in y0..=y1.min(image.height() - 1) {
        for x in x0..=x1.min(image.width() - 1) {
            image.put_pixel(x, y, colour);
        }
    }
}

/// Deterministic 5x7 glyph for a character (no font in the tests).
fn glyph(c: char) -> u64 {
    if c == ' ' {
        return 0;
    }
    let mut v = (c as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    v ^= v >> 29;
    v = v.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    v ^= v >> 32;
    v | 1
}

fn draw_text(image: &mut RgbImage, x: u32, y: u32, text: &str, colour: Rgb<u8>) {
    let scale = 5;
    for (index, c) in text.chars().enumerate() {
        let bits = glyph(c);
        let left = x + index as u32 * 6 * scale;
        for row in 0..7u32 {
            for col in 0..5u32 {
                if bits >> (row * 5 + col) & 1 == 1 {
                    let (px, py) = (left + col * scale, y + row * scale);
                    if px < image.width() {
                        fill_rect(image, px, py, px + scale - 1, py + scale - 1, colour);
                    }
                }
            }
        }
    }
}

/// Fake screenshot: light bubbles and black text.
pub fn capture(text: &str, path: &Path) {
    let mut image = RgbImage::from_pixel(1080, 2400, Rgb([255, 255, 255]));
    for i in 0..12u32 {
        fill_rect(&mut image, 40, 150 + i * 180, 900, 280 + i * 180, Rgb([230, 240, 250]));
        let line = if i % 2 == 1 { text.repeat(2) } else { text.to_string() };
        draw_text(&mut image, 60, 190 + i * 180, &line, Rgb([0, 0, 0]));
    }
    save(&image, path);
}

pub fn resize(image: &RgbImage, w: u32, h: u32) -> RgbImage {
    // PIL Image.resize uses BICUBIC by default.
    image::imageops::resize(image, w, h, image::imageops::FilterType::CatmullRom)
}

/// Saves according to the extension (JPEG quality 75 by default, like Pillow).
pub fn save(image: &RgbImage, path: &Path) {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => save_jpeg(image, path, 75, None),
        "png" => image.save_with_format(path, ImageFormat::Png).unwrap(),
        "bmp" => image.save_with_format(path, ImageFormat::Bmp).unwrap(),
        "tif" | "tiff" => image.save_with_format(path, ImageFormat::Tiff).unwrap(),
        other => panic!("unknown format {other}"),
    }
}

pub fn jpeg_bytes(image: &RgbImage, quality: u8, exif: Option<&Exif>) -> Vec<u8> {
    let mut data = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, quality)
        .encode_image(&DynamicImage::ImageRgb8(image.clone()))
        .unwrap();
    match exif {
        Some(exif) => insert_app1(&data, &exif.to_tiff()),
        None => data,
    }
}

pub fn save_jpeg(image: &RgbImage, path: &Path, quality: u8, exif: Option<&Exif>) {
    fs::write(path, jpeg_bytes(image, quality, exif)).unwrap();
}

fn insert_app1(jpeg: &[u8], tiff: &[u8]) -> Vec<u8> {
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    let mut at = 2;
    if jpeg[2] == 0xFF && jpeg[3] == 0xE0 {
        at = 4 + u16::from_be_bytes([jpeg[4], jpeg[5]]) as usize;
    }
    let mut payload = b"Exif\0\0".to_vec();
    payload.extend_from_slice(tiff);
    let mut out = jpeg[..at].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&jpeg[at..]);
    out
}

// --------------------------------------------------------------------------- EXIF

#[derive(Clone, Debug)]
pub struct Exif {
    pub taken: String,
    pub subsec: Option<String>,
    pub model: String,
    pub gps: Option<(f64, f64)>,
    pub fnumber: Option<(u32, u32)>,
    pub exposure: Option<(u32, u32)>,
    pub iso: Option<u16>,
    pub focal: Option<(u32, u32)>,
}

/// Equivalent of conftest.exif(taken, subsec=None, model="Pixel 7", gps=None).
pub fn exif(taken: &str) -> Exif {
    Exif { taken: taken.into(), subsec: None, model: "Pixel 7".into(), gps: None, fnumber: None, exposure: None,
           iso: None, focal: None }
}

impl Exif {
    pub fn subsec(mut self, subsec: &str) -> Self {
        self.subsec = Some(subsec.into());
        self
    }
    pub fn model(mut self, model: &str) -> Self {
        self.model = model.into();
        self
    }
    pub fn gps(mut self, lat: f64, lon: f64) -> Self {
        self.gps = Some((lat, lon));
        self
    }

    fn to_tiff(&self) -> Vec<u8> {
        let mut ifd0 = vec![(0x010F, Val::Ascii("Google".into())), (0x0110, Val::Ascii(self.model.clone()))];
        let mut sub = Vec::new();
        if let Some(r) = self.exposure {
            sub.push((0x829A, Val::Rational(vec![r])));
        }
        if let Some(r) = self.fnumber {
            sub.push((0x829D, Val::Rational(vec![r])));
        }
        if let Some(iso) = self.iso {
            sub.push((0x8827, Val::Short(iso)));
        }
        sub.push((0x9003, Val::Ascii(self.taken.clone())));
        if let Some(r) = self.focal {
            sub.push((0x920A, Val::Rational(vec![r])));
        }
        if let Some(s) = &self.subsec {
            sub.push((0x9291, Val::Ascii(s.clone())));
        }
        let gps = self.gps.map(|(lat, lon)| {
            vec![
                (1, Val::Ascii(if lat >= 0.0 { "N" } else { "S" }.into())),
                (2, Val::Rational(dms(lat.abs()))),
                (3, Val::Ascii(if lon >= 0.0 { "E" } else { "W" }.into())),
                (4, Val::Rational(dms(lon.abs()))),
            ]
        });
        ifd0.push((0x8769, Val::Long(0)));
        if gps.is_some() {
            ifd0.push((0x8825, Val::Long(0)));
        }
        let exif_offset = 8 + ifd_size(&ifd0);
        let gps_offset = exif_offset + ifd_size(&sub);
        for (tag, value) in ifd0.iter_mut() {
            match *tag {
                0x8769 => *value = Val::Long(exif_offset),
                0x8825 => *value = Val::Long(gps_offset),
                _ => {}
            }
        }
        let mut out = b"II".to_vec();
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        write_ifd(&mut out, &ifd0);
        write_ifd(&mut out, &sub);
        if let Some(gps) = gps {
            write_ifd(&mut out, &gps);
        }
        out
    }
}

fn dms(value: f64) -> Vec<(u32, u32)> {
    let degrees = value.trunc();
    let minutes = ((value - degrees) * 60.0).trunc();
    let seconds = ((value - degrees) * 60.0 - minutes) * 60.0;
    vec![(degrees as u32, 1), (minutes as u32, 1), ((seconds * 100.0).round() as u32, 100)]
}

#[derive(Clone, Debug)]
enum Val {
    Ascii(String),
    Short(u16),
    Long(u32),
    Rational(Vec<(u32, u32)>),
}

impl Val {
    fn data(&self) -> (u16, u32, Vec<u8>) {
        match self {
            Val::Ascii(text) => {
                let mut bytes = text.as_bytes().to_vec();
                bytes.push(0);
                (2, bytes.len() as u32, bytes)
            }
            Val::Short(v) => (3, 1, v.to_le_bytes().to_vec()),
            Val::Long(v) => (4, 1, v.to_le_bytes().to_vec()),
            Val::Rational(items) => {
                let mut bytes = Vec::new();
                for (n, d) in items {
                    bytes.extend_from_slice(&n.to_le_bytes());
                    bytes.extend_from_slice(&d.to_le_bytes());
                }
                (5, items.len() as u32, bytes)
            }
        }
    }
}

fn ifd_size(entries: &[(u16, Val)]) -> u32 {
    let extra: usize = entries.iter().map(|(_, v)| v.data().2.len()).filter(|n| *n > 4).map(|n| n + n % 2).sum();
    (2 + 12 * entries.len() + 4 + extra) as u32
}

fn write_ifd(out: &mut Vec<u8>, entries: &[(u16, Val)]) {
    let start = out.len() as u32;
    let mut data_offset = start + 2 + 12 * entries.len() as u32 + 4;
    let mut data = Vec::new();
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for (tag, value) in entries {
        let (kind, count, mut bytes) = value.data();
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        if bytes.len() <= 4 {
            bytes.resize(4, 0);
            out.extend_from_slice(&bytes);
        } else {
            out.extend_from_slice(&data_offset.to_le_bytes());
            if bytes.len() % 2 == 1 {
                bytes.push(0);
            }
            data_offset += bytes.len() as u32;
            data.extend_from_slice(&bytes);
        }
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&data);
}

// --------------------------------------------------------------------------- library

pub struct Env {
    pub tmp: tempfile::TempDir,
    pub library: PathBuf,
    pub source: PathBuf,
}

impl Env {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let library = tmp.path().join("lib");
        let source = library.join("inbox");
        fs::create_dir_all(&source).unwrap();
        // Like conftest: isolated HOME and log (useful for subprocesses).
        fs::create_dir_all(tmp.path().join("home")).unwrap();
        Env { tmp, library, source }
    }

    pub fn path(&self) -> &Path {
        self.tmp.path()
    }

    pub fn dir(&self, name: &str) -> PathBuf {
        let folder = self.tmp.path().join(name);
        fs::create_dir_all(&folder).unwrap();
        folder
    }
}

#[derive(Clone, Default)]
pub struct Run {
    pub sensitivity: Option<&'static str>,
    pub delete_sources: bool,
    pub permanent: bool,
    pub delete_zips: bool,
}

pub fn sorter(library: &Path) -> PhotoSorter {
    PhotoSorter::open(library).unwrap()
}

pub fn try_run_with(library: &Path, source: &Path, options: Run) -> anyhow::Result<Value> {
    let mut sorter = PhotoSorter::with_options(library, SorterOptions {
        sensitivity: options.sensitivity.unwrap_or("normal").into(),
        ..SorterOptions::default()
    })?;
    sorter.process(source, options.delete_sources, options.permanent, options.delete_zips, false)
}

pub fn run_with(library: &Path, source: &Path, options: Run) -> Value {
    try_run_with(library, source, options).unwrap()
}

pub fn run(library: &Path, source: &Path) -> Value {
    run_with(library, source, Run::default())
}

pub fn sensitivity(value: &'static str) -> Run {
    Run { sensitivity: Some(value), ..Run::default() }
}

/// Files (recursively) relative to folder, as sorted POSIX paths.
pub fn files(folder: &Path) -> Vec<String> {
    let mut result = Vec::new();
    fn walk(root: &Path, folder: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(folder) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.is_file() {
                let rel = path.strip_prefix(root).unwrap();
                out.push(rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>().join("/"));
            }
        }
    }
    walk(folder, folder, &mut result);
    result.sort();
    result
}

pub fn copy(from: &Path, to: &Path) {
    fs::copy(from, to).unwrap();
}

pub fn write(path: &Path, data: impl AsRef<[u8]>) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = fs::File::create(path).unwrap();
    file.write_all(data.as_ref()).unwrap();
}

pub fn mkdir(path: &Path) {
    fs::create_dir_all(path).unwrap();
}

// --------------------------------------------------------------------------- archives

/// ZIP whose first entry is flagged "encrypted" (like test_sorter._encrypted_zip).
pub fn encrypted_zip(path: &Path, inner: &Path) {
    {
        let file = fs::File::create(path).unwrap();
        let mut package = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        package.start_file("2026-01-11 20-40-09.mp4", options).unwrap();
        package.write_all(&[b'x'; 1000]).unwrap();
        package.start_file("D_in_zip.jpg", options).unwrap();
        package.write_all(&fs::read(inner).unwrap()).unwrap();
        package.finish().unwrap();
    }
    let mut data = fs::read(path).unwrap();
    let local = find(&data, b"PK\x03\x04").unwrap();
    data[local + 6] |= 1;
    let central = find(&data, b"PK\x01\x02").unwrap();
    data[central + 8] |= 1;
    fs::write(path, data).unwrap();
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Unencrypted ZIP: entries = [(name in the archive, content)].
pub fn plain_zip(path: &Path, entries: &[(&str, Vec<u8>)]) {
    let file = fs::File::create(path).unwrap();
    let mut package = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in entries {
        package.start_file(*name, options).unwrap();
        package.write_all(data).unwrap();
    }
    package.finish().unwrap();
}

/// AES-256 encrypted ZIP (WinZip AES, like pyzipper.WZ_AES).
pub fn aes_zip(path: &Path, name: &str, data: &[u8], password: &str) {
    let file = fs::File::create(path).unwrap();
    let mut package = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .with_aes_encryption(zip::AesMode::Aes256, password);
    package.start_file(name, options).unwrap();
    package.write_all(data).unwrap();
    package.finish().unwrap();
}

pub fn ffmpeg() -> bool {
    cleanroom::core::util::which("ffmpeg").is_some()
}

// --------------------------------------------------------------------------- command line

/// Runs the real binary (isolated log and HOME, as in conftest) and returns its standard output.
pub fn binary(env: &Env, args: &[&str]) -> String {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cleanroom"))
        .args(args)
        .env("XDG_STATE_HOME", env.path().join("state"))
        .env("LOCALAPPDATA", env.path().join("state"))
        .env("HOME", env.path().join("home"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    stdout
}

/// Equivalent of cleanroom.cli.main(argv): returns the result dictionary.
pub fn main(args: &[&str]) -> Value {
    let mut argv = vec!["cleanroom".to_string()];
    argv.extend(args.iter().map(|a| a.to_string()));
    cleanroom::cli::run(argv).unwrap()
}

