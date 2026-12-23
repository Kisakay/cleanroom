//! Text in photos (OCR) on the server: the models installed on demand, a job that reads every photo not read yet
//! (and runs by itself after each import once the models are there), and how far it got. Searches find the photos
//! with `ocr:"word"` (see `ai::search`).

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use axum::extract::State;
use axum::Json;
use cleanroom_api::{OcrStatus, Scope};
use cleanroom_core::util::{Callback, Cancelled, Flag};
use cleanroom_store::Store;

use crate::ai::Ai;
use crate::auth::Caller;
use crate::{AppState, Failure};

/// The model name stored with each text read.
pub const MODEL: &str = "ocr-ppocrv5-latin";
/// Photos decoded together (in parallel) before they are read one after the other.
const BATCH: usize = 8;
/// Pictures are read at most this large: enough for the recogniser to read the lines the detector finds.
const SIDE: u32 = 2048;

#[cfg(feature = "onnx")]
type Engine = cleanroom_ai::ocr::Ocr;
#[cfg(not(feature = "onnx"))]
type Engine = ();

/// The loaded models, shared by the jobs (loaded on first use).
static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);

#[cfg(feature = "onnx")]
pub fn installed(ai: &Ai) -> bool {
    cleanroom_ai::ocr::OCR_MODELS.installed(&ai.models)
}

#[cfg(not(feature = "onnx"))]
pub fn installed(_ai: &Ai) -> bool {
    false
}

pub fn install(ai: &Ai, runtime: &tokio::runtime::Handle, callback: Callback, cancel: Flag) -> Result<String> {
    #[cfg(feature = "onnx")]
    {
        let spec = cleanroom_ai::ocr::OCR_MODELS;
        let total = spec.size();
        let result = runtime.block_on(cleanroom_ai::install(&ai.models, &spec, |done, _| {
            callback("download", (done / 1_000_000) as usize, (total / 1_000_000) as usize, "Downloading the model");
            !cancel.is_set()
        }));
        match result {
            Err(_) if cancel.is_set() => Err(Cancelled("cancelled".into()).into()),
            other => other.map(|()| serde_json::json!({"model": spec.id, "bytes": total}).to_string()),
        }
    }
    #[cfg(not(feature = "onnx"))]
    {
        let _ = (ai, runtime, callback, cancel);
        bail!("This server was built without the AI runtime")
    }
}

/// A photo decoded for reading: upright, at most [`SIDE`] pixels on its longest side.
fn picture(library: &Path, path: &str) -> Option<image::RgbImage> {
    use cleanroom_core::imaging;
    let source = crate::library_media(library, path)?;
    let orientation = if imaging::decoder_orients(&source) {
        None
    } else {
        imaging::read_exif(&source).and_then(|exif| exif.orientation)
    };
    let decoded = imaging::decode(&source, Some((SIDE, SIDE))).ok()?;
    let (w, h) = (decoded.width(), decoded.height());
    let scale = SIDE as f32 / w.max(h).max(1) as f32;
    let reduced = if scale < 1.0 {
        decoded.resize((w as f32 * scale) as u32, (h as f32 * scale) as u32, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    Some(imaging::apply_orientation(reduced, orientation).to_rgb8())
}

#[cfg(feature = "onnx")]
fn read(ai: &Ai, pictures: &[Option<image::RgbImage>]) -> Result<Vec<String>> {
    let mut slot = ENGINE.lock().unwrap();
    if slot.is_none() {
        if !installed(ai) {
            bail!("The text recognition model is not installed yet: install it from the dashboard (administrators)");
        }
        *slot = Some(cleanroom_ai::ocr::Ocr::load(&ai.models, ai.threads)?);
    }
    let engine = slot.as_mut().expect("loaded above");
    // One picture that fails (an error, or a panic in the engine) is logged and counted as showing no text: the
    // scan goes on with the others.
    Ok(pictures
        .iter()
        .map(|picture| {
            let Some(picture) = picture else { return String::new() };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.text(picture))) {
                Ok(Ok(text)) => text,
                Ok(Err(error)) => {
                    log::warn!("Could not read the text of a photo: {error:#}");
                    String::new()
                }
                Err(_) => {
                    log::warn!("Reading the text of a photo failed unexpectedly");
                    String::new()
                }
            }
        })
        .collect())
}

#[cfg(not(feature = "onnx"))]
fn read(_ai: &Ai, _pictures: &[Option<image::RgbImage>]) -> Result<Vec<String>> {
    let _ = &ENGINE;
    bail!("This server was built without the AI runtime")
}

/// Reads every photo not read yet and stores its text. Pausable, cancellable; done photos are kept if stopped.
pub fn scan(library: &Path, store: &Store, ai: &Arc<Ai>, runtime: &tokio::runtime::Handle, callback: Callback,
            cancel: Flag, pause: Flag) -> Result<String> {
    let (already, images, _) = runtime.block_on(store.ocr_progress(MODEL))?;
    let (mut read_now, mut with_text) = (0usize, 0usize);
    loop {
        while pause.is_set() && !cancel.is_set() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if cancel.is_set() {
            return Err(Cancelled("cancelled".into()).into());
        }
        let batch = runtime.block_on(store.unread_ocr(MODEL, BATCH as i64))?;
        if batch.is_empty() {
            break;
        }
        let pictures: Vec<Option<image::RgbImage>> = std::thread::scope(|scope| {
            let decoding: Vec<_> = batch.iter().map(|path| scope.spawn(move || picture(library, path))).collect();
            decoding.into_iter().map(|thread| thread.join().ok().flatten()).collect()
        });
        let texts = read(ai, &pictures)?;
        with_text += texts.iter().filter(|t| !t.is_empty()).count();
        read_now += batch.len();
        let rows: Vec<(String, String)> = batch.into_iter().zip(texts).collect();
        runtime.block_on(store.put_ocr(MODEL, &rows, &cleanroom_core::util::now()))?;
        callback("ocr", already as usize + read_now, images as usize, "Reading the text in photos");
    }
    Ok(serde_json::json!({"read": read_now, "with_text": with_text}).to_string())
}

/// `GET /api/v1/ocr/status`
pub async fn status(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<OcrStatus>, Failure> {
    caller.require(Scope::Read)?;
    let (read, images, with_text) = state.store.ocr_progress(MODEL).await?;
    #[cfg(feature = "onnx")]
    let spec = cleanroom_ai::ocr::OCR_MODELS;
    #[cfg(feature = "onnx")]
    let (label, licence, size) = (spec.label.to_string(), spec.licence.to_string(), spec.size());
    #[cfg(not(feature = "onnx"))]
    let (label, licence, size) = (String::new(), String::new(), 0);
    Ok(Json(OcrStatus {
        available: Ai::available(),
        installed: installed(&state.ai),
        label,
        licence,
        size,
        read,
        images,
        with_text,
    }))
}
