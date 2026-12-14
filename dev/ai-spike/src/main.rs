//! Measures CLIP ViT-B/32 inference with ONNX Runtime, candle and tract on this machine.
//!
//! `cleanroom-ai-spike run <models folder> <ort|ort-int8|candle|tract> <results.json>` embeds generated test images
//! and a few captions, times image throughput (batches of 16) and caption latency, and writes the embeddings so that
//! `cleanroom-ai-spike compare <a.json> <b.json>` can check two runtimes agree. Threads: `SPIKE_THREADS` (ONNX
//! Runtime) and `RAYON_NUM_THREADS` (candle); tract runs on one thread.
//!
//! Models folder: `model.safetensors` and `tokenizer.json` from openai/clip-vit-base-patch32 (candle), and
//! `vision_model.onnx`, `vision_model_quantized.onnx`, `text_model.onnx` from Xenova/clip-vit-base-patch32.

use std::path::Path;
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use image::{imageops::FilterType, Rgb, RgbImage};
use serde_json::json;

const SIZE: usize = 224;
const BATCH: usize = 16;
const BATCHES: usize = 4;
const CONTEXT: usize = 77;
const END: i64 = 49407;
const MEAN: [f32; 3] = [0.481_454_66, 0.457_827_5, 0.408_210_73];
const STD: [f32; 3] = [0.268_629_54, 0.261_302_6, 0.275_777_1];

/// What each test picture shows, and the captions it is compared with.
const CAPTIONS: [&str; 6] = [
    "a red square",
    "a blue circle",
    "a black and white checkerboard",
    "a green stripe",
    "a photo of a dog",
    "a page of text",
];
const CAPTIONS_FR: [&str; 6] = [
    "un carré rouge",
    "un cercle bleu",
    "un damier noir et blanc",
    "une bande verte",
    "une photo d'un chien",
    "une page de texte",
];
const EXPECTED: [usize; 4] = [0, 1, 2, 3];

/// Everyday photo searches in French and English: a French query should land next to its English twin.
const QUERIES: [(&str, &str); 20] = [
    ("un chat sur un canapé", "a cat on a sofa"),
    ("la plage au coucher du soleil", "the beach at sunset"),
    ("un gâteau d'anniversaire", "a birthday cake"),
    ("des montagnes enneigées", "snowy mountains"),
    ("un chien qui court dans l'herbe", "a dog running in the grass"),
    ("une voiture rouge", "a red car"),
    ("un bébé qui dort", "a sleeping baby"),
    ("un repas au restaurant", "a meal at a restaurant"),
    ("la tour Eiffel la nuit", "the Eiffel tower at night"),
    ("un ticket de caisse", "a shop receipt"),
    ("une capture d'écran de téléphone", "a phone screenshot"),
    ("des feux d'artifice", "fireworks"),
    ("un mariage", "a wedding"),
    ("une forêt en automne", "a forest in autumn"),
    ("un bateau sur un lac", "a boat on a lake"),
    ("des enfants qui jouent", "children playing"),
    ("un selfie de groupe", "a group selfie"),
    ("une pizza", "a pizza"),
    ("un vélo", "a bicycle"),
    ("de la neige dans la rue", "snow in the street"),
];

// --------------------------------------------------------------------------- inputs

fn test_pictures() -> Vec<RgbImage> {
    let white = Rgb([255, 255, 255]);
    let mut square = RgbImage::from_pixel(400, 300, white);
    let mut circle = RgbImage::from_pixel(400, 300, white);
    let mut board = RgbImage::from_pixel(400, 300, white);
    let mut stripe = RgbImage::from_pixel(400, 300, white);
    for (x, y, pixel) in square.enumerate_pixels_mut() {
        if (120..280).contains(&x) && (70..230).contains(&y) {
            *pixel = Rgb([220, 20, 20]);
        }
    }
    for (x, y, pixel) in circle.enumerate_pixels_mut() {
        let (dx, dy) = (x as f32 - 200.0, y as f32 - 150.0);
        if dx * dx + dy * dy < 90.0 * 90.0 {
            *pixel = Rgb([20, 40, 220]);
        }
    }
    for (x, y, pixel) in board.enumerate_pixels_mut() {
        if (x / 50 + y / 50) % 2 == 0 {
            *pixel = Rgb([0, 0, 0]);
        }
    }
    for (_, y, pixel) in stripe.enumerate_pixels_mut() {
        if (110..190).contains(&y) {
            *pixel = Rgb([20, 170, 40]);
        }
    }
    vec![square, circle, board, stripe]
}

/// Throughput pictures: photo-sized noise with gradients (content does not change the cost).
fn load_pictures(count: usize) -> Vec<RgbImage> {
    let mut seed = 0x2545_f491_u32;
    (0..count)
        .map(|i| {
            RgbImage::from_fn(1600, 1200, |x, y| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                Rgb([(x / 7 + i as u32) as u8, (y / 5) as u8, (seed & 0xff) as u8])
            })
        })
        .collect()
}

/// CLIP preprocessing: shortest side to 224 (bicubic), centre crop, scale to [0, 1], normalise. Channels first.
fn pixels(image: &RgbImage) -> Vec<f32> {
    let (w, h) = image.dimensions();
    let scale = SIZE as f32 / w.min(h) as f32;
    let (nw, nh) = (((w as f32 * scale).round() as u32).max(SIZE as u32), ((h as f32 * scale).round() as u32).max(SIZE as u32));
    let resized = image::imageops::resize(image, nw, nh, FilterType::CatmullRom);
    let (left, top) = ((nw - SIZE as u32) / 2, (nh - SIZE as u32) / 2);
    let mut out = vec![0f32; 3 * SIZE * SIZE];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let pixel = resized.get_pixel(left + x as u32, top + y as u32);
            for c in 0..3 {
                out[c * SIZE * SIZE + y * SIZE + x] = (pixel[c] as f32 / 255.0 - MEAN[c]) / STD[c];
            }
        }
    }
    out
}

/// Token ids with start and end markers, padded to 77 with the end marker (CLIP pools at the first end marker, and its
/// causal mask keeps later positions from changing earlier ones).
fn tokens(tokenizer: &tokenizers::Tokenizer, text: &str) -> Result<Vec<i64>> {
    let encoding = tokenizer.encode(text, true).map_err(|e| anyhow!("{e}"))?;
    let mut ids: Vec<i64> = encoding.get_ids().iter().map(|&id| id as i64).collect();
    ids.truncate(CONTEXT);
    ids.resize(CONTEXT, END);
    Ok(ids)
}

fn normalise(vector: &[f32]) -> Vec<f32> {
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-12);
    vector.iter().map(|v| v / norm).collect()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    normalise(a).iter().zip(normalise(b)).map(|(x, y)| x * y).sum()
}

// --------------------------------------------------------------------------- runtimes

/// Embeds a batch of preprocessed pictures (`count` × 3 × 224 × 224) and one caption.
trait Engine {
    /// The model's own preprocessing (CLIP's by default).
    fn pixels(&self, image: &RgbImage) -> Vec<f32> {
        pixels(image)
    }
    fn images(&mut self, batch: &[f32], count: usize) -> Result<Vec<Vec<f32>>>;
    fn text(&mut self, ids: &[i64]) -> Result<Vec<f32>>;
    /// A caption, tokenized the model's way (CLIP's by default).
    fn caption(&mut self, tokenizer: &tokenizers::Tokenizer, text: &str) -> Result<Vec<f32>> {
        self.text(&tokens(tokenizer, text)?)
    }
}

#[allow(dead_code)]
fn rows(flat: &[f32], count: usize) -> Vec<Vec<f32>> {
    let width = flat.len() / count;
    flat.chunks(width).map(<[f32]>::to_vec).collect()
}

#[cfg(feature = "ort")]
mod onnx_runtime {
    use super::*;
    use ort::session::Session;
    use ort::value::Tensor;

    pub struct Ort {
        vision: Session,
        text: Session,
        _environment: ort::environment::Environment,
    }

    fn session(environment: &ort::environment::Environment, path: &Path, threads: Option<usize>) -> Result<Session> {
        let mut builder = Session::builder(environment).map_err(|e| anyhow!("{e}"))?;
        if let Some(threads) = threads {
            builder = builder.with_intra_threads(threads).map_err(|e| anyhow!("{e}"))?;
        }
        builder.commit_from_file(path).map_err(|e| anyhow!("{e}"))
    }

    impl Ort {
        pub fn new(models: &Path, quantized: bool) -> Result<Self> {
            let threads = std::env::var("SPIKE_THREADS").ok().and_then(|t| t.parse().ok());
            let vision = if quantized { "vision_model_quantized.onnx" } else { "vision_model.onnx" };
            let environment = ort::init().build().map_err(|e| anyhow!("{e}"))?;
            Ok(Self {
                vision: session(&environment, &models.join(vision), threads)?,
                text: session(&environment, &models.join("text_model.onnx"), threads)?,
                _environment: environment,
            })
        }
    }

    impl Engine for Ort {
        fn images(&mut self, batch: &[f32], count: usize) -> Result<Vec<Vec<f32>>> {
            let input = Tensor::from_array((vec![count as i64, 3, SIZE as i64, SIZE as i64], batch.to_vec()))?;
            let outputs = self.vision.run(ort::inputs!["pixel_values" => input])?;
            let (_, flat) = outputs["image_embeds"].try_extract_tensor::<f32>()?;
            Ok(rows(flat, count))
        }

        fn text(&mut self, ids: &[i64]) -> Result<Vec<f32>> {
            let input = Tensor::from_array((vec![1i64, ids.len() as i64], ids.to_vec()))?;
            let outputs = self.text.run(ort::inputs!["input_ids" => input])?;
            let (_, flat) = outputs["text_embeds"].try_extract_tensor::<f32>()?;
            Ok(flat.to_vec())
        }
    }
}

#[cfg(feature = "candle")]
mod candle_runtime {
    use super::*;
    use candle_core::{DType, Device, Tensor};
    use candle_transformers::models::clip::{ClipConfig, ClipModel};

    pub struct Candle {
        model: ClipModel,
        device: Device,
    }

    impl Candle {
        pub fn new(models: &Path) -> Result<Self> {
            let device = Device::Cpu;
            // SAFETY: the weights file is not modified while it is mapped.
            let weights = unsafe {
                candle_nn::VarBuilder::from_mmaped_safetensors(&[models.join("model.safetensors")], DType::F32, &device)?
            };
            Ok(Self { model: ClipModel::new(weights, &ClipConfig::vit_base_patch32())?, device })
        }
    }

    impl Engine for Candle {
        fn images(&mut self, batch: &[f32], count: usize) -> Result<Vec<Vec<f32>>> {
            let input = Tensor::from_slice(batch, (count, 3, SIZE, SIZE), &self.device)?;
            Ok(self.model.get_image_features(&input)?.to_vec2::<f32>()?)
        }

        fn text(&mut self, ids: &[i64]) -> Result<Vec<f32>> {
            let ids: Vec<u32> = ids.iter().map(|&id| id as u32).collect();
            let input = Tensor::from_slice(&ids, (1, ids.len()), &self.device)?;
            Ok(self.model.get_text_features(&input)?.to_vec2::<f32>()?.remove(0))
        }
    }
}

#[cfg(feature = "tract")]
mod tract_runtime {
    use super::*;
    use tract_onnx::prelude::*;

    type Plan = std::sync::Arc<TypedRunnableModel>;

    pub struct Tract {
        models: std::path::PathBuf,
        vision: std::collections::HashMap<usize, Plan>,
        text: Plan,
    }

    fn plan(path: &Path, fact: InferenceFact, output: &str) -> Result<Plan> {
        let mut model = tract_onnx::onnx().model_for_path(path)?.with_input_fact(0, fact)?;
        let outlet = match model.find_outlet_label(output) {
            Some(outlet) => outlet,
            None => OutletId::new(model.node_by_name(output)?.id, 0),
        };
        model.select_output_outlets(&[outlet])?;
        Ok(model.into_optimized()?.into_runnable()?)
    }

    impl Tract {
        pub fn new(models: &Path) -> Result<Self> {
            let text = plan(&models.join("text_model.onnx"), i64::fact([1, CONTEXT]).into(), "text_embeds")?;
            Ok(Self { models: models.to_path_buf(), vision: Default::default(), text })
        }
    }

    impl Engine for Tract {
        fn images(&mut self, batch: &[f32], count: usize) -> Result<Vec<Vec<f32>>> {
            if !self.vision.contains_key(&count) {
                let fact = f32::fact([count, 3, SIZE, SIZE]).into();
                self.vision.insert(count, plan(&self.models.join("vision_model.onnx"), fact, "image_embeds")?);
            }
            let input = tract_ndarray::Array4::from_shape_vec((count, 3, SIZE, SIZE), batch.to_vec())?;
            let output = self.vision[&count].run(tvec!(Tensor::from(input).into()))?;
            let flat: Vec<f32> = output[0].to_plain_array_view::<f32>()?.iter().copied().collect();
            Ok(rows(&flat, count))
        }

        fn text(&mut self, ids: &[i64]) -> Result<Vec<f32>> {
            let input = tract_ndarray::Array2::from_shape_vec((1, ids.len()), ids.to_vec())?;
            let output = self.text.run(tvec!(Tensor::from(input).into()))?;
            Ok(output[0].to_plain_array_view::<f32>()?.iter().copied().collect())
        }
    }
}

/// Multilingual candidates, both run with ONNX Runtime.
#[cfg(feature = "ort")]
mod multilingual {
    use super::*;
    use ort::session::Session;
    use ort::value::Tensor;

    fn session(environment: &ort::environment::Environment, path: &Path) -> Result<Session> {
        let mut builder = Session::builder(environment).map_err(|e| anyhow!("{e}"))?;
        if let Some(threads) = std::env::var("SPIKE_THREADS").ok().and_then(|t| t.parse().ok()) {
            builder = builder.with_intra_threads(threads).map_err(|e| anyhow!("{e}"))?;
        }
        builder.commit_from_file(path).map_err(|e| anyhow!("{e}"))
    }

    /// A single F32 tensor from a safetensors file (8-byte header length, JSON header, raw data).
    fn safetensor(path: &Path, name: &str) -> Result<(Vec<usize>, Vec<f32>)> {
        let bytes = std::fs::read(path)?;
        let length = u64::from_le_bytes(bytes[..8].try_into()?) as usize;
        let header: serde_json::Value = serde_json::from_slice(&bytes[8..8 + length])?;
        let entry = &header[name];
        let shape: Vec<usize> =
            entry["shape"].as_array().context("shape")?.iter().map(|d| d.as_u64().unwrap() as usize).collect();
        let start = entry["data_offsets"][0].as_u64().context("offsets")? as usize;
        let end = entry["data_offsets"][1].as_u64().context("offsets")? as usize;
        let data = bytes[8 + length + start..8 + length + end]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        Ok((shape, data))
    }

    /// CLIP ViT-B/32's image encoder with sentence-transformers' multilingual text encoder (DistilBERT, mean
    /// pooling, then a 768 → 512 projection), trained to land in CLIP's space. Models folder: `text_model.onnx`,
    /// `tokenizer.json`, `dense.safetensors`; the image encoder is `../vision_model.onnx`.
    pub struct MultilingualClip {
        vision: Session,
        text: Session,
        dense: Vec<f32>,
        _environment: ort::environment::Environment,
    }

    impl MultilingualClip {
        pub fn new(models: &Path) -> Result<Self> {
            let environment = ort::init().build().map_err(|e| anyhow!("{e}"))?;
            let (shape, dense) = safetensor(&models.join("dense.safetensors"), "linear.weight")?;
            if shape != [512, 768] {
                bail!("unexpected projection shape {shape:?}");
            }
            Ok(Self {
                vision: session(&environment, &models.join("../vision_model.onnx"))?,
                text: session(&environment, &models.join("text_model.onnx"))?,
                dense,
                _environment: environment,
            })
        }
    }

    impl Engine for MultilingualClip {
        fn images(&mut self, batch: &[f32], count: usize) -> Result<Vec<Vec<f32>>> {
            let input = Tensor::from_array((vec![count as i64, 3, SIZE as i64, SIZE as i64], batch.to_vec()))?;
            let outputs = self.vision.run(ort::inputs!["pixel_values" => input])?;
            let (_, flat) = outputs["image_embeds"].try_extract_tensor::<f32>()?;
            Ok(rows(flat, count))
        }

        fn text(&mut self, _ids: &[i64]) -> Result<Vec<f32>> {
            bail!("captions go through caption()")
        }

        fn caption(&mut self, tokenizer: &tokenizers::Tokenizer, text: &str) -> Result<Vec<f32>> {
            let encoding = tokenizer.encode(text, true).map_err(|e| anyhow!("{e}"))?;
            let ids: Vec<i64> = encoding.get_ids().iter().map(|&i| i as i64).collect();
            let n = ids.len();
            let ids = Tensor::from_array((vec![1i64, n as i64], ids))?;
            let mask = Tensor::from_array((vec![1i64, n as i64], vec![1i64; n]))?;
            let outputs = self.text.run(ort::inputs!["input_ids" => ids, "attention_mask" => mask])?;
            let (_, hidden) = outputs["last_hidden_state"].try_extract_tensor::<f32>()?;
            let mut mean = vec![0f32; 768];
            for token in hidden.chunks_exact(768) {
                for (m, v) in mean.iter_mut().zip(token) {
                    *m += v / n as f32;
                }
            }
            Ok(self.dense.chunks_exact(768).map(|row| row.iter().zip(&mean).map(|(w, x)| w * x).sum()).collect())
        }
    }

    /// SigLIP 2 base, patch 16, 224 px (Gemma tokenizer, many languages). Models folder: `vision_model.onnx`,
    /// `text_model.onnx`, `tokenizer.json`.
    pub struct Siglip2 {
        vision: Session,
        text: Session,
        _environment: ort::environment::Environment,
    }

    impl Siglip2 {
        pub fn new(models: &Path) -> Result<Self> {
            let environment = ort::init().build().map_err(|e| anyhow!("{e}"))?;
            Ok(Self {
                vision: session(&environment, &models.join("vision_model.onnx"))?,
                text: session(&environment, &models.join("text_model.onnx"))?,
                _environment: environment,
            })
        }
    }

    impl Engine for Siglip2 {
        /// SigLIP: straight resize to 224 × 224 (bilinear, no crop), values scaled to [-1, 1].
        fn pixels(&self, image: &RgbImage) -> Vec<f32> {
            let resized = image::imageops::resize(image, SIZE as u32, SIZE as u32, FilterType::Triangle);
            let mut out = vec![0f32; 3 * SIZE * SIZE];
            for (x, y, pixel) in resized.enumerate_pixels() {
                for c in 0..3 {
                    out[c * SIZE * SIZE + y as usize * SIZE + x as usize] = pixel[c] as f32 / 127.5 - 1.0;
                }
            }
            out
        }

        fn images(&mut self, batch: &[f32], count: usize) -> Result<Vec<Vec<f32>>> {
            let input = Tensor::from_array((vec![count as i64, 3, SIZE as i64, SIZE as i64], batch.to_vec()))?;
            let outputs = self.vision.run(ort::inputs!["pixel_values" => input])?;
            let (_, flat) = outputs["pooler_output"].try_extract_tensor::<f32>()?;
            Ok(rows(flat, count))
        }

        fn text(&mut self, _ids: &[i64]) -> Result<Vec<f32>> {
            bail!("captions go through caption()")
        }

        /// Lower-cased, padded to 64 tokens as SigLIP 2 was trained.
        fn caption(&mut self, tokenizer: &tokenizers::Tokenizer, text: &str) -> Result<Vec<f32>> {
            let encoding = tokenizer.encode(text.to_lowercase(), true).map_err(|e| anyhow!("{e}"))?;
            let mut ids: Vec<i64> = encoding.get_ids().iter().map(|&i| i as i64).collect();
            ids.truncate(64);
            ids.resize(64, 0);
            let ids = Tensor::from_array((vec![1i64, 64], ids))?;
            let outputs = self.text.run(ort::inputs!["input_ids" => ids])?;
            let (_, flat) = outputs["pooler_output"].try_extract_tensor::<f32>()?;
            Ok(flat.to_vec())
        }
    }
}

fn open(_models: &Path, name: &str) -> Result<Box<dyn Engine>> {
    Ok(match name {
        #[cfg(feature = "ort")]
        "ort" => Box::new(onnx_runtime::Ort::new(_models, false)?),
        #[cfg(feature = "ort")]
        "ort-int8" => Box::new(onnx_runtime::Ort::new(_models, true)?),
        #[cfg(feature = "ort")]
        "mclip" => Box::new(multilingual::MultilingualClip::new(_models)?),
        #[cfg(feature = "ort")]
        "siglip2" => Box::new(multilingual::Siglip2::new(_models)?),
        #[cfg(feature = "candle")]
        "candle" => Box::new(candle_runtime::Candle::new(_models)?),
        #[cfg(feature = "tract")]
        "tract" => Box::new(tract_runtime::Tract::new(_models)?),
        other => bail!("unknown or not built: {other}"),
    })
}

// --------------------------------------------------------------------------- commands

fn run(models: &Path, name: &str, results: &Path) -> Result<()> {
    let tokenizer = tokenizers::Tokenizer::from_file(models.join("tokenizer.json")).map_err(|e| anyhow!("{e}"))?;
    let started = Instant::now();
    let mut runtime = open(models, name)?;
    let load_ms = started.elapsed().as_secs_f64() * 1e3;

    // Agreement and sense: test pictures against captions.
    let tests: Vec<f32> = test_pictures().iter().flat_map(|p| runtime.pixels(p)).collect();
    let image_embeddings = runtime.images(&tests, 4)?;
    let text_embeddings: Vec<Vec<f32>> =
        CAPTIONS.iter().map(|c| runtime.caption(&tokenizer, c)).collect::<Result<_>>()?;
    let french: Vec<Vec<f32>> = CAPTIONS_FR.iter().map(|c| runtime.caption(&tokenizer, c)).collect::<Result<_>>()?;
    let score = |captions: &[Vec<f32>], names: &[&'static str]| {
        let mut correct = 0;
        let mut best = Vec::new();
        for (i, image) in image_embeddings.iter().enumerate() {
            let scores: Vec<f32> = captions.iter().map(|t| cosine(image, t)).collect();
            let top = (0..scores.len()).max_by(|&a, &b| scores[a].total_cmp(&scores[b])).unwrap();
            correct += usize::from(top == EXPECTED[i]);
            best.push(names[top]);
        }
        (correct, best)
    };
    let (correct, best) = score(&text_embeddings, &CAPTIONS);
    let (correct_fr, best_fr) = score(&french, &CAPTIONS_FR);
    // How close a French caption lands to its English twin (1 = the same place).
    let twins = text_embeddings.iter().zip(&french).map(|(a, b)| cosine(a, b)).fold(f32::MAX, f32::min);
    let english: Vec<Vec<f32>> = QUERIES.iter().map(|(_, en)| runtime.caption(&tokenizer, en)).collect::<Result<_>>()?;
    let mut crosslingual = 0;
    let mut misses = Vec::new();
    for (i, (fr, _)) in QUERIES.iter().enumerate() {
        let query = runtime.caption(&tokenizer, fr)?;
        let scores: Vec<f32> = english.iter().map(|en| cosine(&query, en)).collect();
        let top = (0..scores.len()).max_by(|&a, &b| scores[a].total_cmp(&scores[b])).unwrap();
        if top == i {
            crosslingual += 1;
        } else {
            misses.push(format!("{fr} → {}", QUERIES[top].1));
        }
    }

    // Throughput: preprocessing and inference timed apart.
    let photos = load_pictures(BATCH * BATCHES);
    let started = Instant::now();
    let batches: Vec<Vec<f32>> =
        photos.chunks(BATCH).map(|chunk| chunk.iter().flat_map(|p| runtime.pixels(p)).collect()).collect();
    let preprocess_ms = started.elapsed().as_secs_f64() * 1e3 / photos.len() as f64;
    runtime.images(&batches[0], BATCH)?; // warm-up
    let started = Instant::now();
    for batch in &batches {
        runtime.images(batch, BATCH)?;
    }
    let images_per_second = photos.len() as f64 / started.elapsed().as_secs_f64();
    let started = Instant::now();
    for _ in 0..3 {
        for caption in CAPTIONS {
            runtime.caption(&tokenizer, caption)?;
        }
    }
    let text_ms = started.elapsed().as_secs_f64() * 1e3 / (3 * CAPTIONS.len()) as f64;

    let summary = json!({
        "runtime": name,
        "threads": std::env::var("SPIKE_THREADS").or_else(|_| std::env::var("RAYON_NUM_THREADS")).unwrap_or_else(|_| "default".into()),
        "load_ms": load_ms.round(),
        "images_per_second": (images_per_second * 10.0).round() / 10.0,
        "preprocess_ms_per_photo": (preprocess_ms * 10.0).round() / 10.0,
        "caption_ms": (text_ms * 10.0).round() / 10.0,
        "test_pictures_right": format!("{correct}/4"),
        "best_captions": best,
        "test_pictures_right_in_french": format!("{correct_fr}/4"),
        "best_captions_in_french": best_fr,
        "french_english_lowest_cosine": (twins * 1000.0).round() / 1000.0,
        "french_queries_finding_their_english_twin": format!("{crosslingual}/{}", QUERIES.len()),
        "french_misses": misses,
    });
    println!("{summary}");
    let out = json!({"summary": summary, "images": image_embeddings, "captions": text_embeddings});
    std::fs::write(results, serde_json::to_vec(&out)?).with_context(|| format!("writing {}", results.display()))?;
    Ok(())
}

fn compare(a: &Path, b: &Path) -> Result<()> {
    let read = |p: &Path| -> Result<serde_json::Value> { Ok(serde_json::from_slice(&std::fs::read(p)?)?) };
    let (a, b) = (read(a)?, read(b)?);
    let vectors = |v: &serde_json::Value, key: &str| -> Vec<Vec<f32>> {
        v[key].as_array().unwrap().iter()
            .map(|row| row.as_array().unwrap().iter().map(|x| x.as_f64().unwrap() as f32).collect())
            .collect()
    };
    let mut lowest = f32::MAX;
    for key in ["images", "captions"] {
        for (x, y) in vectors(&a, key).iter().zip(vectors(&b, key)) {
            lowest = lowest.min(cosine(x, &y));
        }
    }
    println!("{{\"a\":{},\"b\":{},\"lowest_cosine\":{lowest:.5}}}", a["summary"]["runtime"], b["summary"]["runtime"]);
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("run") if args.len() == 5 => run(Path::new(&args[2]), &args[3], Path::new(&args[4])),
        Some("compare") if args.len() == 4 => compare(Path::new(&args[2]), Path::new(&args[3])),
        #[cfg(feature = "ort")]
        Some("describe") if args.len() == 3 => {
            let environment = ort::init().build().map_err(|e| anyhow!("{e}"))?;
            let session = ort::session::Session::builder(&environment).map_err(|e| anyhow!("{e}"))?
                .commit_from_file(&args[2]).map_err(|e| anyhow!("{e}"))?;
            for input in session.inputs() {
                println!("input  {} {:?}", input.name(), input.dtype());
            }
            for output in session.outputs() {
                println!("output {} {:?}", output.name(), output.dtype());
            }
            Ok(())
        }
        _ => bail!("usage: cleanroom-ai-spike run <models> <ort|ort-int8|candle|tract> <results.json> | compare <a> <b>"),
    }
}
