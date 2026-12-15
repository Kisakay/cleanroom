//! Sensitive pictures: a ViT classifier (`AdamCodd/vit-base-nsfw-detector`, Apache 2.0, fine-tuned from
//! google/vit-base-patch16-384) that gives each picture a probability of being sexual or explicit content. Unlike the
//! search model's relative scores, this is an absolute probability, so a library without such pictures flags none.

use std::path::Path;

use anyhow::{anyhow, bail, Result};
use image::RgbImage;
use ort::session::Session;
use ort::value::Tensor;

use crate::{ModelFile, ModelSpec, RateSensitive};

const SIZE: u32 = 384;

/// From this probability a picture is treated as sensitive (blurred, sorted by rules).
pub const SENSITIVE: f32 = 0.8;

pub const NSFW_MODEL: ModelSpec = ModelSpec {
    id: "nsfw-vit-base-384",
    label: "Sensitive picture detection (ViT, 384 px)",
    licence: "Apache 2.0 (AdamCodd/vit-base-nsfw-detector, from google/vit-base-patch16-384).",
    files: &[ModelFile {
        name: "model.onnx",
        url: "https://huggingface.co/AdamCodd/vit-base-nsfw-detector/resolve/8587de998f441aac03fdd57a85d2e4cb808c7d64/onnx/model_quantized.onnx",
        sha256: "432763a6899ebc418c55f784b98f90565e5fc694c778d2ffcb0294b12f6a7404",
        size: 88_502_870,
    }],
};

pub struct NsfwDetector {
    session: Session,
}

/// ViT preprocessing: straight resize to 384 × 384 (bilinear), values scaled to [-1, 1], channels first.
fn pixels(picture: &RgbImage) -> Vec<f32> {
    let resized = image::imageops::resize(picture, SIZE, SIZE, image::imageops::FilterType::Triangle);
    let plane = (SIZE * SIZE) as usize;
    let mut out = vec![0f32; 3 * plane];
    for (x, y, pixel) in resized.enumerate_pixels() {
        let at = (y * SIZE + x) as usize;
        for c in 0..3 {
            out[c * plane + at] = pixel[c] as f32 / 127.5 - 1.0;
        }
    }
    out
}

impl NsfwDetector {
    pub fn load(models: &Path, threads: usize) -> Result<Self> {
        if !NSFW_MODEL.installed(models) {
            bail!("The sensitive picture model is not installed");
        }
        Self::load_file(&NSFW_MODEL.folder(models).join("model.onnx"), threads)
    }

    /// Loads a given ONNX export of the model (measurements, other precisions).
    pub fn load_file(path: &Path, threads: usize) -> Result<Self> {
        let environment = crate::environment()?;
        let session = Session::builder(&environment)
            .map_err(|e| anyhow!("{e}"))?
            .with_intra_threads(threads)
            .map_err(|e| anyhow!("{e}"))?
            .commit_from_file(path)
            .map_err(|e| anyhow!("loading {}: {e}", path.display()))?;
        Ok(Self { session })
    }

    /// The probability that each picture is sensitive, from 0 to 1.
    pub fn probabilities(&mut self, pictures: &[RgbImage]) -> Result<Vec<f32>> {
        if pictures.is_empty() {
            return Ok(Vec::new());
        }
        let input: Vec<f32> = pictures.iter().flat_map(pixels).collect();
        let tensor = Tensor::from_array((vec![pictures.len() as i64, 3, SIZE as i64, SIZE as i64], input))?;
        let outputs = self.session.run(ort::inputs!["pixel_values" => tensor])?;
        let (_, logits) = outputs["logits"].try_extract_tensor::<f32>()?;
        // Softmax over (safe, sensitive).
        Ok(logits.chunks_exact(2).map(|pair| 1.0 / (1.0 + (pair[0] - pair[1]).exp())).collect())
    }
}

impl RateSensitive for NsfwDetector {
    fn model(&self) -> &str {
        NSFW_MODEL.id
    }

    fn scores(&mut self, pictures: &[RgbImage]) -> Result<Vec<f32>> {
        self.probabilities(pictures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_become_one_384_square_in_minus_one_to_one() {
        let white = RgbImage::from_pixel(640, 480, image::Rgb([255, 255, 255]));
        let input = pixels(&white);
        assert_eq!(input.len(), 3 * 384 * 384);
        assert!(input.iter().all(|v| (*v - 1.0).abs() < 1e-6));
    }
}
