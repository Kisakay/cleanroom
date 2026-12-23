//! Text in pictures (OCR): PaddleOCR PP-OCRv5 (Apache 2.0, ONNX export `monkt/paddleocr-onnx`), its text detector
//! and its recogniser for Latin scripts (French, English, German, Spanish and about thirty other languages). It
//! reads signs, screenshots, receipts and documents, so a photo can be found by a word it shows.
//!
//! Two steps, as in PaddleOCR: the detector gives, for each pixel, the probability that it belongs to text; the
//! regions above a threshold become boxes (grown a little, since the detector marks the core of each line); each box
//! is cut out, scaled to a height of 48 and read by the recogniser, whose per-column guesses are decoded the CTC way
//! (repeats merged, blanks dropped).

use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use image::{imageops::FilterType, RgbImage};
use ort::session::Session;
use ort::value::Tensor;

use crate::{ModelFile, ModelSpec};

pub const OCR_MODELS: ModelSpec = ModelSpec {
    id: "ocr-ppocrv5-latin",
    label: "Text in pictures (PaddleOCR v5, Latin scripts)",
    licence: "Apache 2.0 (PaddleOCR PP-OCRv5 server detector and Latin recogniser, ONNX export monkt/paddleocr-onnx).",
    files: &[
        ModelFile {
            name: "det.onnx",
            url: "https://huggingface.co/monkt/paddleocr-onnx/resolve/7b02d0a30a07ba2b92ad1ff5a8941ae2c633de65/detection/v5/det.onnx",
            sha256: "61824840edf6e74581898930b8091b1b2318f4b2705a2e8a40ad3de7ac480133",
            size: 88_030_804,
        },
        ModelFile {
            name: "rec.onnx",
            url: "https://huggingface.co/monkt/paddleocr-onnx/resolve/7b02d0a30a07ba2b92ad1ff5a8941ae2c633de65/languages/latin/rec.onnx",
            sha256: "614ffc2d6d3902d360fad7f1b0dd455ee45e877069d14c4e51a99dc4ef144409",
            size: 7_862_832,
        },
        ModelFile {
            name: "dict.txt",
            url: "https://huggingface.co/monkt/paddleocr-onnx/resolve/7b02d0a30a07ba2b92ad1ff5a8941ae2c633de65/languages/latin/dict.txt",
            sha256: "3c0a8a79b612653c25f765271714f71281e4e955962c153e272b7b8c1d2b13ff",
            size: 1_634,
        },
    ],
};

/// Longest side the detector looks at: larger pictures are scaled down (text smaller than a few pixels is lost).
const DETECT_SIDE: u32 = 960;
/// A pixel belongs to text above this probability...
const PIXEL_THRESHOLD: f32 = 0.3;
/// ...and a region is kept when its pixels average at least this.
const BOX_THRESHOLD: f32 = 0.6;
/// How much a region grows (PaddleOCR's "unclip ratio"): the detector marks the core of each line.
const UNCLIP: f32 = 1.5;
/// Height of a line for the recogniser, and the widest line it is given.
const LINE_HEIGHT: u32 = 48;
const LINE_MAX_WIDTH: u32 = 1600;
/// A line is kept only when the recogniser is at least this sure of its characters, on average.
const LINE_CONFIDENCE: f32 = 0.5;

pub struct Ocr {
    detector: Session,
    recogniser: Session,
    /// The characters, in the recogniser's order after the CTC blank (index 0); the last is a space.
    characters: Vec<String>,
}

/// One line of text found in a picture, with its box in the picture's pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub text: String,
    pub confidence: f32,
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

fn session(path: &Path, threads: usize) -> Result<Session> {
    let environment = crate::environment()?;
    Session::builder(&environment)
        .map_err(|e| anyhow!("{e}"))?
        .with_intra_threads(threads)
        .map_err(|e| anyhow!("{e}"))?
        .commit_from_file(path)
        .map_err(|e| anyhow!("loading {}: {e}", path.display()))
}

/// PaddleOCR reads pictures as BGR: channels first, in that order, each normalised with `mean` and `std`.
fn bgr_tensor(picture: &RgbImage, mean: [f32; 3], std: [f32; 3]) -> Vec<f32> {
    let (width, height) = picture.dimensions();
    let plane = (width * height) as usize;
    let mut out = vec![0f32; 3 * plane];
    for (x, y, pixel) in picture.enumerate_pixels() {
        let at = (y * width + x) as usize;
        for (c, source) in [2usize, 1, 0].into_iter().enumerate() {
            out[c * plane + at] = (pixel[source] as f32 / 255.0 - mean[c]) / std[c];
        }
    }
    out
}

/// A box found by the detector, in the detector's pixels: [left, top, right, bottom).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Region {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

/// The regions of a probability map (`width` × `height`) where text is, grown by [`UNCLIP`].
fn regions(map: &[f32], width: u32, height: u32) -> Vec<Region> {
    let (w, h) = (width as usize, height as usize);
    let mut seen = vec![false; w * h];
    let mut found = Vec::new();
    let mut stack = Vec::new();
    for start in 0..w * h {
        if seen[start] || map[start] < PIXEL_THRESHOLD {
            continue;
        }
        // One connected region (4-neighbours), with its bounds and mean probability.
        let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
        let (mut sum, mut count) = (0f32, 0usize);
        seen[start] = true;
        stack.push(start);
        while let Some(at) = stack.pop() {
            let (x, y) = (at % w, at / w);
            left = left.min(x);
            right = right.max(x);
            top = top.min(y);
            bottom = bottom.max(y);
            sum += map[at];
            count += 1;
            let mut visit = |next: usize| {
                if !seen[next] && map[next] >= PIXEL_THRESHOLD {
                    seen[next] = true;
                    stack.push(next);
                }
            };
            if x > 0 {
                visit(at - 1);
            }
            if x + 1 < w {
                visit(at + 1);
            }
            if y > 0 {
                visit(at - w);
            }
            if y + 1 < h {
                visit(at + w);
            }
        }
        let (bw, bh) = ((right - left + 1) as f32, (bottom - top + 1) as f32);
        if count < 8 || bw.min(bh) < 3.0 || sum / (count as f32) < BOX_THRESHOLD {
            continue;
        }
        // PaddleOCR's unclip: grow by area × ratio / perimeter on every side.
        let grow = bw * bh * UNCLIP / (2.0 * (bw + bh));
        found.push(Region {
            left: (left as f32 - grow).max(0.0) as u32,
            top: (top as f32 - grow).max(0.0) as u32,
            right: ((right as f32 + 1.0 + grow) as u32).min(width),
            bottom: ((bottom as f32 + 1.0 + grow) as u32).min(height),
        });
    }
    found
}

/// Greedy CTC decoding of the recogniser's output for one line: `steps` × `classes` probabilities. Returns the text
/// and the mean probability of the characters kept.
fn decode(probabilities: &[f32], classes: usize, characters: &[String]) -> (String, f32) {
    let mut text = String::new();
    let (mut sum, mut count) = (0f32, 0usize);
    let mut previous = 0usize;
    for step in probabilities.chunks_exact(classes) {
        let (best, probability) =
            step.iter().enumerate().fold((0, f32::MIN), |acc, (i, p)| if *p > acc.1 { (i, *p) } else { acc });
        if best != 0 && best != previous {
            if let Some(character) = characters.get(best - 1) {
                text.push_str(character);
                sum += probability;
                count += 1;
            }
        }
        previous = best;
    }
    (text.trim().to_string(), if count == 0 { 0.0 } else { sum / count as f32 })
}

impl Ocr {
    pub fn load(models: &Path, threads: usize) -> Result<Self> {
        if !OCR_MODELS.installed(models) {
            bail!("The text recognition model is not installed");
        }
        Self::load_from(&OCR_MODELS.folder(models), threads)
    }

    /// Loads the models from a folder holding `det.onnx`, `rec.onnx` and `dict.txt`.
    pub fn load_from(folder: &Path, threads: usize) -> Result<Self> {
        let dictionary = std::fs::read_to_string(folder.join("dict.txt")).context("reading the OCR dictionary")?;
        let mut characters: Vec<String> = dictionary.lines().map(str::to_string).collect();
        characters.push(" ".into());
        Ok(Self {
            detector: session(&folder.join("det.onnx"), threads)?,
            recogniser: session(&folder.join("rec.onnx"), threads)?,
            characters,
        })
    }

    /// The lines of text in a picture, top to bottom then left to right.
    pub fn lines(&mut self, picture: &RgbImage) -> Result<Vec<Line>> {
        let (width, height) = picture.dimensions();
        if width < 8 || height < 8 {
            return Ok(Vec::new());
        }
        // Scaled so the longest side is at most DETECT_SIDE, both sides multiples of 32.
        let scale = (DETECT_SIDE as f32 / width.max(height) as f32).min(1.0);
        let round = |side: u32| (((side as f32 * scale) / 32.0).round() as u32).max(1) * 32;
        let (dw, dh) = (round(width), round(height));
        let resized = image::imageops::resize(picture, dw, dh, FilterType::Triangle);
        let input = bgr_tensor(&resized, [0.485, 0.456, 0.406], [0.229, 0.224, 0.225]);
        let tensor = Tensor::from_array((vec![1i64, 3, dh as i64, dw as i64], input))?;
        let found = {
            let outputs = self.detector.run(ort::inputs!["x" => tensor])?;
            let (_, map) = outputs[0].try_extract_tensor::<f32>()?;
            regions(map, dw, dh)
        };

        let (sx, sy) = (width as f32 / dw as f32, height as f32 / dh as f32);
        let mut lines = Vec::new();
        for region in found {
            let left = (region.left as f32 * sx) as u32;
            let top = (region.top as f32 * sy) as u32;
            let right = ((region.right as f32 * sx).ceil() as u32).min(width);
            let bottom = ((region.bottom as f32 * sy).ceil() as u32).min(height);
            let (bw, bh) = (right.saturating_sub(left), bottom.saturating_sub(top));
            if bw < 4 || bh < 4 {
                continue;
            }
            let crop = image::imageops::crop_imm(picture, left, top, bw, bh).to_image();
            let line_width = ((bw as f32 * LINE_HEIGHT as f32 / bh as f32).ceil() as u32).clamp(16, LINE_MAX_WIDTH);
            let line = image::imageops::resize(&crop, line_width, LINE_HEIGHT, FilterType::Triangle);
            let input = bgr_tensor(&line, [0.5, 0.5, 0.5], [0.5, 0.5, 0.5]);
            let tensor = Tensor::from_array((vec![1i64, 3, LINE_HEIGHT as i64, line_width as i64], input))?;
            let outputs = self.recogniser.run(ort::inputs!["x" => tensor])?;
            let (shape, probabilities) = outputs[0].try_extract_tensor::<f32>()?;
            let classes = *shape.last().context("recogniser output shape")? as usize;
            let (text, confidence) = decode(probabilities, classes, &self.characters);
            if !text.is_empty() && confidence >= LINE_CONFIDENCE {
                lines.push(Line { text, confidence, left, top, width: bw, height: bh });
            }
        }
        Ok(reading_order(lines))
    }

    /// All the text of a picture, one line per line found.
    pub fn text(&mut self, picture: &RgbImage) -> Result<String> {
        Ok(self.lines(picture)?.into_iter().map(|l| l.text).collect::<Vec<_>>().join("\n"))
    }
}

/// Lines in reading order: top to bottom by their middles, grouped into rows (a line joins the row when its middle
/// is within half a line of the row's first one), each row left to right. Built in two steps: a comparison that
/// mixed "same row" and "above" would not be a total order (A on B's row, B on C's, A not on C's), which sorting
/// refuses.
fn reading_order(mut lines: Vec<Line>) -> Vec<Line> {
    let middle = |line: &Line| line.top + line.height / 2;
    lines.sort_by_key(|line| (middle(line), line.left));
    let mut ordered = Vec::with_capacity(lines.len());
    let mut row: Vec<Line> = Vec::new();
    for line in lines {
        let starts_row = row.first().is_none_or(|first| {
            middle(&line).abs_diff(middle(first)) >= first.height.min(line.height) / 2
        });
        if starts_row {
            row.sort_by_key(|l| l.left);
            ordered.append(&mut row);
        }
        row.push(line);
    }
    row.sort_by_key(|l| l.left);
    ordered.append(&mut row);
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, left: u32, top: u32, height: u32) -> Line {
        Line { text: text.into(), confidence: 1.0, left, top, width: 50, height }
    }

    #[test]
    fn lines_come_in_reading_order_even_when_rows_overlap() {
        let lines = vec![
            line("world", 200, 10, 20),
            line("second", 0, 60, 20),
            line("hello", 0, 12, 20),
            line("row", 120, 64, 20),
        ];
        let texts: Vec<String> = reading_order(lines).into_iter().map(|l| l.text).collect();
        assert_eq!(texts, ["hello", "world", "second", "row"]);
        // Many slightly offset lines (a staircase, where "same row" is not transitive): no panic, every line kept.
        let stairs: Vec<Line> = (0..200).map(|i| line(&i.to_string(), (i * 37 % 500) as u32, (i * 3) as u32, 8)).collect();
        assert_eq!(reading_order(stairs).len(), 200);
    }

    #[test]
    fn regions_are_found_grown_and_filtered() {
        // A 64 × 32 map: one text line (probability 0.9) and a faint smudge (0.4) that is dropped.
        let (w, h) = (64u32, 32u32);
        let mut map = vec![0f32; (w * h) as usize];
        for y in 10..16 {
            for x in 8..40 {
                map[(y * w + x) as usize] = 0.9;
            }
        }
        for y in 24..28 {
            for x in 50..58 {
                map[(y * w + x) as usize] = 0.4;
            }
        }
        let found = regions(&map, w, h);
        assert_eq!(found.len(), 1, "{found:?}");
        let r = found[0];
        assert!(r.left < 8 && r.top < 10 && r.right > 40 && r.bottom > 16, "{r:?}");
        assert!(r.right <= w && r.bottom <= h);
    }

    #[test]
    fn ctc_merges_repeats_and_drops_blanks() {
        let characters: Vec<String> = ["a", "b", " "].iter().map(|s| s.to_string()).collect();
        // Classes: 0 blank, 1 'a', 2 'b', 3 ' '. Steps: a a blank a b b ' ' blank.
        let steps = [1, 1, 0, 1, 2, 2, 3, 0];
        let probabilities: Vec<f32> =
            steps.iter().flat_map(|&c| (0..4).map(move |i| if i == c { 0.9 } else { 0.03 })).collect();
        let (text, confidence) = decode(&probabilities, 4, &characters);
        assert_eq!(text, "aab");
        assert!((confidence - 0.9).abs() < 1e-5);
    }

    /// With the models in `CLEANROOM_OCR_MODELS` (a folder holding det.onnx, rec.onnx and dict.txt): reads the test
    /// picture, a few lines of text.
    #[test]
    fn reads_the_text_of_a_picture() {
        let Some(folder) = std::env::var_os("CLEANROOM_OCR_MODELS") else { return };
        let mut ocr = Ocr::load_from(Path::new(&folder), 4).unwrap();
        let picture = image::open(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/ocr-sample.png")).unwrap().to_rgb8();
        let text = ocr.text(&picture).unwrap();
        eprintln!("{text}");
        let lower = text.to_lowercase();
        for word in ["cleanroom", "boulangerie", "2026"] {
            assert!(lower.contains(word), "{word} not in {text:?}");
        }
    }
}
