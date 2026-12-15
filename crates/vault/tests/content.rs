//! File content: random access against a plaintext model, and tampering.

use cleanroom_vault::content::{cipher_size, Content, BLOCK, HEAD, OVERHEAD};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;

const KEY: [u8; 32] = [42; 32];

fn file(dir: &tempfile::TempDir, name: &str) -> File {
    OpenOptions::new().read(true).write(true).create(true).truncate(true).open(dir.path().join(name)).unwrap()
}

#[test]
fn random_reads_and_writes_match_a_model() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(&dir, "model");
    let content = Content::new(&KEY, &f, 0);
    let mut model: Vec<u8> = Vec::new();
    let mut rng = fastrand::Rng::with_seed(7);
    for step in 0..600 {
        match rng.u8(0..10) {
            0..=4 => {
                // Writes inside, across block edges, at the end and past it.
                let offset = rng.u64(0..=model.len() as u64 + 3 * BLOCK);
                let len = [1, 7, 4095, 4096, 4097, 10_000, 70_000][rng.usize(0..7)];
                let data: Vec<u8> = (0..len).map(|_| rng.u8(..)).collect();
                content.write(offset, &data).unwrap();
                let end = offset as usize + len;
                if model.len() < end {
                    model.resize(end, 0);
                }
                model[offset as usize..end].copy_from_slice(&data);
            }
            5..=7 => {
                let offset = rng.u64(0..=model.len() as u64 + 10);
                let len = rng.usize(0..20_000);
                let got = content.read(offset, len).unwrap();
                let start = (offset as usize).min(model.len());
                let end = (start + len).min(model.len());
                assert_eq!(got, model[start..end], "step {step}: read {len} at {offset}");
            }
            _ => {
                let target = match rng.u8(0..4) {
                    0 => 0,
                    1 => (model.len() as u64 / BLOCK) * BLOCK,
                    _ => rng.u64(0..=model.len() as u64 + 2 * BLOCK),
                };
                content.truncate(target).unwrap();
                model.resize(target as usize, 0);
            }
        }
        assert_eq!(content.len().unwrap(), model.len() as u64, "step {step}");
        assert_eq!(f.metadata().unwrap().len(), cipher_size(model.len() as u64), "step {step}");
    }
    assert_eq!(content.read(0, model.len() + 1).unwrap(), model);
}

#[test]
fn the_ciphertext_does_not_contain_the_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(&dir, "plain");
    let marker = b"CLEANROOM-PLAINTEXT-MARKER-0123456789".repeat(300);
    Content::new(&KEY, &f, 0).write(0, &marker).unwrap();
    let raw = std::fs::read(dir.path().join("plain")).unwrap();
    assert!(!raw.windows(16).any(|w| marker.windows(16).take(64).any(|m| m == w)));
}

#[test]
fn every_flipped_bit_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(&dir, "bits");
    let content = Content::new(&KEY, &f, 0);
    let data: Vec<u8> = (0..(BLOCK + 100) as usize).map(|i| i as u8).collect();
    content.write(0, &data).unwrap();
    let len = f.metadata().unwrap().len();
    // Every byte of the file (header, nonces, ciphertext, tags), three bits of some.
    for position in 0..len {
        let bits: &[u8] = if position < HEAD + 64 || position % 97 == 0 { &[0, 3, 7] } else { &[0] };
        for bit in bits {
            let mut byte = [0u8];
            f.read_exact_at(&mut byte, position).unwrap();
            f.write_all_at(&[byte[0] ^ (1 << bit)], position).unwrap();
            assert!(content.read(0, data.len()).is_err(), "bit {bit} of byte {position} went unnoticed");
            f.write_all_at(&byte, position).unwrap();
        }
    }
    assert_eq!(content.read(0, data.len()).unwrap(), data);
}

#[test]
fn moved_blocks_are_caught() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (file(&dir, "a"), file(&dir, "b"));
    let data = vec![1u8; 3 * BLOCK as usize];
    Content::new(&KEY, &a, 0).write(0, &data).unwrap();
    Content::new(&KEY, &b, 0).write(0, &data).unwrap();
    let slot = (BLOCK + OVERHEAD) as usize;
    let read = |f: &File, at: u64| {
        let mut buf = vec![0u8; slot];
        f.read_exact_at(&mut buf, HEAD + at * slot as u64).unwrap();
        buf
    };
    // Blocks 0 and 1 of the same file swapped.
    let (zero, one) = (read(&a, 0), read(&a, 1));
    a.write_all_at(&one, HEAD).unwrap();
    a.write_all_at(&zero, HEAD + slot as u64).unwrap();
    assert!(Content::new(&KEY, &a, 0).read(0, BLOCK as usize).is_err());
    assert!(Content::new(&KEY, &a, 0).read(BLOCK, BLOCK as usize).is_err());
    // Block 2 of b in place of block 2 of a: same index, other file.
    a.write_all_at(&read(&b, 2), HEAD + 2 * slot as u64).unwrap();
    assert!(Content::new(&KEY, &a, 0).read(2 * BLOCK, BLOCK as usize).is_err());
    // The wrong key.
    assert!(Content::new(&[1; 32], &b, 0).read(0, 10).is_err());
}

#[test]
fn rewrites_draw_new_nonces() {
    let dir = tempfile::tempdir().unwrap();
    let f = file(&dir, "nonces");
    let content = Content::new(&KEY, &f, 0);
    let mut seen = std::collections::HashSet::new();
    for _ in 0..200 {
        content.write(0, b"the same bytes every time").unwrap();
        let mut nonce = [0u8; 24];
        f.read_exact_at(&mut nonce, HEAD).unwrap();
        assert!(seen.insert(nonce), "a nonce came back");
    }
}
