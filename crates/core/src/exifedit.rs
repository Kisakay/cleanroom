//! Editing a JPEG's EXIF without recompressing the image (orientation, capture date).
//!
//! Existing tags are changed in place (nothing else moves in the file); when a tag is missing, the EXIF
//! segment is rewritten by little_exif, leaving the image data intact.

use anyhow::{anyhow, Result};
use little_exif::exif_tag::ExifTag;
use little_exif::filetype::FileExtension;
use little_exif::metadata::Metadata;

#[derive(Clone, Debug, Default)]
pub struct ExifEdit {
    pub orientation: Option<u16>,
    /// "YYYY:MM:DD HH:MM:SS"
    pub datetime: Option<String>,
    /// Clears SubSecTimeOriginal (the corrected date has no hundredths any more).
    pub clear_subsec: bool,
}

struct Tiff<'a> {
    data: &'a mut [u8],
    little: bool,
}

impl Tiff<'_> {
    fn u16(&self, at: usize) -> Option<u16> {
        let bytes: [u8; 2] = self.data.get(at..at + 2)?.try_into().ok()?;
        Some(if self.little { u16::from_le_bytes(bytes) } else { u16::from_be_bytes(bytes) })
    }
    fn u32(&self, at: usize) -> Option<u32> {
        let bytes: [u8; 4] = self.data.get(at..at + 4)?.try_into().ok()?;
        Some(if self.little { u32::from_le_bytes(bytes) } else { u32::from_be_bytes(bytes) })
    }
    fn put_u16(&mut self, at: usize, value: u16) {
        let bytes = if self.little { value.to_le_bytes() } else { value.to_be_bytes() };
        self.data[at..at + 2].copy_from_slice(&bytes);
    }

    /// Entries (tag, type, count, value offset) of an IFD.
    fn entries(&self, ifd: usize) -> Vec<(u16, u16, u32, usize)> {
        let Some(count) = self.u16(ifd) else { return Vec::new() };
        (0..count as usize)
            .filter_map(|index| {
                let at = ifd + 2 + index * 12;
                let tag = self.u16(at)?;
                let kind = self.u16(at + 2)?;
                let number = self.u32(at + 4)?;
                let size = match kind {
                    1 | 2 | 6 | 7 => 1,
                    3 | 8 => 2,
                    4 | 9 | 11 => 4,
                    5 | 10 | 12 => 8,
                    _ => 1,
                } * number as usize;
                let value = if size <= 4 { at + 8 } else { self.u32(at + 8)? as usize };
                Some((tag, kind, number, value))
            })
            .collect()
    }
}

/// APP1 "Exif" segment: (start of the TIFF, end of the segment).
fn exif_segment(jpeg: &[u8]) -> Option<(usize, usize)> {
    if jpeg.get(0..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut at = 2;
    while at + 4 <= jpeg.len() {
        if jpeg[at] != 0xFF {
            return None;
        }
        let marker = jpeg[at + 1];
        if marker == 0xDA || marker == 0xD9 {
            return None; // start of the image data: no EXIF
        }
        let length = u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]) as usize;
        if marker == 0xE1 && jpeg.get(at + 4..at + 10) == Some(b"Exif\0\0") {
            return Some((at + 10, (at + 2 + length).min(jpeg.len())));
        }
        at += 2 + length;
    }
    None
}

/// Applies what can be applied in place; returns the remaining changes.
fn patch_in_place(jpeg: &mut [u8], edit: &ExifEdit) -> ExifEdit {
    let mut left = edit.clone();
    let Some((start, end)) = exif_segment(jpeg) else { return left };
    let segment = &mut jpeg[start..end];
    let little = match segment.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return left,
    };
    let mut tiff = Tiff { data: segment, little };
    let Some(ifd0) = tiff.u32(4).map(|v| v as usize) else { return left };
    let entries = tiff.entries(ifd0);
    if let Some(orientation) = edit.orientation {
        if let Some((_, 3, _, at)) = entries.iter().find(|(tag, ..)| *tag == 0x0112) {
            if *at + 2 <= tiff.data.len() {
                tiff.put_u16(*at, orientation);
                left.orientation = None;
            }
        }
    }
    let exif_ifd = entries.iter().find(|(tag, ..)| *tag == 0x8769).and_then(|(_, _, _, at)| tiff.u32(*at));
    if let Some(exif_ifd) = exif_ifd {
        let sub = tiff.entries(exif_ifd as usize);
        if let Some(datetime) = &edit.datetime {
            let mut written = 0;
            for wanted in [0x9003u16, 0x9004] {
                if let Some((_, 2, count, at)) = sub.iter().find(|(tag, ..)| *tag == wanted) {
                    if *count >= 20 && *at + 20 <= tiff.data.len() && datetime.len() == 19 {
                        tiff.data[*at..*at + 19].copy_from_slice(datetime.as_bytes());
                        tiff.data[*at + 19] = 0;
                        written += 1;
                    }
                }
            }
            if written == 2 {
                left.datetime = None;
            }
        }
        if edit.clear_subsec {
            if let Some((_, 2, count, at)) = sub.iter().find(|(tag, ..)| *tag == 0x9291) {
                let size = *count as usize;
                if *at + size <= tiff.data.len() {
                    tiff.data[*at..*at + size].fill(0);
                }
            }
            left.clear_subsec = false;
        }
    }
    left
}

/// Edits a JPEG's EXIF (complete byte array), without touching the image data.
pub fn edit_jpeg(bytes: &mut Vec<u8>, edit: &ExifEdit) -> Result<()> {
    let left = patch_in_place(bytes, edit);
    if left.orientation.is_none() && left.datetime.is_none() {
        return Ok(());
    }
    let mut metadata = Metadata::new_from_vec(bytes, FileExtension::JPEG).unwrap_or_else(|_| Metadata::new());
    if let Some(orientation) = left.orientation {
        metadata.set_tag(ExifTag::Orientation(vec![orientation]));
    }
    if let Some(datetime) = &left.datetime {
        metadata.set_tag(ExifTag::DateTimeOriginal(datetime.clone()));
        metadata.set_tag(ExifTag::CreateDate(datetime.clone()));
        if edit.clear_subsec {
            metadata.remove_tag(ExifTag::SubSecTimeOriginal(String::new()));
        }
    }
    metadata
        .write_to_vec(bytes, FileExtension::JPEG)
        .map_err(|error| anyhow!("EXIF not written ({error})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg_with_exif(orientation: u16) -> Vec<u8> {
        // Big-endian TIFF: IFD0 with Orientation and a pointer to the EXIF IFD (DateTimeOriginal, DateTimeDigitized).
        let mut tiff = b"MM\0\x2a\0\0\0\x08".to_vec();
        tiff.extend_from_slice(&[0, 2]);
        tiff.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1]);
        tiff.extend_from_slice(&orientation.to_be_bytes());
        tiff.extend_from_slice(&[0, 0]);
        let exif_ifd = 8 + 2 + 24 + 4;
        tiff.extend_from_slice(&[0x87, 0x69, 0, 4, 0, 0, 0, 1]);
        tiff.extend_from_slice(&(exif_ifd as u32).to_be_bytes());
        tiff.extend_from_slice(&[0, 0, 0, 0]);
        let values = exif_ifd + 2 + 24 + 4;
        tiff.extend_from_slice(&[0, 2]);
        tiff.extend_from_slice(&[0x90, 0x03, 0, 2, 0, 0, 0, 20]);
        tiff.extend_from_slice(&(values as u32).to_be_bytes());
        tiff.extend_from_slice(&[0x90, 0x04, 0, 2, 0, 0, 0, 20]);
        tiff.extend_from_slice(&((values + 20) as u32).to_be_bytes());
        tiff.extend_from_slice(&[0, 0, 0, 0]);
        tiff.extend_from_slice(b"2001:01:01 01:01:01\0");
        tiff.extend_from_slice(b"2001:01:01 01:01:01\0");
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    #[test]
    fn in_place() {
        let mut jpeg = jpeg_with_exif(1);
        let length = jpeg.len();
        edit_jpeg(&mut jpeg, &ExifEdit {
            orientation: Some(6),
            datetime: Some("2024:07:14 18:30:05".into()),
            clear_subsec: true,
        })
        .unwrap();
        assert_eq!(jpeg.len(), length);
        let text = String::from_utf8_lossy(&jpeg);
        assert_eq!(text.matches("2024:07:14 18:30:05").count(), 2);
        let left = patch_in_place(&mut jpeg, &ExifEdit { orientation: Some(6), ..Default::default() });
        assert!(left.orientation.is_none());
    }
}
