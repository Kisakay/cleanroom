# AI runtime spike (phase 3)

Which inference runtime should run the local AI search? This crate runs the same model, CLIP ViT-B/32 (MIT
licence), with three candidates and measures them on the same machine:

- **ONNX Runtime** through the `ort` crate (2.0.0-rc.15, with the prebuilt library it downloads, linked
  statically), with the fp32 model and with its int8-quantized vision model;
- **candle** 0.11 (pure Rust), from the original safetensors weights;
- **tract** 0.23 (pure Rust), from the same ONNX files as ONNX Runtime.

It is a standalone crate, outside the Cleanroom workspace:

```sh
cd dev/ai-spike
cargo build --release
./target/release/cleanroom-ai-spike run <models folder> <ort|ort-int8|candle|tract> results.json
./target/release/cleanroom-ai-spike compare ort.json candle.json
```

The models folder holds `model.safetensors` (revision `refs/pr/15`) and `tokenizer.json` from
`openai/clip-vit-base-patch32`, and `onnx/vision_model.onnx`, `onnx/vision_model_quantized.onnx` and
`onnx/text_model.onnx` from `Xenova/clip-vit-base-patch32`. Test pictures are generated (a red square, a blue circle,
a checkerboard, a green stripe), so no personal photo is involved.

## Results

AMD Ryzen 7 5700X (8 cores, 16 threads), 32 GB, Linux, December 2026. Images per second count inference only, in
batches of 16; preprocessing (resize, crop, normalise) is shared and costs about 12 ms per 1600×1200 picture, about
1 ms from an existing 320×240 thumbnail.

| Runtime | Images/s, all cores | Images/s, 4 cores | Caption | Load | Binary added | Native library |
|---|---:|---:|---:|---:|---:|---|
| ONNX Runtime, fp32 | 69.4 | 52.2 | 15–18 ms | 1.2 s | +24 MB | libstdc++ |
| ONNX Runtime, int8 vision | 86.6 | 76.1 | 15–18 ms | 0.7 s | +24 MB | libstdc++ |
| candle | 21.4 | 22.9 | 49–74 ms | 0.4 s | +3 MB | none |
| tract | 14.0 | 14.0 (one thread) | 60 ms | 0.5 s | +25 MB | none |

- **Agreement**: candle and tract give the same embeddings as ONNX Runtime fp32 (lowest cosine 1.00000 over all
  pictures and captions). The int8 vision model drifts (lowest cosine 0.83): its embeddings cannot be mixed with fp32
  ones, and its search quality needs checking on real photos before it is offered.
- **Sense**: every variant matched all four test pictures with the right caption.
- **A real library**: 12,854 photos would take about 4 minutes with ONNX Runtime fp32 on 4 cores (3 with int8),
  9 minutes with candle and 15 with tract, starting from the cached thumbnails. A caption search embeds one sentence:
  instant with ONNX Runtime, about a twentieth of a second with candle.
- **Threads**: candle runs slightly faster on 4 cores than on all 16 threads (oversubscription); tract uses one
  thread.

## Trade-offs

- **ONNX Runtime**: 2.5 to 3.5 times faster than candle on the CPU, and the only one with GPU paths that fit
  Cleanroom's users (ROCm or MIGraphX for AMD on Linux, DirectML on Windows, CUDA, CoreML). Costs: a 24 MB C++
  library linked in, `libstdc++` at run time, a crate still in release candidate, and the prebuilt library fetched at
  build time (a Nix build would instead link nixpkgs' `onnxruntime`).
- **candle**: pure Rust, 3 MB, nothing native, exactly the same results; slower, and its GPU backends are CUDA and
  Metal only (not the AMD cards).
- **tract**: the slowest and as large as ONNX Runtime: not worth it here.
