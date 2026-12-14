//! Media: extensions, source walking, dates, Google JSON sidecars, fingerprints and visual comparison.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use blake2::digest::{Update, VariableOutput};
use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, TimeZone};
use image::DynamicImage;
use regex::Regex;
use sha2::{Digest, Sha256};

use super::imaging;
use super::util::{self, file_name, norm, suffix_lower, DECODE_SLOTS};
use super::video;

pub const RAW_EXTENSIONS: &[&str] = &[".dng", ".cr2", ".cr3", ".nef", ".arw", ".orf", ".rw2", ".raf"];
pub const IMAGE_ONLY_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".jpe", ".png", ".webp", ".heic", ".heif", ".avif", ".gif", ".bmp", ".tif", ".tiff",
];
pub const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mov", ".m4v", ".avi", ".mkv", ".3gp", ".3g2", ".mts", ".m2ts", ".webm", ".mpeg", ".mpg", ".wmv",
];
pub const QUICKTIME_EXTENSIONS: &[&str] = &[".mp4", ".mov", ".m4v", ".3gp", ".3g2"];
pub const EXCLUDED_DIR_NAMES: &[&str] = &[".cleanroom", ".photoclair", ".git", ".venv", "__pycache__"];
pub const JPEG_EXTENSIONS: &[&str] = &[".jpg", ".jpeg", ".jpe"];

pub const CHUNK: usize = 8 * 1024 * 1024;
pub const FINGERPRINT_VERSION: i64 = 2;
/// Minimum standard deviation (grayscale) for a visual comparison.
pub const MIN_DETAIL: f64 = 6.0;
pub const MAX_CANDIDATES: usize = 60;

pub fn is_video(path: &Path) -> bool {
    VIDEO_EXTENSIONS.contains(&suffix_lower(path).as_str())
}

pub fn is_raw(path: &Path) -> bool {
    RAW_EXTENSIONS.contains(&suffix_lower(path).as_str())
}

pub fn is_image(path: &Path) -> bool {
    let extension = suffix_lower(path);
    IMAGE_ONLY_EXTENSIONS.contains(&extension.as_str()) || RAW_EXTENSIONS.contains(&extension.as_str())
}

pub fn is_media_ext(extension: &str) -> bool {
    IMAGE_ONLY_EXTENSIONS.contains(&extension) || RAW_EXTENSIONS.contains(&extension)
        || VIDEO_EXTENSIONS.contains(&extension)
}

pub fn is_jpeg_ext(path: &Path) -> bool {
    JPEG_EXTENSIONS.contains(&suffix_lower(path).as_str())
}

/// Format of an importable archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    /// .tar.gz / .tgz (Google Takeout exports)
    TarGz,
    Tar,
}

/// Archive format from the file name (.zip, .tgz, .tar.gz, .tar).
pub fn archive_kind(path: &Path) -> Option<ArchiveKind> {
    let name = file_name(path).to_lowercase();
    if name.ends_with(".zip") {
        Some(ArchiveKind::Zip)
    } else if name.ends_with(".tgz") || name.ends_with(".tar.gz") {
        Some(ArchiveKind::TarGz)
    } else if name.ends_with(".tar") {
        Some(ArchiveKind::Tar)
    } else {
        None
    }
}

/// Archive name without its extension ("takeout-1.tar.gz" -> "takeout-1").
pub fn archive_stem(path: &Path) -> String {
    let name = file_name(path);
    let lower = name.to_lowercase();
    for extension in [".tar.gz", ".tgz", ".tar", ".zip"] {
        if lower.ends_with(extension) {
            return name[..name.len() - extension.len()].to_string();
        }
    }
    util::stem(path)
}

/// Set of files accepted by the walk. "Zip" means every importable archive
/// (ZIP, TGZ, TAR.GZ, TAR).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extensions {
    Media,
    MediaAndZip,
    MediaAndJson,
    Zip,
}

impl Extensions {
    pub fn accepts(self, extension: &str) -> bool {
        match self {
            Extensions::Media => is_media_ext(extension),
            Extensions::MediaAndZip => is_media_ext(extension) || extension == ".zip",
            Extensions::MediaAndJson => is_media_ext(extension) || extension == ".json",
            Extensions::Zip => extension == ".zip",
        }
    }

    pub fn accepts_path(self, path: &Path) -> bool {
        let extension = suffix_lower(path);
        match self {
            Extensions::Media | Extensions::MediaAndJson => self.accepts(&extension),
            Extensions::MediaAndZip => is_media_ext(&extension) || archive_kind(path).is_some(),
            Extensions::Zip => archive_kind(path).is_some(),
        }
    }
}

// --------------------------------------------------------------------------- files

pub fn sha256(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    util::advise_sequential(&file);
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        util::throttle(read);
        Digest::update(&mut digest, &buffer[..read]);
    }
    util::drop_cache(&file);
    Ok(hex::encode(digest.finalize()))
}

/// Another Cleanroom library (not the current one, whose folders are in excluded).
fn is_library(folder: &Path, excluded: &HashSet<String>) -> bool {
    if !(crate::core::migrate::control_dir_any(folder).is_some() && folder.join("dedup").is_dir()) {
        return false;
    }
    !excluded.contains(&norm(&folder.join("dedup")))
}

/// Walks root without following symbolic links, skipping excluded folders.
///
/// Also skipped: hidden files and folders (Android trash ".trashed-...", macOS "._...", .thumbnails...) and,
/// in any other Cleanroom library found (a folder holding .cleanroom or the legacy .photoclair, plus dedup),
/// its managed folders dedup and duplicates (or the legacy doubles): otherwise two libraries stored in the
/// same source would import each other endlessly. The personal files it holds are still imported.
/// If root is itself a library, explicitly chosen as a source, only its duplicates folder is skipped.
pub fn iter_media(root: &Path, excluded: &[PathBuf], extensions: Extensions) -> Vec<PathBuf> {
    let excluded: HashSet<String> = excluded.iter().map(|p| norm(p)).collect();
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(folder) = stack.pop() {
        let foreign_library = is_library(&folder, &excluded);
        let Ok(entries) = fs::read_dir(&folder) else { continue };
        let at_root = folder == root;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() || name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if kind.is_dir() {
                // A library not opened since PhotoClair still has doubles.
                let managed: &[&str] = if at_root { &["duplicates", "doubles"] } else { &["duplicates", "doubles", "dedup"] };
                if !EXCLUDED_DIR_NAMES.contains(&name.as_str())
                    && !excluded.contains(&norm(&path))
                    && !(foreign_library && managed.contains(&name.as_str()))
                {
                    stack.push(path);
                }
            } else if kind.is_file() && extensions.accepts_path(&path) {
                found.push(path);
            }
        }
    }
    found
}

pub fn sorted_casefold(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort_by_cached_key(|p| util::fold(&p.to_string_lossy()));
    paths
}

/// State (path, size, date) of a source's media and ZIP files: used by automatic watching.
pub fn source_snapshot(source: &Path, library: Option<&Path>) -> Option<Vec<(String, u64, i64)>> {
    if !source.is_dir() {
        return None;
    }
    let excluded: Vec<PathBuf> = library
        .map(|l| ["dedup", "duplicates", ".cleanroom"].iter().map(|n| l.join(n)).collect())
        .unwrap_or_default();
    let mut entries: Vec<(String, u64, i64)> = iter_media(source, &excluded, Extensions::MediaAndZip)
        .into_iter()
        .filter_map(|path| util::stat(&path).ok().map(|s| (util::path_string(&path), s.size, s.mtime_ns)))
        .collect();
    entries.sort();
    Some(entries)
}

// --------------------------------------------------------------------------- dates

fn current_year() -> i32 {
    Local::now().year()
}

static DATE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d{4})[:\-./](\d{2})[:\-./](\d{2})").unwrap());
static DATETIME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{4})[:\-](\d{2})[:\-](\d{2})[ T](\d{2}):(\d{2}):(\d{2})").unwrap());

pub fn date_value(value: &str) -> Option<String> {
    let captures = DATE_RE.captures(value.trim())?;
    let year: i32 = captures[1].parse().ok()?;
    let month: u32 = captures[2].parse().ok()?;
    let day: u32 = captures[3].parse().ok()?;
    if !(1970..=current_year() + 1).contains(&year) {
        return None;
    }
    NaiveDate::from_ymd_opt(year, month, day).map(|d| d.format("%Y-%m-%d").to_string())
}

/// Normalizes an EXIF date "YYYY:MM:DD HH:MM:SS" to "YYYY-MM-DD HH:MM:SS".
pub fn datetime_value(value: &str) -> Option<String> {
    let captures = DATETIME_RE.captures(value.trim())?;
    let parts: Vec<u32> = (1..=6).filter_map(|i| captures[i].parse().ok()).collect();
    if parts.len() != 6 {
        return None;
    }
    let stamp = NaiveDate::from_ymd_opt(parts[0] as i32, parts[1], parts[2])?.and_hms_opt(parts[3], parts[4], parts[5])?;
    if !(1970..=current_year() + 1).contains(&stamp.year()) {
        return None;
    }
    Some(stamp.format("%Y-%m-%d %H:%M:%S").to_string())
}

static FILENAME_DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"((?:19|20)\d{2})[-_.]?([01]\d)[-_.]?([0-3]\d)").unwrap());
static FILENAME_STAMP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:19|20)\d{12}").unwrap());
static FILENAME_MILLIS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"1[0-9]{12}").unwrap());

/// True if the match [start, end) is not adjacent to other digits ((?<!\d) ... (?!\d)).
fn digit_bounded(text: &str, start: usize, end: usize) -> bool {
    let bytes = text.as_bytes();
    (start == 0 || !bytes[start - 1].is_ascii_digit()) && (end >= bytes.len() || !bytes[end].is_ascii_digit())
}

/// Every bounded match, including those starting in the middle of another one.
fn bounded_matches<'a>(re: &'a Regex, text: &'a str) -> Vec<regex::Captures<'a>> {
    let mut found = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let Some(captures) = re.captures_at(text, start) else { break };
        let whole = captures.get(0).unwrap();
        if digit_bounded(text, whole.start(), whole.end()) {
            start = whole.end().max(whole.start() + 1);
            found.push(captures);
        } else {
            start = whole.start() + 1;
            while start < text.len() && !text.is_char_boundary(start) {
                start += 1;
            }
        }
    }
    found
}

pub fn filename_date(name: &str) -> Option<String> {
    for captures in bounded_matches(&FILENAME_DATE_RE, name) {
        if let Some(value) = date_value(&format!("{}-{}-{}", &captures[1], &captures[2], &captures[3])) {
            return Some(value);
        }
    }
    for captures in bounded_matches(&FILENAME_STAMP_RE, name) {
        if let Ok(stamp) = NaiveDateTime::parse_from_str(&captures[0], "%Y%m%d%H%M%S") {
            return Some(stamp.format("%Y-%m-%d").to_string());
        }
    }
    // Unix timestamp in milliseconds (FB_IMG_1589123456789.jpg, received_...)
    for captures in bounded_matches(&FILENAME_MILLIS_RE, name) {
        let Ok(millis) = captures[0].parse::<i64>() else { continue };
        let Some(value) = Local.timestamp_millis_opt(millis).single() else { continue };
        if (2001..=current_year() + 1).contains(&value.year()) {
            return Some(value.format("%Y-%m-%d").to_string());
        }
    }
    None
}

static YEAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:19|20)\d{2}$").unwrap());
static MONTH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:0[1-9]|1[0-2])$").unwrap());
static YEAR_MONTH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^((?:19|20)\d{2})[-_ ](0[1-9]|1[0-2])$").unwrap());

pub fn folder_month(path: &Path) -> Option<String> {
    let parts: Vec<String> = path.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    for pair in parts.windows(2) {
        if YEAR_RE.is_match(&pair[0]) && MONTH_RE.is_match(&pair[1]) {
            return Some(format!("{}-{}", pair[0], pair[1]));
        }
    }
    for part in &parts {
        if let Some(captures) = YEAR_MONTH_RE.captures(part) {
            return Some(format!("{}-{}", &captures[1], &captures[2]));
        }
    }
    None
}

// --------------------------------------------------------------------------- Google JSON

// Suffix Google Photos adds to edited copies, in several languages.
static EDITED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)-(edited|modifié|modifie|bearbeitet|editado|modificato)$").unwrap());
static COUNTED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.*)(\(\d+\))(\.[^.]*)$").unwrap());

/// Finds Google Takeout JSON files, including their truncated names.
#[derive(Default)]
pub struct SidecarFinder {
    cache: Mutex<HashMap<PathBuf, Arc<HashMap<String, Vec<String>>>>>,
}

const FULL: &str = ".supplemental-metadata";

fn split_ext(name: &str) -> (&str, &str) {
    // os.path.splitext: leading dots do not count.
    let leading = name.len() - name.trim_start_matches('.').len();
    match name[leading..].rfind('.') {
        Some(index) => name.split_at(leading + index),
        None => (name, ""),
    }
}

impl SidecarFinder {
    pub fn new() -> Self {
        Self::default()
    }

    /// JSON files of a folder, indexed by their name without ".json" (read once per folder).
    fn jsons(&self, folder: &Path) -> Arc<HashMap<String, Vec<String>>> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .entry(folder.to_path_buf())
            .or_insert_with(|| {
                let mut index: HashMap<String, Vec<String>> = HashMap::new();
                if let Ok(entries) = fs::read_dir(folder) {
                    for entry in entries.flatten().filter(|e| e.file_type().is_ok_and(|k| k.is_file())) {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.to_lowercase().ends_with(".json") {
                            index.entry(name[..name.len() - 5].to_string()).or_default().push(name);
                        }
                    }
                }
                Arc::new(index)
            })
            .clone()
    }

    /// Rank of the JSON files whose name (without ".json", followed by `suffix`) matches the media `base`:
    /// 0 "IMG.jpg.supplemental-metadata", 1 "IMG.jpg", 2 truncated suffix ("IMG.jpg.supplemental-me"),
    /// 3 name itself truncated by Takeout (40 characters or more), 4 old format "IMG".
    /// Only prefixes of the full name can match: they are looked up one by one in the index instead of
    /// comparing the media with every JSON in the folder (tens of thousands in a Takeout export).
    fn ranks(index: &HashMap<String, Vec<String>>, base: &str, suffix: &str, found: &mut HashMap<String, u8>) {
        let full = format!("{base}{FULL}");
        let mut add = |core: &str, rank: u8| {
            if let Some(names) = index.get(&format!("{core}{suffix}")) {
                for name in names {
                    let current = found.entry(name.clone()).or_insert(rank);
                    *current = (*current).min(rank);
                }
            }
        };
        let ends = full.char_indices().map(|(i, _)| i).skip(1).chain(std::iter::once(full.len()));
        for end in ends {
            let prefix = &full[..end];
            let rank = if end == full.len() {
                0
            } else if prefix == base {
                1
            } else if end > base.len() {
                2
            } else if prefix.chars().count() >= 40 {
                3
            } else {
                continue;
            };
            add(prefix, rank);
        }
        add(split_ext(base).0, 4);
    }

    pub fn find(&self, path: &Path) -> Vec<PathBuf> {
        let name = file_name(path);
        let (stem, suffix) = split_ext(&name);
        let mut bases = vec![name.clone()];
        let edited = EDITED_RE.replace(stem, "").into_owned();
        if edited != stem {
            bases.push(format!("{edited}{suffix}"));
        }
        let Some(parent) = path.parent() else { return Vec::new() };
        let index = self.jsons(parent);
        if index.is_empty() {
            return Vec::new();
        }
        let mut found: HashMap<String, u8> = HashMap::new();
        for base in &bases {
            Self::ranks(&index, base, "", &mut found);
        }
        // IMG(1).jpg <-> IMG.jpg(1).json or IMG.jpg.supplemental-metadata(1).json
        if let Some(counted) = COUNTED_RE.captures(&name) {
            Self::ranks(&index, &format!("{}{}", &counted[1], &counted[3]), &counted[2], &mut found);
        }
        let mut found: Vec<(u8, String)> = found.into_iter().map(|(name, rank)| (rank, name)).collect();
        found.sort();
        found.into_iter().map(|(_, name)| parent.join(name)).collect()
    }

    pub fn google_date(&self, path: &Path) -> Option<String> {
        for sidecar in self.find(path) {
            let Ok(text) = fs::read_to_string(&sidecar) else { continue };
            let Ok(data) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
            let stamp = match &data["photoTakenTime"]["timestamp"] {
                serde_json::Value::String(text) => text.trim().parse::<i64>().ok(),
                serde_json::Value::Number(number) => number.as_i64(),
                _ => None,
            };
            let Some(stamp) = stamp else { continue };
            // Google stores UTC time; EXIF uses local time.
            let Some(local) = Local.timestamp_opt(stamp, 0).single() else { continue };
            if let Some(value) = date_value(&local.format("%Y-%m-%dT%H:%M:%S").to_string()) {
                return Some(value);
            }
        }
        None
    }
}

// --------------------------------------------------------------------------- fingerprints

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    /// image, raw, video, unknown
    pub kind: String,
    pub width: u32,
    pub height: u32,
    /// 64-bit DCT perceptual hash
    pub phash: Option<u64>,
    /// 64-bit gradient hash
    pub dhash: Option<u64>,
    /// grayscale standard deviation (32x32)
    pub detail: f64,
    /// full capture date and time
    pub taken: Option<String>,
    pub subsec: Option<String>,
    pub camera: Option<String>,
    pub duration: Option<f64>,
    /// capture date (YYYY-MM-DD)
    pub date: Option<String>,
    pub modified_date: Option<String>,
    /// digest of the decoded pixels (computed on demand); Some(""): could not be computed
    pub pixel: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
}

impl MediaInfo {
    pub fn unknown() -> Self {
        Self { kind: "unknown".into(), ..Self::default() }
    }

    pub fn of_kind(kind: &str) -> Self {
        Self { kind: kind.into(), ..Self::default() }
    }

    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

static COS: LazyLock<[[f64; 32]; 8]> = LazyLock::new(|| {
    let mut table = [[0f64; 32]; 8];
    for (u, row) in table.iter_mut().enumerate() {
        for (x, value) in row.iter_mut().enumerate() {
            *value = ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 64.0).cos();
        }
    }
    table
});

/// DCT pHash: 8x8 low-frequency coefficients of a 32x32 image, compared with their median.
pub fn phash(data: &[u8]) -> u64 {
    let cos = &*COS;
    let mut rows = [[0f64; 8]; 32];
    for y in 0..32 {
        for u in 0..8 {
            rows[y][u] = (0..32).map(|x| cos[u][x] * f64::from(data[y * 32 + x])).sum();
        }
    }
    let mut coefs = [0f64; 64];
    for v in 0..8 {
        for u in 0..8 {
            coefs[v * 8 + u] = (0..32).map(|y| cos[v][y] * rows[y][u]).sum();
        }
    }
    let mut sorted: Vec<f64> = coefs[1..].to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = sorted[31];
    coefs.iter().enumerate().fold(0u64, |value, (index, coef)| if *coef > median { value | (1 << index) } else { value })
}

/// dHash: horizontal gradient of a 9x8 image.
pub fn dhash(data: &[u8]) -> u64 {
    let mut value = 0u64;
    let mut bit = 0;
    for y in 0..8 {
        let row = &data[y * 9..(y + 1) * 9];
        for x in 0..8 {
            if row[x] > row[x + 1] {
                value |= 1 << bit;
            }
            bit += 1;
        }
    }
    value
}

pub fn hamming(a: Option<u64>, b: Option<u64>) -> u32 {
    match (a, b) {
        (Some(a), Some(b)) => (a ^ b).count_ones(),
        _ => 64,
    }
}

/// Fills phash, dhash and detail from an already oriented grayscale image.
pub fn fingerprint_gray(gray: &image::GrayImage, info: &mut MediaInfo) {
    let small = imaging::box_resize(gray, 32, 32);
    let data = small.as_raw();
    info.phash = Some(phash(data));
    info.dhash = Some(dhash(imaging::box_resize(gray, 9, 8).as_raw()));
    let mean = data.iter().map(|v| f64::from(*v)).sum::<f64>() / data.len() as f64;
    info.detail = (data.iter().map(|v| (f64::from(*v) - mean).powi(2)).sum::<f64>() / data.len() as f64).sqrt();
}

/// Image metadata (EXIF, dimensions) without decoding its pixels; None for the orientation if the image is
/// unreadable (unknown dimensions).
fn image_metadata(path: &Path) -> (MediaInfo, Option<Option<u32>>) {
    let mut info = MediaInfo::of_kind(if is_raw(path) { "raw" } else { "image" });
    let exif = imaging::read_exif(path).unwrap_or_default();
    let orientation = if imaging::decoder_orients(path) { None } else { exif.orientation };
    let Some((mut width, mut height)) = imaging::dimensions(path) else {
        return (info, None);
    };
    if imaging::swaps_dimensions(orientation) {
        std::mem::swap(&mut width, &mut height);
    }
    info.width = width;
    info.height = height;
    info.taken = exif
        .datetime_original
        .as_deref()
        .or(exif.datetime_digitized.as_deref())
        .and_then(datetime_value);
    if let Some(taken) = &info.taken {
        info.date = Some(taken[..10].to_string());
        let subsec = exif.subsec_original.clone().or(exif.subsec_digitized.clone()).unwrap_or_default();
        let subsec = subsec.trim().trim_matches('\0').to_string();
        info.subsec = (!subsec.is_empty()).then_some(subsec);
    }
    info.modified_date = exif.datetime.as_deref().and_then(date_value);
    info.camera = exif.camera();
    info.lat = exif.lat;
    info.lon = exif.lon;
    (info, Some(orientation))
}

pub fn image_info(path: &Path) -> MediaInfo {
    let (mut info, orientation) = image_metadata(path);
    let Some(orientation) = orientation else { return info };
    if info.kind == "raw" {
        return info; // RAW files are only compared byte for byte
    }
    // Reduced JPEG decoding: much faster; shrink first, orient afterwards.
    let gray = {
        let _slot = DECODE_SLOTS.acquire();
        match imaging::decode(path, Some((128, 128))) {
            Ok(image) => imaging::box_thumbnail(&imaging::to_gray(&image), 256, 256),
            Err(_) => return info,
        }
    };
    let gray = imaging::orient_gray(gray, orientation);
    fingerprint_gray(&gray, &mut info);
    if info.phash.is_some() && info.detail < MIN_DETAIL {
        // Nearly flat image: visual comparison is unreliable, so index the exact pixels.
        info.pixel = Some(pixel_digest(path).unwrap_or_default());
    }
    info
}

pub fn media_info(path: &Path) -> MediaInfo {
    if is_video(path) {
        video::video_info(path)
    } else {
        image_info(path)
    }
}

/// Date, camera, location and dimensions only, without a visual fingerprint: no image decoding, no
/// ffmpeg. Enough for the gallery, which does not need to compare photos with each other.
pub fn media_metadata(path: &Path) -> MediaInfo {
    if is_video(path) {
        video::video_metadata(path)
    } else {
        image_metadata(path).0
    }
}

/// Fully decoded and oriented image (exif_transpose).
pub fn decode_oriented(path: &Path) -> anyhow::Result<DynamicImage> {
    let orientation =
        if imaging::decoder_orients(path) { None } else { imaging::read_exif(path).and_then(|e| e.orientation) };
    Ok(imaging::apply_orientation(imaging::decode(path, None)?, orientation))
}

/// Digest of the decoded pixels, independent of format and metadata.
pub fn pixel_digest(path: &Path) -> Option<String> {
    let _slot = DECODE_SLOTS.acquire();
    let frame = decode_oriented(path).ok()?;
    let (width, height) = (frame.width(), frame.height());
    let has_alpha = frame.color().has_alpha();
    let (mode, bytes) = if has_alpha {
        let rgba = frame.to_rgba8();
        if rgba.pixels().all(|p| p.0[3] == 255) {
            ("RGB", DynamicImage::ImageRgba8(rgba).to_rgb8().into_raw())
        } else {
            ("RGBA", rgba.into_raw())
        }
    } else {
        ("RGB", frame.to_rgb8().into_raw())
    };
    let mut digest = blake2::Blake2bVar::new(20).ok()?;
    digest.update(format!("{mode}({width}, {height})").as_bytes());
    digest.update(&bytes);
    let mut out = [0u8; 20];
    digest.finalize_variable(&mut out).ok()?;
    Some(hex::encode(out))
}

fn preview(path: &Path, size: Option<(u32, u32)>) -> anyhow::Result<image::GrayImage> {
    let (gray, _) = imaging::gray_preview(path, 384, 768)?;
    let size = size.unwrap_or_else(|| {
        let scale = 192.0 / f64::from(gray.width().max(gray.height()));
        (
            ((f64::from(gray.width()) * scale).round() as u32).max(1),
            ((f64::from(gray.height()) * scale).round() as u32).max(1),
        )
    });
    Ok(image::imageops::resize(&gray, size.0, size.1, image::imageops::FilterType::Lanczos3))
}

/// Mean difference (0-255) and share of strongly different pixels between two reduced images.
pub fn visual_difference(a: &Path, b: &Path) -> anyhow::Result<(f64, f64)> {
    let first = preview(a, None)?;
    let second = preview(b, Some(first.dimensions()))?;
    let mut histogram = [0u64; 256];
    for (x, y) in first.as_raw().iter().zip(second.as_raw()) {
        histogram[x.abs_diff(*y) as usize] += 1;
    }
    let total = histogram.iter().sum::<u64>().max(1) as f64;
    let mean = histogram.iter().enumerate().map(|(level, count)| level as f64 * *count as f64).sum::<f64>() / total;
    let strong = histogram[40..].iter().sum::<u64>() as f64 / total;
    Ok((mean, strong))
}

pub const SOURCE_METADATA: &str = "Media metadata";

pub fn capture_date(path: &Path, info: &MediaInfo, sidecars: &SidecarFinder) -> (Option<String>, String) {
    if let Some(date) = &info.date {
        return (Some(date.clone()), SOURCE_METADATA.into());
    }
    if let Some(google) = sidecars.google_date(path) {
        return (Some(google), "Google Photos".into());
    }
    if let Some(modified) = &info.modified_date {
        return (Some(modified.clone()), SOURCE_METADATA.into());
    }
    if let Some(named) = filename_date(&file_name(path)) {
        return (Some(named), "File name".into());
    }
    if let Some(folder) = folder_month(path) {
        return (Some(folder), "Original folder".into());
    }
    (None, "Unknown date".into())
}

// --------------------------------------------------------------------------- comparison

/// Unset clocks often produce January 1 at midnight.
pub fn usable_taken(taken: Option<&str>) -> bool {
    taken.is_some_and(|t| !t.is_empty() && !t.ends_with("-01-01 00:00:00"))
}

pub fn aspect_close(a: &MediaInfo, b: &MediaInfo, tolerance: f64) -> bool {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return false;
    }
    let first = f64::from(a.width) / f64::from(a.height);
    let second = f64::from(b.width) / f64::from(b.height);
    (first - second).abs() / first.max(second) <= tolerance
}

pub fn video_match(a: &MediaInfo, b: &MediaInfo) -> bool {
    if !(usable_taken(a.taken.as_deref()) && a.taken == b.taken) {
        return false;
    }
    let (Some(da), Some(db)) = (a.duration, b.duration) else { return false };
    if (da - db).abs() > 1f64.max(0.01 * da.max(db)) {
        return false;
    }
    if a.width != 0 && b.width != 0 && !aspect_close(a, b, 0.02) {
        return false;
    }
    true
}

pub const MATCH_IDENTICAL: &str = "identical";

pub fn match_label(reason: &str) -> &str {
    match reason {
        "identical" => "identical content (byte for byte)",
        "pixels" => "same pixels (different format or metadata)",
        "metadata" => "same shot (metadata + image)",
        "visual" => "visually identical (recompressed or resized)",
        other => other,
    }
}

/// File name derived from the capture date: 2024-07-14_18-30-05.
pub fn date_stem(info: &MediaInfo) -> Option<String> {
    if let Some(taken) = &info.taken {
        if taken.len() >= 19 {
            return Some(format!("{}_{}", &taken[..10], taken[11..19].replace(':', "-")));
        }
    }
    info.date.clone()
}

pub fn thumbnail_key(path: &Path) -> std::io::Result<String> {
    let stat = util::stat(path)?;
    let key = format!("{}|{}|{}", path.display(), stat.mtime_ns, stat.size);
    Ok(hex::encode(sha1::Sha1::digest(key.as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_from_names() {
        assert_eq!(filename_date("IMG_20230514_101010.jpg").as_deref(), Some("2023-05-14"));
        assert_eq!(filename_date("photo-2019-12-31.png").as_deref(), Some("2019-12-31"));
        assert_eq!(filename_date("12020051412").as_deref(), None);
        assert!(filename_date("FB_IMG_1589123456789.jpg").is_some_and(|d| d.starts_with("2020-05")));
        assert_eq!(filename_date("random.jpg"), None);
    }

    #[test]
    fn exif_dates() {
        assert_eq!(datetime_value("2023:05:14 10:11:12").as_deref(), Some("2023-05-14 10:11:12"));
        assert_eq!(datetime_value("0000:00:00 00:00:00"), None);
        assert_eq!(date_value("2023.05.14").as_deref(), Some("2023-05-14"));
    }

    #[test]
    fn folders() {
        assert_eq!(folder_month(Path::new("/x/2021/07/a.jpg")).as_deref(), Some("2021-07"));
        assert_eq!(folder_month(Path::new("/x/2021-07 holidays/a.jpg")), None);
        assert_eq!(folder_month(Path::new("/x/2021_07/a.jpg")).as_deref(), Some("2021-07"));
    }

    #[test]
    fn hashes() {
        let flat = vec![10u8; 1024];
        assert_eq!(hamming(Some(phash(&flat)), Some(phash(&flat))), 0);
        assert_eq!(hamming(None, Some(1)), 64);
        let mut ramp = vec![0u8; 72];
        for (i, v) in ramp.iter_mut().enumerate() {
            *v = (255 - (i % 9) * 20) as u8;
        }
        assert_eq!(dhash(&ramp), u64::MAX);
    }

    #[test]
    fn stems() {
        let info = MediaInfo { taken: Some("2024-07-14 18:30:05".into()), ..MediaInfo::default() };
        assert_eq!(date_stem(&info).as_deref(), Some("2024-07-14_18-30-05"));
    }
}
