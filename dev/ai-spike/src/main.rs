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
const EXPECTED: [usize; 4] = [0, 1, 2, 3];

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
    fn images(&mut self, batch: &[f32], count: usize) -> Result<Vec<Vec<f32>>>;
    fn text(&mut self, ids: &[i64]) -> Result<Vec<f32>>;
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

fn open(_models: &Path, name: &str) -> Result<Box<dyn Engine>> {
    Ok(match name {
        #[cfg(feature = "ort")]
        "ort" => Box::new(onnx_runtime::Ort::new(_models, false)?),
        #[cfg(feature = "ort")]
        "ort-int8" => Box::new(onnx_runtime::Ort::new(_models, true)?),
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
    let tests: Vec<f32> = test_pictures().iter().flat_map(pixels).collect();
    let image_embeddings = runtime.images(&tests, 4)?;
    let ids: Vec<Vec<i64>> = CAPTIONS.iter().map(|c| tokens(&tokenizer, c)).collect::<Result<_>>()?;
    let text_embeddings: Vec<Vec<f32>> = ids.iter().map(|ids| runtime.text(ids)).collect::<Result<_>>()?;
    let mut correct = 0;
    let mut best = Vec::new();
    for (i, image) in image_embeddings.iter().enumerate() {
        let scores: Vec<f32> = text_embeddings.iter().map(|t| cosine(image, t)).collect();
        let top = (0..scores.len()).max_by(|&a, &b| scores[a].total_cmp(&scores[b])).unwrap();
        correct += usize::from(top == EXPECTED[i]);
        best.push(CAPTIONS[top]);
    }

    // Throughput: preprocessing and inference timed apart.
    let photos = load_pictures(BATCH * BATCHES);
    let started = Instant::now();
    let batches: Vec<Vec<f32>> = photos.chunks(BATCH).map(|chunk| chunk.iter().flat_map(pixels).collect()).collect();
    let preprocess_ms = started.elapsed().as_secs_f64() * 1e3 / photos.len() as f64;
    runtime.images(&batches[0], BATCH)?; // warm-up
    let started = Instant::now();
    for batch in &batches {
        runtime.images(batch, BATCH)?;
    }
    let images_per_second = photos.len() as f64 / started.elapsed().as_secs_f64();
    let started = Instant::now();
    for _ in 0..3 {
        for ids in &ids {
            runtime.text(ids)?;
        }
    }
    let text_ms = started.elapsed().as_secs_f64() * 1e3 / (3 * ids.len()) as f64;

    let summary = json!({
        "runtime": name,
        "threads": std::env::var("SPIKE_THREADS").or_else(|_| std::env::var("RAYON_NUM_THREADS")).unwrap_or_else(|_| "default".into()),
        "load_ms": load_ms.round(),
        "images_per_second": (images_per_second * 10.0).round() / 10.0,
        "preprocess_ms_per_photo": (preprocess_ms * 10.0).round() / 10.0,
        "caption_ms": (text_ms * 10.0).round() / 10.0,
        "test_pictures_right": format!("{correct}/4"),
        "best_captions": best,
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
        _ => bail!("usage: cleanroom-ai-spike run <models> <ort|ort-int8|candle|tract> <results.json> | compare <a> <b>"),
    }
}
