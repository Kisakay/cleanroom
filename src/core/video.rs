//! Videos: date, duration and dimensions (MP4/MOV read directly, ffprobe otherwise), key frame through ffmpeg.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Stdio;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};

use super::media::{self, datetime_value, MediaInfo, QUICKTIME_EXTENSIONS};
use super::util::{self, suffix_lower, DECODE_SLOTS};

/// Frugal ffmpeg: a single decoding thread (684 MB -> 187 MB on a 4K HEVC video). Seeking stays accurate:
/// two encodings of the same video give the same frame at the same instant.
pub const FFMPEG_FRUGAL_INPUT: &[&str] = &["-nostdin", "-loglevel", "error", "-threads", "1"];
pub const FFMPEG_FRUGAL_OUTPUT: &[&str] = &["-frames:v", "1", "-an", "-sn", "-dn", "-threads", "1"];

pub fn ffmpeg_available() -> bool {
    util::which("ffmpeg").is_some()
}

// --------------------------------------------------------------------------- QuickTime / MP4

#[derive(Default, Debug)]
struct QuickTime {
    created: Option<u64>,
    duration: Option<f64>,
    width: u32,
    height: u32,
}

fn read_u32(reader: &mut impl Read) -> Option<u32> {
    let mut buffer = [0u8; 4];
    reader.read_exact(&mut buffer).ok()?;
    Some(u32::from_be_bytes(buffer))
}

fn read_u64(reader: &mut impl Read) -> Option<u64> {
    let mut buffer = [0u8; 8];
    reader.read_exact(&mut buffer).ok()?;
    Some(u64::from_be_bytes(buffer))
}

/// Walks the boxes in [start, end) and returns (type, start of data, end).
fn boxes(reader: &mut (impl Read + Seek), start: u64, end: u64) -> Vec<([u8; 4], u64, u64)> {
    let mut found = Vec::new();
    let mut position = start;
    while position + 8 <= end && found.len() < 10_000 {
        if reader.seek(SeekFrom::Start(position)).is_err() {
            break;
        }
        let Some(size32) = read_u32(reader) else { break };
        let mut kind = [0u8; 4];
        if reader.read_exact(&mut kind).is_err() {
            break;
        }
        let (size, header) = match size32 {
            1 => match read_u64(reader) {
                Some(size) => (size, 16),
                None => break,
            },
            0 => (end - position, 8),
            size => (u64::from(size), 8),
        };
        if size < header || position + size > end {
            // Truncated box: keep what is readable.
            found.push((kind, position + header, end));
            break;
        }
        found.push((kind, position + header, position + size));
        position += size;
    }
    found
}

fn parse_quicktime(path: &Path) -> Option<QuickTime> {
    let file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let mut reader = BufReader::new(file);
    let top = boxes(&mut reader, 0, length);
    let (_, moov_start, moov_end) = *top.iter().find(|(kind, _, _)| kind == b"moov")?;
    let mut result = QuickTime::default();
    for (kind, start, end) in boxes(&mut reader, moov_start, moov_end) {
        match &kind {
            b"mvhd" => {
                reader.seek(SeekFrom::Start(start)).ok()?;
                let version = read_u32(&mut reader)? >> 24;
                let (created, timescale, duration) = if version == 1 {
                    let created = read_u64(&mut reader)?;
                    let _modified = read_u64(&mut reader)?;
                    (created, read_u32(&mut reader)?, read_u64(&mut reader)?)
                } else {
                    let created = u64::from(read_u32(&mut reader)?);
                    let _modified = read_u32(&mut reader)?;
                    (created, read_u32(&mut reader)?, u64::from(read_u32(&mut reader)?))
                };
                result.created = (created > 0).then_some(created);
                if timescale > 0 {
                    result.duration = Some(duration as f64 / f64::from(timescale));
                }
            }
            b"trak" if result.width == 0 => {
                for (inner, tkhd_start, tkhd_end) in boxes(&mut reader, start, end) {
                    if &inner != b"tkhd" || tkhd_end - tkhd_start < 84 {
                        continue;
                    }
                    reader.seek(SeekFrom::Start(tkhd_start)).ok()?;
                    let version = read_u32(&mut reader)? >> 24;
                    // width and height: two 16.16 numbers at the end of the box
                    let offset = if version == 1 { 88 } else { 76 };
                    reader.seek(SeekFrom::Start(tkhd_start + offset)).ok()?;
                    let width = read_u32(&mut reader)? >> 16;
                    let height = read_u32(&mut reader)? >> 16;
                    if width > 0 && height > 0 {
                        result.width = width;
                        result.height = height;
                    }
                }
            }
            _ => {}
        }
    }
    Some(result)
}

/// Seconds since 1904 (UTC) -> local date "YYYY-MM-DD HH:MM:SS".
fn quicktime_local(seconds: u64) -> Option<String> {
    let epoch = Utc.with_ymd_and_hms(1904, 1, 1, 0, 0, 0).single()?;
    let stamp = epoch + chrono::Duration::seconds(i64::try_from(seconds).ok()?);
    Some(stamp.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
}

// --------------------------------------------------------------------------- ffprobe

#[derive(Default, Debug)]
struct Probe {
    created: Option<String>,
    duration: Option<f64>,
    width: u32,
    height: u32,
}

fn probe(path: &Path, quicktime: bool) -> Option<Probe> {
    let ffprobe = util::which("ffprobe")?;
    let output = util::command(&ffprobe)
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let data: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let mut result = Probe::default();
    let format = &data["format"];
    result.duration = format["duration"].as_str().and_then(|d| d.parse().ok());
    let mut created = format["tags"]["creation_time"].as_str().map(str::to_string);
    if let Some(streams) = data["streams"].as_array() {
        for stream in streams {
            if stream["codec_type"] == "video" && result.width == 0 {
                result.width = stream["width"].as_u64().unwrap_or(0) as u32;
                result.height = stream["height"].as_u64().unwrap_or(0) as u32;
                if created.is_none() {
                    created = stream["tags"]["creation_time"].as_str().map(str::to_string);
                }
            }
        }
    }
    result.created = created.and_then(|text| {
        if let Ok(stamp) = DateTime::parse_from_rfc3339(&text) {
            // QuickTime/MP4 containers store the date in UTC; others are kept as they are.
            return Some(if quicktime {
                stamp.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string()
            } else {
                stamp.naive_utc().format("%Y-%m-%d %H:%M:%S").to_string()
            });
        }
        let trimmed = text.trim_end_matches('Z');
        NaiveDateTime::parse_from_str(&trimmed[..trimmed.len().min(19)], "%Y-%m-%dT%H:%M:%S")
            .or_else(|_| NaiveDateTime::parse_from_str(&trimmed[..trimmed.len().min(19)], "%Y-%m-%d %H:%M:%S"))
            .ok()
            .map(|stamp| stamp.format("%Y-%m-%d %H:%M:%S").to_string())
    });
    Some(result)
}

// --------------------------------------------------------------------------- details

/// Date, duration and dimensions, without a visual fingerprint (no ffmpeg to extract a frame).
pub fn video_metadata(path: &Path) -> MediaInfo {
    let mut info = MediaInfo::of_kind("video");
    let quicktime = QUICKTIME_EXTENSIONS.contains(&suffix_lower(path).as_str());
    let mut found = false;
    if quicktime {
        if let Some(movie) = parse_quicktime(path) {
            info.taken = movie.created.and_then(quicktime_local).as_deref().and_then(datetime_value);
            info.duration = movie.duration;
            info.width = movie.width;
            info.height = movie.height;
            found = movie.duration.is_some();
        }
    }
    if !found {
        if let Some(probe) = probe(path, quicktime) {
            info.taken = info.taken.take().or_else(|| probe.created.as_deref().and_then(datetime_value));
            info.duration = info.duration.or(probe.duration);
            if info.width == 0 {
                info.width = probe.width;
                info.height = probe.height;
            }
        }
    }
    if let Some(taken) = &info.taken {
        info.date = Some(taken[..10].to_string());
    }
    info
}

pub fn video_info(path: &Path) -> MediaInfo {
    let mut info = video_metadata(path);
    if std::env::var("CLEANROOM_VIDEO_HASH").map(|v| v == "1").unwrap_or(true) {
        video_fingerprint(path, &mut info);
    }
    info
}

/// Visual fingerprint of a video frame (ffmpeg): recognizes recompressed videos.
fn video_fingerprint(path: &Path, info: &mut MediaInfo) {
    let Some(ffmpeg) = util::which("ffmpeg") else { return };
    let offset = (info.duration.unwrap_or(10.0) * 0.1).clamp(0.5, 5.0);
    let Ok(frame) = tempfile::Builder::new().prefix("cleanroom-").suffix(".png").tempfile() else { return };
    let status = {
        let _slot = DECODE_SLOTS.acquire();
        util::command(&ffmpeg)
            .args(FFMPEG_FRUGAL_INPUT)
            .args(["-ss", &format!("{offset:.2}"), "-i"])
            .arg(path)
            .args(FFMPEG_FRUGAL_OUTPUT)
            .args(["-vf", "scale=128:-2", "-y"])
            .arg(frame.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    };
    if !status.is_ok_and(|s| s.success()) || std::fs::metadata(frame.path()).map(|m| m.len()).unwrap_or(0) == 0 {
        return;
    }
    let Ok(image) = image::open(frame.path()) else { return };
    let gray = super::imaging::to_gray(&image);
    media::fingerprint_gray(&gray, info);
    if info.width == 0 {
        info.width = image.width();
        info.height = image.height();
    }
}

/// Extracts a frame from the video (at 1 s, otherwise at the start) with ffmpeg, if installed.
pub fn video_frame(path: &Path, output: &Path, width: u32) -> bool {
    let Some(ffmpeg) = util::which("ffmpeg") else { return false };
    if !media::is_video(path) {
        return false;
    }
    for offset in ["1", "0"] {
        let status = {
            let _slot = DECODE_SLOTS.acquire();
            util::command(&ffmpeg)
                .args(FFMPEG_FRUGAL_INPUT)
                .args(["-ss", offset, "-i"])
                .arg(path)
                .args(FFMPEG_FRUGAL_OUTPUT)
                .args(["-vf", &format!("scale={width}:-2"), "-y"])
                .arg(output)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        };
        match status {
            Ok(status) if status.success() && std::fs::metadata(output).map(|m| m.len() > 0).unwrap_or(false) => {
                return true
            }
            Ok(_) => continue,
            Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quicktime_epoch() {
        // 2020-01-01 00:00:00 UTC
        let seconds = 3_660_681_600u64;
        let local = quicktime_local(seconds).unwrap();
        assert!(local.starts_with("2019-12-31") || local.starts_with("2020-01-01"));
    }
}
