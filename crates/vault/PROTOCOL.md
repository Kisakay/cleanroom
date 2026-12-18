# Cleanroom vault, format 1

An encrypted library. On disk there is only ciphertext; the plaintext library exists as a FUSE file system mounted
under `$XDG_RUNTIME_DIR` (a tmpfs), whose pages live in the kernel's page cache, in RAM. Files are encrypted in
independent 4 KiB blocks, so a 20 GB video played from the middle decrypts only the blocks being read, and SQLite
rewrites only the pages it changes. Nothing is ever decrypted to a file on disk, not even partly.

This document is the specification. Every security property listed under [Properties](#properties) names the test
that checks it.

## Primitives

| Use | Primitive | Why |
|---|---|---|
| Master secret | BIP-39, 24 English words (256 bits of entropy, 8-bit checksum) | Writable on paper, checksummed, a standard wordlist |
| Key derivation | HKDF-SHA-512 (RFC 5869) | Standard extract-and-expand with domain separation by `info` |
| Passphrase (optional, day-to-day) | Argon2id (RFC 9106), 256 MiB, 3 passes, 4 lanes | Memory-hard work factor: each guess costs 256 MiB and about a second |
| File content and key slots | XChaCha20-Poly1305 | 192-bit random nonces: no nonce bookkeeping and no birthday limit, even after billions of block writes (AES-GCM's 96-bit random nonces would cap one key at 2^32 writes) |
| File names | AES-256-SIV (RFC 5297) | Deterministic, so a name can be looked up, yet misuse-resistant; one IV per directory |
| Header integrity | HMAC-SHA-512 | Authenticates the slots and the public key once unlocked |
| Post-quantum key encapsulation | X-Wing (draft-connolly-cfrg-xwing-kem): ML-KEM-768 (FIPS 203) + X25519 | Hybrid: secure as long as either ML-KEM or X25519 holds; the IETF combiner, not a homemade one |

**Where post-quantum cryptography matters.** Everything that is symmetric (content, names, slots) uses 256-bit keys:
Grover's algorithm halves that to 128 bits of quantum security, which is the target, so the symmetric part is
already post-quantum. What a quantum computer breaks is public-key cryptography, and the vault has one public-key
use: the **sealed inbox**, which lets the server keep importing photos while the vault is locked. Files are
encrypted to the vault's X-Wing public key; only the master key can open them. Harvest-now-decrypt-later attacks on
those files need to break ML-KEM-768 as well as X25519.

## Keys

```
words (24)  ──BIP-39──▶  E (32 bytes)
E           ──HKDF(salt = "cleanroom-vault-1" ‖ volume_id, info = "recovery slot")──▶  KEK_recovery
passphrase  ──Argon2id(salt, 256 MiB, t = 3, p = 4)──▶ HKDF(info = "passphrase slot") ──▶  KEK_passphrase

VK: 32 random bytes, the volume key, wrapped once per slot:
slot = XChaCha20-Poly1305(KEK, nonce (24 random), AD = "cleanroom-vault-1 slot" ‖ volume_id ‖ kind, VK)

HKDF-SHA-512(salt = volume_id, IKM = VK):
  "content"     → K_content (32)   XChaCha20-Poly1305 key for every file block
  "names"       → K_names   (64)   AES-256-SIV key
  "header mac"  → K_header  (64)   HMAC-SHA-512 key
  "x-wing seed" → S_kem     (32)   X-Wing decapsulation key; its public key (1216 bytes) is in the header
  "manifest"    → K_manifest (32)  XChaCha20-Poly1305 key of the manifest
```

The words are the master key: they unlock the vault on their own, and they are shown once, when the vault is
created. A passphrase slot is optional and can be added, changed or removed with the vault unlocked; losing the
passphrase loses nothing as long as the words are kept. Changing slots never re-encrypts data.

## Layout

```
<vault>/
  vault.cleanroom        header (JSON, below)
  data/                  the encrypted tree
    .cleanroom.diriv     16 random bytes, the directory's name IV
    <encrypted name>     a file or a directory
    cr.long.<hash>       a name too long for the file system ...
    cr.long.<hash>.name  ... and its full encrypted name
  inbox/<id>.sealed      files imported while locked
  manifest.cleanroom     what every file should be (below)
  lease.json             which machine has the vault mounted (below), while it is mounted
```

### Header

```json
{
  "format": 1,
  "volume_id": "<16 bytes, base64>",
  "kem_public": "<X-Wing encapsulation key, 1216 bytes, base64>",
  "slots": [
    {"kind": "recovery", "nonce": "...", "wrapped": "..."},
    {"kind": "passphrase", "salt": "...", "memory_kib": 262144, "passes": 3, "lanes": 4, "nonce": "...", "wrapped": "..."}
  ],
  "mac": "<HMAC-SHA-512(K_header, the header serialised with an empty mac), base64>"
}
```

After a slot unwraps VK, the MAC is checked and the public key is checked against the one derived from S_kem; a
mismatch refuses to mount.

### File content

```
file   = "" (empty file) | magic "CRV1" ‖ file_id (16 random bytes) ‖ block*
block  = nonce (24 random bytes) ‖ XChaCha20-Poly1305(K_content, nonce, AD = file_id ‖ u64be(index), plaintext) 
```

Plaintext blocks are 4096 bytes except the last, which is 1 to 4096 bytes. A block costs 40 bytes more than its
plaintext (1 %). The plaintext size follows from the ciphertext size; a ciphertext whose last block would be
shorter than 41 bytes is invalid. Each write draws a fresh nonce, so rewriting a block never reuses one.

### Names

Each directory holds 16 random bytes in `.cleanroom.diriv`. A name is padded to a multiple of 32 bytes (PKCS#7
style; names are therefore not leaked to the byte), encrypted with AES-256-SIV(K_names, AD = diriv), and encoded in
unpadded base64url. When the result exceeds 255 bytes, the entry is stored as `cr.long.<base64url(SHA-256(encoded))>`
with the encoded name in a sibling `.name` file. Renaming a file re-encrypts its name only; its content is not bound
to its path and is not rewritten.

### Sealed inbox

```
sealed = magic "CRS1" ‖ X-Wing ciphertext (1120) ‖ nonce (24) ‖ u32be(len) ‖ AEAD(K_file, nonce, AD = "meta", meta JSON)
         ‖ file_id (16) ‖ block*
K_file = HKDF-SHA-512(salt = X-Wing ciphertext, IKM = shared secret, info = "cleanroom-vault-1 inbox")
```

`meta` holds the destination path inside the library. The blocks follow the content format with K_file in place of
K_content. On the next unlock, each sealed file is decrypted into the library (through the mount, so re-encrypted
under K_content) and removed.

### Manifest

The storage may belong to someone else (a NAS, a network share). Block authentication alone does not stop it from
serving a file swapped for another, cut at a block boundary, added, or rolled back to an older version of itself.
The manifest lists, for every file under `data/` (by stored path), its random id and plaintext size:

```
manifest.cleanroom = "CRM1" ‖ nonce (24 random) ‖ XChaCha20-Poly1305(K_manifest, nonce,
                     AD = "cleanroom-vault-1 manifest" ‖ volume_id, JSON)
JSON = {"counter": n, "clean": bool, "complete": bool,
        "files": {"<stored path>": {"id": "<hex>", "size": n, "state": "<hex, tracked files only>"}}}
```

A file rewritten in place (cut, or a full block sealed again; the catalogue and its WAL, not photos, which are
written once) becomes **tracked**: `state = SHA-256(id ‖ u64be(block count) ‖ nonce₀ ‖ nonce₁ ‖ …)`. Since every
write draws a fresh nonce, the nonce list names the exact version of the file. While mounted, the nonce list of a
tracked file is kept in memory, updated on every write, and every block read must carry the nonce listed for it.

A file is checked when it is first opened in a session: its id and size must match its entry, and a tracked file's
nonces must sum to its state. A file without an entry is refused once the manifest is `complete` (always, except
while a manifest is first built for a vault made before manifests). A refused file fails to open (`EIO`) and the
daemon logs why. Files listed but gone or resized are also reported right after mounting, from one `stat` each.

The manifest is saved (counter + 1) when the vault is mounted (`clean = false`), every 5 seconds while something
changed, and on unmount (`clean = true`). After each save, the counter is written to this machine's own disk:
`$XDG_STATE_HOME/cleanroom/vaults/<volume id>` (the **anchor**), which the storage cannot touch. Mounting refuses a
manifest whose counter is below the anchor, or a missing manifest when an anchor exists: the storage served an older
state of the whole vault. Restoring an older copy on purpose: `CLEANROOM_VAULT_ACCEPT_ROLLBACK=1` for that mount.

After a session that did not end (`clean = false`: a crash, a power cut), files written after the last save differ
from the manifest without any attack; differences found in the next session are then recorded and logged, not
refused, since a crash and a rollback look the same.

### Lease

One machine at a time may mount a vault, even when two machines see the same share; file locks are not reliable
over NFS or SMB. The holder writes `lease.json` = `{"holder": <random>, "host", "pid", "renewed": <unix seconds>}`,
waits 2 seconds, and reads it back: if another machine wrote in between, it gives up. It renews the lease every 20
seconds and removes it on unmount. A lease not renewed for 2 minutes is stale and may be taken over (its holder
stopped without unmounting). A holder that finds someone else's lease when renewing (it was frozen for longer than
that) turns its mount read-only (`EROFS`) at once. The lease is not secret and not authenticated: whoever controls
the storage can always deny service, but two machines never write the same vault together. The clocks of the
machines are compared, so they should agree within a minute.

## Processes

The mount is served by a process of its own, which alone holds the keys. A program must not use a FUSE file
system it serves itself: SQLite maps its WAL index with `mmap`, and a page fault on the mount then waits, with the
process's memory lock held, for a reply the same process has to produce. `cleanroomd --vault` therefore starts
`cleanroomd --vault-daemon`, sends it the words or the passphrase as one JSON line on a pipe, and only uses the
mount point. The daemon unlocks, mounts, imports the sealed files and answers; the line `lock`, or the end of its
input when the server dies, unmounts it. `cleanroom vault mount` is such a process too: other programs use its
mount.

## Keys in memory

The unwrapped keys live in one page locked with `mlock` (never swapped) and are zeroised when the vault is
closed. The process marks itself non-dumpable and sets a zero core size, so a crash does not write the keys to
disk. The mount point is under `$XDG_RUNTIME_DIR`, a tmpfs, mode 0700, mounted without `allow_other`, so only the
owner (and root) sees the plaintext. Temporary files (video frames for thumbnails) go to `$XDG_RUNTIME_DIR` too,
never to `/tmp`, which may be on disk. The page cache holding plaintext pages is RAM; on a machine with swap on a
disk partition, use encrypted swap (zram, as on the reference machine, never reaches the disk).

## Threat model

**Protected against**: someone who gets the disk, a backup or a copy of the vault while it is not mounted (stolen
laptop, cloud backup, disposed drive), now or with a quantum computer later. They learn neither content nor names.

**What they do learn**: the number of files and directories and the shape of the tree; each file's size (the last
block is not padded); name lengths to within 32 bytes; modification times.

**Integrity**: changing, reordering, or moving a block between files is detected (the read fails). With the
manifest, so are swapping two files, cutting a file at a block boundary, adding a file, rolling back a file that is
rewritten in place (the catalogue) or any one of its blocks, and rolling back the whole vault. Not detected: rolling
back a file written once to an older version of itself (it has none), or a change made between the last save of the
manifest and a crash (see "Manifest"). Removing a file is reported when the vault is mounted, and the file is gone.
Someone who can write to the disk of the machine that mounts the vault can also replace the program itself, which
no file format defends against.

**Not protected against**: someone who controls the running machine while the vault is mounted (root, malware in
your session), and someone who has the 24 words.

## Properties

| Property | Test |
|---|---|
| The words round-trip and a mistyped word is refused (checksum) | `keys::tests::words_round_trip_and_checksum` |
| BIP-39 matches the reference vectors | `keys::tests::bip39_reference_vector` |
| The derivation is stable across versions, and matches an independent implementation (the frozen vectors in `tests/derivation.txt` were recomputed with Python's `hmac` and the reference `argon2` tool) | `keys::tests::derivation_is_frozen` |
| Words and passphrase both open the vault; a wrong one is refused | `tests/vault.rs::both_slots_open_and_wrong_ones_do_not` |
| A changed header (slot, public key) refuses to unlock | `tests/vault.rs::a_tampered_header_is_refused` |
| Files swapped, cut at a block boundary, or added on the storage are refused | `tests/integrity.rs::swapped_cut_and_unknown_files_are_refused` |
| An older version of a file rewritten in place is refused | `tests/integrity.rs::an_older_version_of_a_rewritten_file_is_refused` |
| An older or missing manifest refuses to mount | `tests/integrity.rs::an_older_or_missing_manifest_is_refused` |
| A second mount is refused while the lease is held; a stale lease is taken over | `tests/integrity.rs::a_second_mount_is_refused_while_the_first_holds_the_lease`, `a_stale_lease_is_taken_over` |
| A mount whose lease was taken over turns read-only | `tests/integrity.rs::losing_the_lease_makes_the_mount_read_only` |
| All of it on a real network share, with timings | `tests/network.rs` (`CLEANROOM_VAULT_NETWORK_DIR=<share>`) |
| Random reads and writes at any offset match a plaintext model | `tests/content.rs::random_reads_and_writes_match_a_model` |
| One flipped bit anywhere in a block fails the read | `tests/content.rs::every_flipped_bit_is_caught` |
| Blocks reordered or moved between files fail | `tests/content.rs::moved_blocks_are_caught` |
| Rewriting a block never reuses a nonce | `tests/content.rs::rewrites_draw_new_nonces` |
| Names round-trip, hide their length to 32 bytes, and long names work | `names::tests` |
| Sealed files open only with the vault's key | `tests/inbox.rs` |
| No plaintext reaches the vault directory | `tests/mount.rs::no_plaintext_on_disk` |
| SQLite works on the mount; a video read from its middle decrypts only those blocks (382 of 16384 for 1 MiB at 40 MiB of a 64 MiB file, the kernel's read-ahead included) | `tests/mount.rs` |
| The server starts sealed, refuses a wrong key, serves the library once unlocked, unmounts on lock and on exit, and the vault directory never holds a readable file | `crates/server/tests/vault.rs` (runs the real binary) |
