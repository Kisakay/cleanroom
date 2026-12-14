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

**Decision (December 2026): ONNX Runtime.**

## Searching in any language

Search must work in French as well as English. Two multilingual models with a permissive licence and an ONNX
export were measured with ONNX Runtime on 4 cores, against CLIP ViT-B/32 (English) as the reference:

- **Multilingual CLIP**: CLIP ViT-B/32's image encoder (MIT) with
  `sentence-transformers/clip-ViT-B-32-multilingual-v1` (Apache 2.0) as the text encoder: DistilBERT multilingual,
  mean pooling over the tokens, then a 768 → 512 projection into CLIP's space (`mclip`);
- **SigLIP 2** base, patch 16, 224 px (`onnx-community/siglip2-base-patch16-224-ONNX`, Apache 2.0), Gemma
  tokenizer, captions lower-cased and padded to 64 tokens (`siglip2`).

The cross-language test takes 20 everyday photo searches written in French and in English (a cat on a sofa, a shop
receipt, children playing...) and checks that each French query lands next to its own English twin among the 20.
The French phrasings live in `src/main.rs` as test data.

| Model | Images/s, 4 cores | Caption | French → English | Downloads |
|---|---:|---:|---:|---:|
| CLIP ViT-B/32 (English) | 51.8 | 18 ms | 18/20 | 606 MB |
| Multilingual CLIP | 52.0 | 9 ms | 20/20 | 891 MB (int8 text encoder: 487 MB) |
| SigLIP 2 base | 7.8 | 34 ms | 20/20 | 1,535 MB |

English CLIP sends the French "shop receipt" and "children playing" to "a pizza". Both multilingual models get
every query right; multilingual CLIP indexes as fast as CLIP (same image encoder) and answers a search in 9 ms,
while SigLIP 2 is 6.7 times slower to index (about 27 minutes for 12,854 photos on 4 cores) and three times larger,
in exchange for a stronger model on real photos according to its published benchmarks.

**Default model: multilingual CLIP.** SigLIP 2 can come later as an optional higher-quality model in the model
manager.

## On a real library

Multilingual CLIP was then run, read-only, on a real library of 12,851 photos (the vectors were thrown away after
the measurements). The engine had already flagged 486 of them as screenshots, which served as labels.

- **Input**: from the cached 320×240 thumbnails (letterboxed, so portrait photos and screenshots end up small), a
  screenshot's 10 nearest photos held 3.4 times more screenshots than chance; from the originals (reduced decode,
  upright, shortest side 336 px), 7.3 times. The index therefore reads the originals. Decoding dominates: 16.5 minutes
  for the whole library on 8 threads, once, in the background.
- **Scores**: they are compressed and do not say "nothing matches": a nonsense query ("a quantum spaceship made of
  cheese") reached 0.31 while "a cat" reached 0.30. No absolute threshold works, so results are cut relative to each
  query: photos at least two standard deviations above the query's mean over the library (about 2 to 5 % of it),
  unless that leaves fewer than 12.
- **Text against labels**: "a screenshot of a phone" did not single out the flagged screenshots, while image-to-image
  similarity did; the text side, the flags (a heuristic) or both are imperfect. Label filters will need checking by
  eye before they are offered.

## Content filters

Fifteen labels (people, selfies, pets, food, landscapes, nature, beach, snow, city, night, cars, documents,
receipts, screenshots, memes) are each described by two or three English phrasings, whose mean vector is the
label. A photo carries at most one label: the one it stands out most for compared with the rest of the library, in
standard deviations, and only above a cut. On the same real library:

| Cut | Photos labelled | Smallest label | Largest label |
|---|---:|---:|---:|
| 1.0 | 76 % | 251 | 1,351 |
| 1.5 | 54 % | 182 | 773 |
| 2.0 | 36 % | 116 | 489 |

The cut is 2.0, for precision. The counts are spread suspiciously evenly across labels (a relative rule gives every
label its share), so the labels must be checked by eye on real photos before they are trusted; nothing is applied
to the photos, a filter only shows them.

## Faces (phase 4)

Face models must be usable by everyone: InsightFace's detectors and ArcFace weights are licensed for non-commercial
research only, so they are out. The pipeline uses two models from OpenCV Zoo (pinned revision, SHA-256 checked):
**YuNet** (MIT, 230 KB) to detect faces and their five landmarks, and **SFace** (Apache 2.0, 39 MB) to embed each
face, aligned onto the 112 × 112 five-point template, into 128 dimensions; two faces are the same person from a
cosine similarity of 0.363 (OpenCV's threshold). Code: `crates/ai/src/faces.rs`.

Measured read-only on the same real library (12,851 photos decoded with the long side at 960 px; aggregates only,
nothing kept):

- **Cost**: detection 7.0 ms and recognition 0.9 ms per photo on 4 threads; decoding (61 ms) dominates, so faces
  should share the decoding pass of the search index. The whole library took 15 minutes.
- **Detection**: 1,763 faces in 1,168 photos (9 %; the library holds many screenshots and downloads); 486 faces are
  smaller than 40 px and are not recognised.
- **Consistency**: the same face found again at 70 % size matched itself 98.3 % of the time (mean cosine 0.90).
- **Bursts**: single-face photos taken within 5 seconds of each other matched 85.9 % of the time (198 pairs; some
  bursts do change person).
- **Far apart**: single-face photos taken more than a year apart matched 7.6 % of the time (3,000 pairs): an upper
  bound on false matches, since the same people recur in a family library.
- **Grouping**: 1,277 recognisable faces form 257 groups at the same threshold, 19 of them with 10 faces or more
  (the four largest: 248, 166, 138, 106) and 168 single faces.
