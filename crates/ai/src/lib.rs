//! Local AI search: photos and sentences turned into vectors by a model that runs on this machine, so that a search
//! ("a cat on a sofa", in any language) or "more like this" is a nearest-neighbour lookup.
//!
//! The model is not shipped: [`install`] downloads its files on demand from pinned revisions and checks each one
//! against its SHA-256 before use; nothing is downloaded unless asked. [`Embed`] is what the indexer and the search
//! use; [`OnnxEmbedder`] implements it with ONNX Runtime (feature `onnx`).
//!
//! Vectors are unit length, so the cosine similarity of two of them is their dot product.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use image::RgbImage;
use sha2::{Digest, Sha256};

#[cfg(feature = "onnx")]
pub mod faces;
#[cfg(feature = "onnx")]
pub mod nsfw;
#[cfg(feature = "onnx")]
pub mod ocr;

/// ONNX Runtime allows one environment per process: every model shares this one.
#[cfg(feature = "onnx")]
pub(crate) fn environment() -> Result<ort::environment::Environment> {
    static SHARED: std::sync::Mutex<Option<ort::environment::Environment>> = std::sync::Mutex::new(None);
    let mut slot = SHARED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(environment) = slot.as_ref() {
        return Ok(environment.clone());
    }
    let environment = ort::init().with_name("cleanroom").build().map_err(|e| anyhow::anyhow!("{e}"))?;
    *slot = Some(environment.clone());
    Ok(environment)
}
#[cfg(feature = "onnx")]
mod onnx;
#[cfg(feature = "onnx")]
pub use onnx::OnnxEmbedder;

/// Length of the default model's vectors.
pub const DIMENSIONS: usize = 512;

/// Turns pictures and sentences into comparable unit vectors.
pub trait Embed: Send {
    /// Identifier of the model: vectors of different models are never compared.
    fn model(&self) -> &str;
    fn images(&mut self, images: &[RgbImage]) -> Result<Vec<Vec<f32>>>;
    fn text(&mut self, text: &str) -> Result<Vec<f32>>;
}

/// A face found in a picture: where (relative to the picture, 0 to 1), how sure, and its unit vector.
#[derive(Clone, Debug, PartialEq)]
pub struct FoundFace {
    /// x, y, width, height.
    pub area: [f32; 4],
    pub score: f32,
    pub vector: Vec<f32>,
}

/// Finds faces worth recognising in a picture and describes each one.
pub trait FindFaces: Send {
    /// Identifier of the models: vectors of different models are never compared.
    fn model(&self) -> &str;
    fn faces(&mut self, picture: &RgbImage) -> Result<Vec<FoundFace>>;
}

/// Rates how likely each picture is to be sensitive (sexual or explicit), from 0 to 1.
pub trait RateSensitive: Send {
    /// Identifier of the model: scores of different models are kept apart.
    fn model(&self) -> &str;
    fn scores(&mut self, pictures: &[RgbImage]) -> Result<Vec<f32>>;
}

// --------------------------------------------------------------------------- vectors

pub fn normalise(mut vector: Vec<f32>) -> Vec<f32> {
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        vector.iter_mut().for_each(|v| *v /= norm);
    }
    vector
}

/// Cosine similarity of two unit vectors.
/// Search results keep photos scoring at least this many standard deviations above the query's mean...
const CUT_SPREADS: f32 = 2.0;
/// ...unless that would leave fewer than this many.
const MIN_RESULTS: usize = 12;

/// Scores of this model do not tell "nothing matches" from a match (on a real library a nonsense query scored as high
/// as a real one), so the cut is relative to the query: photos well above its average over the library, unless that
/// leaves fewer than [`MIN_RESULTS`].
pub fn keep_clear_matches<T>(scored: &mut Vec<(f32, T)>) {
    if scored.is_empty() {
        return;
    }
    let n = scored.len() as f32;
    let mean = scored.iter().map(|(score, _)| score).sum::<f32>() / n;
    let spread = (scored.iter().map(|(score, _)| (score - mean).powi(2)).sum::<f32>() / n).sqrt();
    let floor = mean + CUT_SPREADS * spread;
    if scored.iter().filter(|(score, _)| *score >= floor).count() >= MIN_RESULTS {
        scored.retain(|(score, _)| *score >= floor);
    }
}

pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Little-endian bytes, as stored in the catalogue.
pub fn to_bytes(vector: &[f32]) -> Vec<u8> {
    vector.iter().flat_map(|v| v.to_le_bytes()).collect()
}

pub fn from_bytes(bytes: &[u8]) -> Vec<f32> {
    bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
}

// --------------------------------------------------------------------------- models

/// One file of a model: where it comes from (a pinned revision) and what it must hash to.
#[derive(Clone, Copy, Debug)]
pub struct ModelFile {
    pub name: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub size: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct ModelSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub licence: &'static str,
    pub files: &'static [ModelFile],
}

impl ModelSpec {
    pub fn size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    pub fn folder(&self, models: &Path) -> PathBuf {
        models.join(self.id)
    }

    /// Every file is there with its expected size (their hashes were checked when they were installed).
    pub fn installed(&self, models: &Path) -> bool {
        let folder = self.folder(models);
        self.files.iter().all(|f| std::fs::metadata(folder.join(f.name)).is_ok_and(|m| m.len() == f.size))
    }
}

/// The default model: CLIP ViT-B/32's image encoder with a multilingual text encoder trained into the same space,
/// so that searches work in French, English and about fifty other languages. Chosen in `dev/ai-spike`.
pub const MULTILINGUAL_CLIP: ModelSpec = ModelSpec {
    id: "multilingual-clip-b32",
    label: "Multilingual CLIP ViT-B/32",
    licence: "Image encoder: MIT (OpenAI CLIP, ONNX export by Xenova). Text encoder: Apache 2.0 \
              (sentence-transformers/clip-ViT-B-32-multilingual-v1).",
    files: &[
        ModelFile {
            name: "vision_model.onnx",
            url: "https://huggingface.co/Xenova/clip-vit-base-patch32/resolve/6b7c523703ae26e39be4b03774966f8571c7f523/onnx/vision_model.onnx",
            sha256: "fd6e1402a588279d1723c7534d4bcba5bc0b14b47dfab0e46f8c47b8270d7d40",
            size: 351_685_709,
        },
        ModelFile {
            name: "text_model.onnx",
            url: "https://huggingface.co/sentence-transformers/clip-ViT-B-32-multilingual-v1/resolve/58edf8cada9e398793dca955574a48cbb7f18be2/onnx/model.onnx",
            sha256: "ca09969eb6e0f36fb1622654d1b47ac2025f576794f48b249a50b78d4b70373f",
            size: 539_049_415,
        },
        ModelFile {
            name: "tokenizer.json",
            url: "https://huggingface.co/sentence-transformers/clip-ViT-B-32-multilingual-v1/resolve/58edf8cada9e398793dca955574a48cbb7f18be2/tokenizer.json",
            sha256: "5b4e1a8171c81dfd666ae40265b9530c6e0b3d53923fe8ac493dcc84229adf81",
            size: 1_961_847,
        },
        ModelFile {
            name: "dense.safetensors",
            url: "https://huggingface.co/sentence-transformers/clip-ViT-B-32-multilingual-v1/resolve/58edf8cada9e398793dca955574a48cbb7f18be2/2_Dense/model.safetensors",
            sha256: "d12568dc7300970a4d3dbb49068ad16cd89b99840b74b026f8e48071e9414f74",
            size: 1_572_984,
        },
    ],
};

/// Where models are kept: `CLEANROOM_MODELS_DIR`, else `~/.local/share/cleanroom/models`
/// (`%LOCALAPPDATA%\Cleanroom\models` on Windows).
pub fn models_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLEANROOM_MODELS_DIR") {
        return PathBuf::from(dir);
    }
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("Cleanroom").join("models");
        }
    }
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local").join("share")
    });
    data.join("cleanroom").join("models")
}

fn sha256_of(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

fn http() -> Result<reqwest::Client> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(reqwest::Client::builder().use_preconfigured_tls(tls).user_agent("cleanroom-model-manager").build()?)
}

/// Downloads the model's missing files into its folder, each checked against its SHA-256 before it is kept.
/// `progress(done, total)` is called as bytes arrive; returning `false` stops the download.
pub async fn install(models: &Path, spec: &ModelSpec, progress: impl Fn(u64, u64) -> bool) -> Result<()> {
    let folder = spec.folder(models);
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    let client = http()?;
    let total = spec.size();
    let mut done = 0u64;
    for file in spec.files {
        let target = folder.join(file.name);
        if std::fs::metadata(&target).is_ok_and(|m| m.len() == file.size) && sha256_of(&target)? == file.sha256 {
            done += file.size;
            progress(done, total);
            continue;
        }
        let partial = folder.join(format!("{}.part", file.name));
        let mut response = client.get(file.url).send().await?.error_for_status()
            .with_context(|| format!("downloading {}", file.name))?;
        let mut out = std::fs::File::create(&partial)?;
        let mut hasher = Sha256::new();
        while let Some(chunk) = response.chunk().await? {
            hasher.update(&chunk);
            out.write_all(&chunk)?;
            done += chunk.len() as u64;
            if !progress(done, total) {
                drop(out);
                let _ = std::fs::remove_file(&partial);
                bail!("cancelled");
            }
        }
        out.sync_all()?;
        let digest = hex::encode(hasher.finalize());
        if digest != file.sha256 {
            let _ = std::fs::remove_file(&partial);
            bail!("{} does not match its expected SHA-256 (got {digest}): not installed", file.name);
        }
        std::fs::rename(&partial, &target)?;
        log::info!("Model file {} installed ({} bytes)", file.name, file.size);
    }
    Ok(())
}

/// Removes a model's files.
pub fn uninstall(models: &Path, spec: &ModelSpec) -> Result<()> {
    let folder = spec.folder(models);
    if folder.is_dir() {
        std::fs::remove_dir_all(&folder)?;
    }
    Ok(())
}

// --------------------------------------------------------------------------- pictures

/// CLIP preprocessing: shortest side to 224 (bicubic), centre crop, scaled to [0, 1] and normalised per channel,
/// channels first.
pub fn clip_pixels(image: &RgbImage) -> Vec<f32> {
    const SIZE: u32 = 224;
    const MEAN: [f32; 3] = [0.481_454_66, 0.457_827_5, 0.408_210_73];
    const STD: [f32; 3] = [0.268_629_54, 0.261_302_6, 0.275_777_1];
    let (w, h) = image.dimensions();
    let scale = SIZE as f32 / w.min(h).max(1) as f32;
    let (nw, nh) = (((w as f32 * scale).round() as u32).max(SIZE), ((h as f32 * scale).round() as u32).max(SIZE));
    let resized = image::imageops::resize(image, nw, nh, image::imageops::FilterType::CatmullRom);
    let (left, top) = ((nw - SIZE) / 2, (nh - SIZE) / 2);
    let plane = (SIZE * SIZE) as usize;
    let mut out = vec![0f32; 3 * plane];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let pixel = resized.get_pixel(left + x, top + y);
            let at = (y * SIZE + x) as usize;
            for c in 0..3 {
                out[c * plane + at] = (pixel[c] as f32 / 255.0 - MEAN[c]) / STD[c];
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors_round_trip_and_compare() {
        let a = normalise(vec![3.0, 4.0]);
        assert_eq!(a, [0.6, 0.8]);
        assert_eq!(from_bytes(&to_bytes(&a)), a);
        assert!((similarity(&a, &a) - 1.0).abs() < 1e-6);
        assert_eq!(normalise(vec![0.0, 0.0]), [0.0, 0.0], "a zero vector stays as it is");
    }

    #[test]
    fn pictures_become_one_normalised_224_square() {
        let portrait = RgbImage::from_pixel(240, 320, image::Rgb([255, 255, 255]));
        let pixels = clip_pixels(&portrait);
        assert_eq!(pixels.len(), 3 * 224 * 224);
        assert!((pixels[0] - (1.0 - 0.481_454_66) / 0.268_629_54).abs() < 1e-4, "white, normalised");
    }

    #[test]
    fn the_default_model_is_pinned_and_installed_only_when_complete() {
        assert!(MULTILINGUAL_CLIP.files.iter().all(|f| f.url.contains("/resolve/") && f.sha256.len() == 64));
        assert_eq!(MULTILINGUAL_CLIP.size(), 894_269_955);
        let models = tempfile::tempdir().unwrap();
        assert!(!MULTILINGUAL_CLIP.installed(models.path()));
        let folder = MULTILINGUAL_CLIP.folder(models.path());
        std::fs::create_dir_all(&folder).unwrap();
        for file in MULTILINGUAL_CLIP.files {
            std::fs::File::create(folder.join(file.name)).unwrap().set_len(file.size).unwrap();
        }
        assert!(MULTILINGUAL_CLIP.installed(models.path()));
        uninstall(models.path(), &MULTILINGUAL_CLIP).unwrap();
        assert!(!folder.exists());
    }
}

#[cfg(test)]
mod cut_tests {
    #[test]
    fn results_keep_the_clear_matches_but_never_too_few() {
        // 1,000 ordinary photos around 0.20 and 20 clear matches at 0.30.
        let mut scored: Vec<(f32, usize)> = (0..1000).map(|i| (0.19 + (i % 3) as f32 * 0.01, i)).collect();
        scored.extend((0..20).map(|i| (0.30, 1000 + i)));
        super::keep_clear_matches(&mut scored);
        assert_eq!(scored.len(), 20);
        // With only 5 clear matches, the ranking is kept as it is (the caller trims to its limit).
        let mut few: Vec<(f32, usize)> = (0..1000).map(|i| (0.19 + (i % 3) as f32 * 0.01, i)).collect();
        few.extend((0..5).map(|i| (0.30, 1000 + i)));
        super::keep_clear_matches(&mut few);
        assert_eq!(few.len(), 1005);
    }
}
