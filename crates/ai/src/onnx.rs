//! The default model on ONNX Runtime: CLIP ViT-B/32's image encoder, and sentence-transformers' multilingual text
//! encoder (DistilBERT, mean pooling over the tokens, then a 768 → 512 projection into CLIP's space).

use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};
use image::RgbImage;
use ort::session::Session;
use ort::value::Tensor;

use crate::{clip_pixels, normalise, Embed, MULTILINGUAL_CLIP};

const HIDDEN: usize = 768;
/// Longest caption kept, in tokens (a search is a few words).
const MAX_TOKENS: usize = 128;

pub struct OnnxEmbedder {
    vision: Session,
    text: Session,
    tokenizer: tokenizers::Tokenizer,
    /// Projection weights, row-major `DIMENSIONS × HIDDEN`.
    dense: Vec<f32>,
    _environment: ort::environment::Environment,
}

fn session(environment: &ort::environment::Environment, path: &Path, threads: usize) -> Result<Session> {
    Session::builder(environment)
        .map_err(|e| anyhow!("{e}"))?
        .with_intra_threads(threads)
        .map_err(|e| anyhow!("{e}"))?
        .commit_from_file(path)
        .map_err(|e| anyhow!("loading {}: {e}", path.display()))
}

/// One F32 tensor from a safetensors file: 8-byte header length, JSON header, then the raw data.
fn safetensor(path: &Path, name: &str) -> Result<(Vec<usize>, Vec<f32>)> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let length = u64::from_le_bytes(bytes.get(..8).context("truncated file")?.try_into()?) as usize;
    let header: serde_json::Value = serde_json::from_slice(bytes.get(8..8 + length).context("truncated header")?)?;
    let entry = &header[name];
    if entry["dtype"] != "F32" {
        bail!("{name} is not F32");
    }
    let shape = entry["shape"].as_array().context("no shape")?.iter().filter_map(|d| d.as_u64()).map(|d| d as usize).collect();
    let offsets = entry["data_offsets"].as_array().context("no offsets")?;
    let start = 8 + length + offsets[0].as_u64().context("offset")? as usize;
    let end = 8 + length + offsets[1].as_u64().context("offset")? as usize;
    let data = bytes.get(start..end).context("truncated data")?.chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    Ok((shape, data))
}

impl OnnxEmbedder {
    /// Loads the installed default model; `threads` bounds the cores each inference uses.
    pub fn load(models: &Path, threads: usize) -> Result<Self> {
        if !MULTILINGUAL_CLIP.installed(models) {
            bail!("The search model is not installed");
        }
        let folder = MULTILINGUAL_CLIP.folder(models);
        let environment = ort::init().with_name("cleanroom").build().map_err(|e| anyhow!("{e}"))?;
        let (shape, dense) = safetensor(&folder.join("dense.safetensors"), "linear.weight")?;
        if shape != [crate::DIMENSIONS, HIDDEN] {
            bail!("unexpected projection shape {shape:?}");
        }
        let tokenizer = tokenizers::Tokenizer::from_file(folder.join("tokenizer.json")).map_err(|e| anyhow!("{e}"))?;
        Ok(Self {
            vision: session(&environment, &folder.join("vision_model.onnx"), threads)?,
            text: session(&environment, &folder.join("text_model.onnx"), threads)?,
            tokenizer,
            dense,
            _environment: environment,
        })
    }
}

impl Embed for OnnxEmbedder {
    fn model(&self) -> &str {
        MULTILINGUAL_CLIP.id
    }

    fn images(&mut self, images: &[RgbImage]) -> Result<Vec<Vec<f32>>> {
        if images.is_empty() {
            return Ok(Vec::new());
        }
        let pixels: Vec<f32> = images.iter().flat_map(clip_pixels).collect();
        let input = Tensor::from_array((vec![images.len() as i64, 3, 224, 224], pixels))?;
        let outputs = self.vision.run(ort::inputs!["pixel_values" => input])?;
        let (_, flat) = outputs["image_embeds"].try_extract_tensor::<f32>()?;
        Ok(flat.chunks_exact(crate::DIMENSIONS).map(|row| normalise(row.to_vec())).collect())
    }

    fn text(&mut self, text: &str) -> Result<Vec<f32>> {
        let encoding = self.tokenizer.encode(text, true).map_err(|e| anyhow!("{e}"))?;
        let ids: Vec<i64> = encoding.get_ids().iter().take(MAX_TOKENS).map(|&id| id as i64).collect();
        let count = ids.len().max(1);
        let ids_tensor = Tensor::from_array((vec![1i64, ids.len() as i64], ids))?;
        let mask = Tensor::from_array((vec![1i64, count as i64], vec![1i64; count]))?;
        let outputs = self.text.run(ort::inputs!["input_ids" => ids_tensor, "attention_mask" => mask])?;
        let (_, hidden) = outputs["last_hidden_state"].try_extract_tensor::<f32>()?;
        let mut mean = vec![0f32; HIDDEN];
        for token in hidden.chunks_exact(HIDDEN) {
            for (m, v) in mean.iter_mut().zip(token) {
                *m += v / count as f32;
            }
        }
        let projected = self.dense.chunks_exact(HIDDEN).map(|row| row.iter().zip(&mean).map(|(w, x)| w * x).sum()).collect();
        Ok(normalise(projected))
    }
}
