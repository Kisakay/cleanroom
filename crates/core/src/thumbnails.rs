//! Gallery thumbnails: built once per media file and cached as JPEG under the library's .cleanroom folder.
//!
//! Shared by the desktop app and the server, so that both show the same cached files.

use std::path::{Path, PathBuf};

use crate::util::DECODE_SLOTS;
use crate::{catalog, imaging, media, video};

/// Letterbox colour behind pictures that do not fill the thumbnail.
const BACKGROUND: [u8; 3] = [0x0b, 0x0f, 0x14];
/// Play icon of video thumbnails: Cleanroom teal (light variant, readable on the dark background).
const PLAY: [u8; 3] = [0x4f, 0xd1, 0xbd];

pub const THUMB_SIZE: (u32, u32) = (320, 240);

/// Draws a video's "play" icon in the middle of an image.
fn draw_play(image: &mut image::RgbImage) {
    let (w, h) = image.dimensions();
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
    let bg = image::Rgb(BACKGROUND);
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = (x as f32 - cx, y as f32 - cy);
            let distance = (dx * dx + dy * dy).sqrt();
            if distance <= 30.0 {
                let inside_triangle = (-9.0..=16.0).contains(&dx) && dy.abs() <= 15.0 * (16.0 - dx) / 25.0;
                image.put_pixel(x, y, if inside_triangle || distance >= 27.0 {
                    image::Rgb(PLAY)
                } else {
                    bg
                });
            }
        }
    }
}

/// Builds (or rereads) a media file's JPEG thumbnail, cached under the library's .cleanroom folder.
pub fn thumbnail_file(library: &Path, path: &Path) -> Option<PathBuf> {
    let cached = catalog::thumbnail_path(library, path)?;
    if cached.is_file() {
        return Some(cached);
    }
    let image = build_thumbnail(path)?;
    std::fs::create_dir_all(cached.parent()?).ok()?;
    imaging::save_jpeg(&image, &cached, 82).ok()?;
    Some(cached)
}

fn build_thumbnail(path: &Path) -> Option<image::RgbImage> {
    let (w, h) = THUMB_SIZE;
    let is_video = media::is_video(path);
    let frame_file;
    let source: &Path = if is_video {
        frame_file = tempfile::Builder::new().prefix("cleanroom-").suffix(".jpg").tempfile().ok()?;
        if !video::video_frame(path, frame_file.path(), 640) {
            return None;
        }
        frame_file.path()
    } else {
        path
    };
    let picture = {
        let _slot = DECODE_SLOTS.acquire();
        let orientation = if imaging::decoder_orients(source) { None }
                          else { imaging::read_exif(source).and_then(|e| e.orientation) };
        let decoded = imaging::decode(source, Some((w * 2, h * 2))).ok()?;
        let (tw, th) = imaging::fit_size(decoded.width(), decoded.height(), w * 2, h * 2);
        let reduced = decoded.resize(tw, th, image::imageops::FilterType::Triangle);
        imaging::apply_orientation(reduced, orientation)
    };
    let picture = picture.resize(w, h, image::imageops::FilterType::Lanczos3).to_rgb8();
    let mut background = image::RgbImage::from_pixel(w, h, image::Rgb(BACKGROUND));
    image::imageops::overlay(&mut background, &picture, i64::from((w - picture.width()) / 2),
                             i64::from((h - picture.height()) / 2));
    if is_video {
        draw_play(&mut background);
    }
    Some(background)
}

