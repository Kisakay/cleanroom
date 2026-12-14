//! The real model, when it is installed: `CLEANROOM_MODELS_DIR=<folder> cargo test -p cleanroom-ai -- --ignored`.
//! Skipped by default (it needs the 894 MB model).

#![cfg(feature = "onnx")]

use cleanroom_ai::{similarity, Embed, OnnxEmbedder, MULTILINGUAL_CLIP};
use image::{Rgb, RgbImage};

fn shape(red: bool) -> RgbImage {
    let mut image = RgbImage::from_pixel(320, 240, Rgb([255, 255, 255]));
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        let (dx, dy) = (x as f32 - 160.0, y as f32 - 120.0);
        if red && (100..220).contains(&x) && (60..180).contains(&y) {
            *pixel = Rgb([220, 20, 20]);
        } else if !red && dx * dx + dy * dy < 70.0 * 70.0 {
            *pixel = Rgb([20, 40, 220]);
        }
    }
    image
}

#[test]
#[ignore = "needs the installed model (CLEANROOM_MODELS_DIR)"]
fn captions_find_their_pictures() {
    let models = cleanroom_ai::models_dir();
    assert!(MULTILINGUAL_CLIP.installed(&models), "install the model into {} first", models.display());
    let mut embedder = OnnxEmbedder::load(&models, 4).unwrap();
    let pictures = embedder.images(&[shape(true), shape(false)]).unwrap();
    assert_eq!(pictures.len(), 2);
    assert!(pictures.iter().all(|v| v.len() == 512 && (similarity(v, v) - 1.0).abs() < 1e-4), "unit vectors");
    for (caption, expected) in [("a red square", 0), ("a blue circle", 1)] {
        let query = embedder.text(caption).unwrap();
        let best = (0..2).max_by(|&a, &b| similarity(&query, &pictures[a]).total_cmp(&similarity(&query, &pictures[b])));
        assert_eq!(best, Some(expected), "{caption}");
    }
}

#[test]
#[ignore = "needs the installed models (CLEANROOM_MODELS_DIR)"]
fn the_search_and_face_models_load_in_one_process() {
    // ONNX Runtime allows one environment per process; both models must share it.
    let models = cleanroom_ai::models_dir();
    let _search = OnnxEmbedder::load(&models, 2).unwrap();
    let mut faces = cleanroom_ai::faces::FaceModels::load(&models, 2).unwrap();
    let _again = OnnxEmbedder::load(&models, 2).unwrap();
    assert!(faces.detect(&shape(true), 0.9).unwrap().is_empty(), "no face in a red square");
}
