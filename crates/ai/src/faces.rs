//! Faces: detection with YuNet (MIT) and recognition with SFace (Apache 2.0), both from OpenCV Zoo, on ONNX Runtime.
//!
//! Decoding follows OpenCV's `FaceDetectorYN`: the picture goes in as raw BGR values, padded to a multiple of 32;
//! each 8, 16 and 32 pixel grid cell scores sqrt(class × objectness) and regresses a box and five landmarks (eyes,
//! nose tip, mouth corners). Recognition aligns each face onto SFace's 112 × 112 five-point template with a
//! least-squares similarity transform, then embeds it into 128 dimensions; OpenCV treats a cosine similarity of
//! 0.363 or more as the same person.

use std::path::Path;

use anyhow::{anyhow, bail, Result};
use image::{Rgb, RgbImage};
use ort::session::Session;
use ort::value::Tensor;

use crate::{normalise, FindFaces, FoundFace, ModelFile, ModelSpec};

/// Faces smaller than this, in pixels of the picture given, are too small to recognise.
pub const MIN_FACE: f32 = 40.0;
/// Detection score kept (OpenCV's default).
pub const MIN_SCORE: f32 = 0.9;

/// Cosine similarity from which OpenCV considers two SFace vectors the same person.
pub const SAME_PERSON: f32 = 0.363;

pub const FACE_MODELS: ModelSpec = ModelSpec {
    id: "faces-yunet-sface",
    label: "YuNet face detection and SFace face recognition",
    licence: "YuNet: MIT (Shiqi Yu). SFace: Apache 2.0 (OpenCV Zoo).",
    files: &[
        ModelFile {
            name: "yunet.onnx",
            url: "https://media.githubusercontent.com/media/opencv/opencv_zoo/48b10fa505aeb51fbd127fc60a5c660040e823b7/models/face_detection_yunet/face_detection_yunet_2026may.onnx",
            sha256: "ebafce4e3c118d6554634be5c27ab333b4c047a9a8c3faf1d7cf93101c22f0f0",
            size: 229_738,
        },
        ModelFile {
            name: "sface.onnx",
            url: "https://media.githubusercontent.com/media/opencv/opencv_zoo/48b10fa505aeb51fbd127fc60a5c660040e823b7/models/face_recognition_sface/face_recognition_sface_2021dec.onnx",
            sha256: "0ba9fbfa01b5270c96627c4ef784da859931e02f04419c829e83484087c34e79",
            size: 38_696_353,
        },
    ],
};

/// A detected face, in the coordinates of the picture it was found in.
#[derive(Clone, Debug, PartialEq)]
pub struct Face {
    pub score: f32,
    /// x, y, width, height.
    pub area: [f32; 4],
    /// Right eye, left eye, nose tip, right and left mouth corners.
    pub landmarks: [[f32; 2]; 5],
}

/// SFace's alignment template (ArcFace's five points on a 112 × 112 crop).
const TEMPLATE: [[f32; 2]; 5] =
    [[38.2946, 51.6963], [73.5318, 51.5014], [56.0252, 71.7366], [41.5493, 92.3655], [70.7299, 92.2041]];

fn session(environment: &ort::environment::Environment, path: &Path, threads: usize) -> Result<Session> {
    Session::builder(environment)
        .map_err(|e| anyhow!("{e}"))?
        .with_intra_threads(threads)
        .map_err(|e| anyhow!("{e}"))?
        .commit_from_file(path)
        .map_err(|e| anyhow!("loading {}: {e}", path.display()))
}

pub struct FaceModels {
    detector: Session,
    recogniser: Session,
    _environment: ort::environment::Environment,
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let (x1, y1) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x2, y2) = ((a[0] + a[2]).min(b[0] + b[2]), (a[1] + a[3]).min(b[1] + b[3]));
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    let union = a[2] * a[3] + b[2] * b[3] - inter;
    if union > 0.0 { inter / union } else { 0.0 }
}

/// Keeps the best of overlapping detections.
fn suppress(mut faces: Vec<Face>, threshold: f32) -> Vec<Face> {
    faces.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Face> = Vec::new();
    for face in faces {
        if kept.iter().all(|k| iou(&k.area, &face.area) < threshold) {
            kept.push(face);
        }
    }
    kept
}

/// Least-squares similarity transform (rotation, uniform scale, translation) taking `from` onto `to`, as
/// `[[a, -b, tx], [b, a, ty]]`.
fn similarity(from: &[[f32; 2]; 5], to: &[[f32; 2]; 5]) -> [[f32; 3]; 2] {
    let mean = |points: &[[f32; 2]; 5]| {
        let (x, y) = points.iter().fold((0.0, 0.0), |(x, y), p| (x + p[0], y + p[1]));
        [x / 5.0, y / 5.0]
    };
    let (mf, mt) = (mean(from), mean(to));
    let (mut dot, mut cross, mut norm) = (0.0f32, 0.0f32, 0.0f32);
    for (f, t) in from.iter().zip(to) {
        let (px, py, qx, qy) = (f[0] - mf[0], f[1] - mf[1], t[0] - mt[0], t[1] - mt[1]);
        dot += px * qx + py * qy;
        cross += px * qy - py * qx;
        norm += px * px + py * py;
    }
    let (a, b) = if norm > 0.0 { (dot / norm, cross / norm) } else { (1.0, 0.0) };
    [[a, -b, mt[0] - (a * mf[0] - b * mf[1])], [b, a, mt[1] - (b * mf[0] + a * mf[1])]]
}

/// The face cropped and turned upright onto the 112 × 112 template (bilinear sampling).
pub fn align(image: &RgbImage, face: &Face) -> RgbImage {
    let m = similarity(&face.landmarks, &TEMPLATE);
    let (a, b) = (m[0][0], m[1][0]);
    let det = a * a + b * b;
    let (w, h) = (image.width() as f32, image.height() as f32);
    RgbImage::from_fn(112, 112, |u, v| {
        // Inverse of the similarity: from the crop back into the picture.
        let (qx, qy) = (u as f32 - m[0][2], v as f32 - m[1][2]);
        let (x, y) = ((a * qx + b * qy) / det, (-b * qx + a * qy) / det);
        if x < 0.0 || y < 0.0 || x > w - 1.0 || y > h - 1.0 {
            return Rgb([0, 0, 0]);
        }
        let (x0, y0) = (x.floor() as u32, y.floor() as u32);
        let (x1, y1) = ((x0 + 1).min(image.width() - 1), (y0 + 1).min(image.height() - 1));
        let (fx, fy) = (x - x0 as f32, y - y0 as f32);
        let mut out = [0u8; 3];
        for (c, value) in out.iter_mut().enumerate() {
            let p = |x: u32, y: u32| image.get_pixel(x, y)[c] as f32;
            let top = p(x0, y0) * (1.0 - fx) + p(x1, y0) * fx;
            let bottom = p(x0, y1) * (1.0 - fx) + p(x1, y1) * fx;
            *value = (top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8;
        }
        Rgb(out)
    })
}

impl FaceModels {
    pub fn load(models: &Path, threads: usize) -> Result<Self> {
        if !FACE_MODELS.installed(models) {
            bail!("The face models are not installed");
        }
        let folder = FACE_MODELS.folder(models);
        let environment = ort::init().with_name("cleanroom-faces").build().map_err(|e| anyhow!("{e}"))?;
        Ok(Self {
            detector: session(&environment, &folder.join("yunet.onnx"), threads)?,
            recogniser: session(&environment, &folder.join("sface.onnx"), threads)?,
            _environment: environment,
        })
    }

    /// Faces scoring at least `threshold` (OpenCV's default is 0.9).
    pub fn detect(&mut self, image: &RgbImage, threshold: f32) -> Result<Vec<Face>> {
        let (w, h) = (image.width() as usize, image.height() as usize);
        let (pw, ph) = (w.div_ceil(32) * 32, h.div_ceil(32) * 32);
        let mut input = vec![0f32; 3 * pw * ph];
        for (x, y, pixel) in image.enumerate_pixels() {
            let at = y as usize * pw + x as usize;
            // BGR, raw values.
            input[at] = pixel[2] as f32;
            input[pw * ph + at] = pixel[1] as f32;
            input[2 * pw * ph + at] = pixel[0] as f32;
        }
        let tensor = Tensor::from_array((vec![1i64, 3, ph as i64, pw as i64], input))?;
        let outputs = self.detector.run(ort::inputs!["input" => tensor])?;
        let mut faces = Vec::new();
        for stride in [8usize, 16, 32] {
            let output = |name: &str| -> Result<Vec<f32>> {
                Ok(outputs[format!("{name}_{stride}").as_str()].try_extract_tensor::<f32>()?.1.to_vec())
            };
            let (cls, obj, bbox, kps) = (output("cls")?, output("obj")?, output("bbox")?, output("kps")?);
            let cols = pw / stride;
            let s = stride as f32;
            for (index, (c, o)) in cls.iter().zip(&obj).enumerate() {
                let score = (c.clamp(0.0, 1.0) * o.clamp(0.0, 1.0)).sqrt();
                if score < threshold {
                    continue;
                }
                let (col, row) = ((index % cols) as f32, (index / cols) as f32);
                let b = &bbox[index * 4..index * 4 + 4];
                let (cx, cy) = ((col + b[0]) * s, (row + b[1]) * s);
                let (bw, bh) = (b[2].exp() * s, b[3].exp() * s);
                let k = &kps[index * 10..index * 10 + 10];
                let mut landmarks = [[0f32; 2]; 5];
                for (n, point) in landmarks.iter_mut().enumerate() {
                    *point = [(k[2 * n] + col) * s, (k[2 * n + 1] + row) * s];
                }
                faces.push(Face { score, area: [cx - bw / 2.0, cy - bh / 2.0, bw, bh], landmarks });
            }
        }
        Ok(suppress(faces, 0.3))
    }

    /// One unit vector per face (cosine similarity compares them; see [`SAME_PERSON`]).
    pub fn embed(&mut self, image: &RgbImage, faces: &[Face]) -> Result<Vec<Vec<f32>>> {
        faces
            .iter()
            .map(|face| {
                let aligned = align(image, face);
                let mut input = vec![0f32; 3 * 112 * 112];
                for (x, y, pixel) in aligned.enumerate_pixels() {
                    let at = (y * 112 + x) as usize;
                    for c in 0..3 {
                        input[c * 112 * 112 + at] = pixel[c] as f32;
                    }
                }
                let tensor = Tensor::from_array((vec![1i64, 3, 112, 112], input))?;
                let outputs = self.recogniser.run(ort::inputs!["data" => tensor])?;
                let (_, flat) = outputs["fc1"].try_extract_tensor::<f32>()?;
                Ok(normalise(flat.to_vec()))
            })
            .collect()
    }
}

impl FindFaces for FaceModels {
    fn model(&self) -> &str {
        FACE_MODELS.id
    }

    fn faces(&mut self, picture: &RgbImage) -> Result<Vec<FoundFace>> {
        let (w, h) = (picture.width() as f32, picture.height() as f32);
        let found: Vec<Face> =
            self.detect(picture, MIN_SCORE)?.into_iter().filter(|f| f.area[2].min(f.area[3]) >= MIN_FACE).collect();
        let vectors = self.embed(picture, &found)?;
        Ok(found
            .into_iter()
            .zip(vectors)
            .map(|(face, vector)| FoundFace {
                area: [face.area[0] / w, face.area[1] / h, face.area[2] / w, face.area[3] / h],
                score: face.score,
                vector,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_similarity_transform_recovers_a_known_one() {
        // Rotate by 30°, scale by 2, shift by (5, -3).
        let (a, b) = (2.0 * 30f32.to_radians().cos(), 2.0 * 30f32.to_radians().sin());
        let to = TEMPLATE.map(|[x, y]| [a * x - b * y + 5.0, b * x + a * y - 3.0]);
        let m = similarity(&TEMPLATE, &to);
        for (value, expected) in [m[0][0], m[1][0], m[0][2], m[1][2]].iter().zip([a, b, 5.0, -3.0]) {
            assert!((value - expected).abs() < 1e-3, "{value} vs {expected}");
        }
    }

    #[test]
    fn aligning_a_face_already_on_the_template_changes_nothing() {
        let image = RgbImage::from_fn(112, 112, |x, y| Rgb([x as u8, y as u8, 128]));
        let face = Face { score: 1.0, area: [0.0, 0.0, 112.0, 112.0], landmarks: TEMPLATE };
        let aligned = align(&image, &face);
        assert_eq!(aligned.get_pixel(60, 40), image.get_pixel(60, 40));
    }

    #[test]
    fn overlapping_detections_keep_the_best() {
        let face = |score, x| Face { score, area: [x, 0.0, 10.0, 10.0], landmarks: [[0.0; 2]; 5] };
        let kept = suppress(vec![face(0.8, 0.0), face(0.95, 1.0), face(0.9, 50.0)], 0.3);
        assert_eq!(kept.iter().map(|f| f.score).collect::<Vec<_>>(), [0.95, 0.9]);
    }
}
