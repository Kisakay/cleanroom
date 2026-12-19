# Cleanroom roadmap

This is the plan for the next major version of Cleanroom. Work happens on the `next` branch; `main` stays the
current stable release (3.0).

Four goals, in the order they are built:

1. **Client/server**: run Cleanroom as a server with precise authentication, connect clients to the remote of your
   choice, manage everything from a web dashboard, and store the catalogue in SQLite or PostgreSQL.
2. **Albums**: sorting, covers, smart albums and automatic event albums.
3. **Local AI search and filters**: find photos by describing them ("dog on a beach at sunset") and filter by
   content, with a model that runs on your own machine.
4. **Face recognition**: group the people in your photos, name them, and browse by person.

The same principle as today applies to all of them: **nothing leaves your computer**. AI models run locally, are
downloaded only when you turn a feature on, and all derived data (embeddings, faces, people) lives in the library
catalogue, where you can delete it.

The server comes first because every later feature needs a user interface. Building albums, search and faces
directly on top of an API means building each of them once, not once for the desktop app and again for the website.

---

## Where we start

- `src/core` (sorting, catalogue, media, imaging, migrations) has no dependency on the user interface. It is already
  used by two front-ends: the egui desktop app (`src/ui`) and the command line (`src/cli.rs`).
- The catalogue is SQLite (`.cleanroom/catalogue.sqlite`) and already holds `media`, `albums`, `album_items`, tags,
  captions, ratings and favourites.
- Long tasks run in background threads with progress callbacks, cancel and pause (`TaskRunner`, `SorterOptions`).
- Library upgrades are automatic and tested (`src/core/migrate.rs`), which is the model for the schema changes below.

---

## Phase 0: foundations

Groundwork that every later phase relies on.

Progress on `next`: Cargo workspace, versioned schema, async store on SQLite and PostgreSQL, `axum` server, job
queue with priorities, pause, cancel and persistent history, and live events over SSE are done. Remaining: moving
the engine operations to async one by one.

Phase 1 progress on `next`: accounts (Argon2id), opt-in TOTP, hybrid Ed25519 + SLH-DSA device keys with one-time
challenges, scoped sessions on every route, sign-in lockout and the audit log are done, and so is HTTPS: TLS 1.3 only, with
X25519MLKEM768 negotiated (checked with OpenSSL 3.5), provided or self-signed certificates, network binding only
with TLS, security headers, and a one-time setup code for the owner account. The client side is done too: `cleanroom remote add|list|use|remove`,
`setup`, `login`, `logout` and `server status|jobs|import|verify`, with certificate pinning and device keys in the
system keyring. Roles are done as well: administrators create admin (owner only), member and guest accounts,
disable and re-enable them (sessions end at once), and everyone can change their password (other sessions end).
The web dashboard has started too: Leptos (chosen over Dioxus, whose current release is an alpha, and over egui on
WebAssembly, whose canvas rendering is poor for accessibility), served by `cleanroomd --web`, with sign-in
(password and TOTP), library counters, live job progress over SSE, a job launcher (import, integrity check,
near-duplicate scan), the gallery, albums and share links, near-duplicate review side by side, a storage
breakdown (by kind, year and camera), and an administration page (accounts, devices, audit log); checked in
headless Chromium. The desktop app has a Servers page (add and trust a server, choose the active one, sign in and
enrol the computer, see its library and jobs, start jobs, open the dashboard), sharing `remotes.json` and the keys
with the CLI and tested through its accessibility tree with egui_kittest, and a Remote page that browses the server's
library (timeline, AI search, content filters, albums, people, viewer with favourites and ratings). Remaining: the
active remote in the tray menu, and organising (albums, people) from the Remote page.

- **Cargo workspace.** Split the crate into `cleanroom-core` (engine, no UI), `cleanroom-server`, `cleanroom-cli`
  and `cleanroom-desktop`. The core stays a plain library that the other three call.
- **Versioned schema migrations.** Replace the scattered `CREATE TABLE IF NOT EXISTS` calls with numbered migrations
  (`schema_version` in `settings`), each one tested on a library created by the previous version.
- **Job queue.** One background job system in the core, with priorities, throttling (CPU threads and disk MB/s),
  persistence, so that indexing survives a restart, and progress events. Imports, verification, thumbnails, AI
  indexing and face detection all become jobs.
- **Storage layer.** Every catalogue access goes through repository traits instead of raw SQLite calls, so that a
  PostgreSQL backend can be added in phase 1 without touching the engine.
- **Event stream.** The core publishes events (job progress, library changed, device detected) that any front-end can
  subscribe to. Today these go straight to the egui window.

Done when: the desktop app and the CLI run unchanged on top of the workspace, and all existing tests pass.

---

## Phase 1: client/server and web interface

Cleanroom runs as a **server** (`cleanroomd`) that owns the library. Clients talk to it over HTTP.

### Server

- A long-running daemon: the system-tray process becomes the server, or it runs headless (`cleanroomd`), for
  example on a NAS or a home server.
- **REST API** (JSON) for everything the app does today: libraries, media and thumbnails, search and filters,
  albums, tags, imports, duplicate review, storage, tools and jobs. Documented with an OpenAPI description.
- **Live updates** over Server-Sent Events or WebSocket: job progress, "library changed", "device detected".
- **Media streaming**: thumbnails, full-size images with HTTP range requests, video, and HEIC converted on the fly.
- **Uploads** from the browser go to the library inbox and are imported like any other source. This lets a phone add
  photos through the website.

### Authentication and access control

- **Local-only by default**: listens on `127.0.0.1`. Network access is an explicit setting, and requires TLS
  (built in with a provided certificate, or behind a reverse proxy, documented for Caddy and nginx).
- **Accounts**: the first run creates the owner account. Passwords are hashed with **Argon2id** (memory-hard
  parameters tuned on the server at setup). **TOTP** two-factor authentication is **opt-in** per account, with
  recovery codes.
- **Post-quantum device keys (FIPS 205, SLH-DSA)**: when a device is enrolled (after a password and, if enabled,
  TOTP sign-in), it generates an SLH-DSA key pair, keeps the private key in the system keyring and registers the
  public key. Later sign-ins are a challenge-response: the server sends a nonce, the device signs it, the server
  verifies the signature and issues a short-lived session token. SLH-DSA signatures are large (several KB) and
  signing is slower than classical schemes, so they are used at sign-in and token renewal only, never on every
  request. The parameter set (small signatures `128s` or fast signing `128f`) is chosen in a spike.
- **Server identity**: the server has its own SLH-DSA key. Clients pin its public key at first connection, in
  addition to the TLS certificate, and the server signs share links and audit-log checkpoints with it.
- **Transport**: TLS through `rustls`, with the hybrid post-quantum key exchange (X25519 + ML-KEM-768, FIPS 203)
  enabled where both sides support it.
- **Per-device credentials**: every client (desktop app, CLI, browser, phone) gets its own token, named after the
  device, with an expiry date and a last-used time. The owner sees all sessions and devices in the dashboard and
  revokes any of them in one click.
- **Scoped tokens**: a token carries explicit permissions (read, upload, organise, delete, admin) and optionally a
  restriction to some libraries or albums. A token for an upload-only phone cannot delete anything.
- **Roles**: owner, admin, member, read-only guest, mapped onto those scopes. Shared links to a single album,
  read-only, with an expiry date and an optional password.
- **Hardening**: rate-limited login, lockout after repeated failures, audit log of sign-ins and destructive actions,
  CSRF protection for the web interface. Later, optional single sign-on through OpenID Connect (for example
  Authelia or Authentik on a home server).
- Destructive actions (delete, clear duplicates, clean sources) keep their confirmations and SHA-256 safety checks
  server-side, whatever the client is.

### Choosing the remote

Clients connect to a server they choose, the way `git` works with remotes.

- A client keeps a list of **named remotes**: `local` (the server on this computer, created automatically) and any
  number of others, for example `home` (`https://photos.example.net`) or `nas` (`https://192.168.1.20:8740`).
- **Desktop app**: a remote picker in the window and the tray menu, with the active remote always visible. Signing in
  to a new remote shows its TLS certificate fingerprint on first connection (trust on first use) and stores the device
  token in the system keyring, never in plain text.
- **CLI**: `cleanroom remote add|list|remove|use <name> <url>`, `cleanroom login <remote>`, and a `--remote <name>`
  option on every command, so scripts can target a specific server.
- Libraries stay where the server runs. A client only sees the libraries its token allows.

### Database: SQLite or PostgreSQL

The server works with either database.

- **SQLite** stays the default: zero setup, one file in the library, perfect for a single computer.
- **PostgreSQL** for a real server: several clients writing at once, larger libraries, proper backups and
  replication, and a database that lives outside the photo disk.
- **How**: the core gets a storage layer (repository traits) instead of calling SQLite directly. Queries are written
  once with `sqlx`, which supports both databases; migrations exist for each, and the whole test suite runs against
  both in CI (PostgreSQL in a container).
- **Moving between them**: `cleanroom db migrate --from sqlite --to postgres` copies a library catalogue to
  PostgreSQL and back, verifying the row counts and every file path afterwards. The photo files themselves never move.
- With PostgreSQL, AI embeddings can use the `pgvector` extension for similarity search (phase 3).

### Web dashboard

- Written in **Rust, compiled to WebAssembly** (Leptos or Dioxus, settled in a spike), served by the server itself,
  with no separate install. A shared `cleanroom-api` crate holds the request and response types, so the server, the
  web front-end, the desktop client and the CLI use the exact same definitions.
- A responsive single-page app. It covers the gallery,
  viewer, search, albums, import with live progress, duplicate review, storage and tools.
- A **dashboard** home page: library size and growth, recent imports, running and queued jobs with live progress,
  duplicates waiting for review, disk space, last backup and integrity check, connected devices and active sessions.
- An **admin** area for the owner: users and roles, devices and tokens, remotes, database (SQLite or PostgreSQL),
  AI models, logs and audit log.
- Installable as a PWA on phones, with an upload screen.
- Light and dark themes using the Cleanroom palette (`docs/BRANDING.md`).

### Desktop app

- The desktop app stays a **native Rust application** and becomes a client of the server (local or remote) through
  the `cleanroom-api` crate. It keeps what a browser cannot do: tray icon, device detection, start at login, and
  running the local server. It stays on egui.

Done when: a library can be fully browsed and managed from a browser on another device, the desktop app and the CLI
connect to a remote chosen by name with a scoped device token, and the full test suite passes on SQLite and
PostgreSQL.

---

## Phase 2: albums

Progress on `next`: the server side is done. Albums are listed by name, newest, oldest, size or a manual order;
items are sorted by date (either way), by name, or by hand; covers; smart albums (saved searches on kind,
rating, favourite, camera, tag and period) that follow the library; and read-only share links (1 to 365 days,
optional Argon2id password with lockout, revocable, only the SHA-256 of the token stored, opening one album and
its thumbnails and nothing else). The web dashboard has its albums pages and the public page of a share link
(`/s/<token>`). Automatic event albums are done too: dated photos are grouped where a day passes without any (or
where a few hours separate two photos more than 200 km apart), stays longer than 16 days are cut at their widest
gap, and groups of 12 photos or more are offered on the Albums page to accept (under the proposed date name or
another) or ignore; a decision is remembered. Albums without a chosen cover show their best-rated, then oldest
photo. The desktop app reads the same albums: smart albums appear in its sidebar with their current size and
content, every album opens in its own order, and adding to or removing an album keeps working on catalogues the
server has upgraded. Remaining: creating smart albums, choosing covers and accepting event suggestions from the
desktop app itself (today from the web dashboard or the API).

What exists today: albums with a name and a set of photos.

- **Sorting albums**: by name, date of the newest or oldest photo, number of items, or a manual order (drag and drop).
- **Sorting inside an album**: by date (oldest or newest first), by name, or a manual order saved per album.
- **Album covers**: chosen by hand or automatic (best-rated or sharpest photo).
- **Smart albums**: saved searches that update by themselves, for example "rating ≥ 4 and camera = X and 2024",
  "tag = holidays", "videos longer than 1 minute". Later, "people = Alice" and "contains: beach".
- **Automatic event albums**: suggested, never forced. Photos are grouped by time gaps and location (trips,
  birthdays, weekends) and offered as albums to accept, rename or ignore.
- **Nested albums or folders** to organise many albums.
- **Export and share**: export an album (folder or ZIP, resized option); with the server, a read-only share link.

Catalogue changes: `albums` gains `sort_mode`, `position`, `cover_path`, `kind` (manual, smart or event), `rules`
(JSON for smart albums) and `parent_id`; `album_items` gains `position`.

---

## Phase 3: local AI search and filters

Find and filter photos by what they show, with a model running on your machine.

Progress on `next`: search in any language and "more like this" work on the server and the web dashboard. The
`cleanroom-ai` crate holds the model manager (pinned files, SHA-256 checked, downloaded on demand into
`~/.local/share/cleanroom/models` or `CLEANROOM_MODELS_DIR`) and the ONNX Runtime embedder; an administrator
installs the model from the dashboard (894 MB), an index job embeds photos decoded from the originals (pausable,
cancellable, resumable; photos that cannot be read are marked and skipped), and vectors live in the catalogue
(`embeddings` table, SQLite and PostgreSQL). Search compares the query with every vector in memory and keeps the
photos well above the query's average (measured on a real library: see `dev/ai-spike`). Content filters: fifteen labels
(people, pets, food, receipts, screenshots...) shown as filters in the gallery, any result list can become an album;
the labels still need checking by eye on real photos. Labels are editable from the Filters page (name, phrases, new
labels of one's own); they are independent (a photo carries every label it clearly stands out for), and any label can
blur its photos (blurred thumbnails and previews come from the server, a click reveals them) and send its photos to
an album, new imports included. A sensitive picture detector (ViT, Apache 2.0, 89 MB) backs the Sensitive label with
an absolute probability. Albums can be locked with a password: their photos then disappear from everywhere else
(gallery, search, filters, people, thumbnails and originals) until the album is unlocked, per account, for 15 minutes.
Remaining: quality filters, video frames, GPU execution, and search in the desktop app. Imports already queue the
indexing of their new photos (at low priority) once the model is installed.

- **Natural-language search**: type "red car", "snow in the mountains" or "birthday cake". Results come from image
  and text embeddings (CLIP-family model), ranked by similarity.
- **Similar photos**: "more like this" from any photo.
- **Content filters**: zero-shot labels shown as filters: people, pets, food, landscapes, documents and receipts,
  screenshots, memes, nature, city, night, and so on. The list can be edited, and any label can become a smart album.
- **Quality filters**: blurry, dark, near-identical bursts. Sharpness is already computed today; it gets a proper
  filter.
- **Optional automatic tags**, suggested and never applied without confirmation.

### How

- **Runtime**: ONNX models through ONNX Runtime (`ort` crate), CPU by default, GPU when available (CUDA, DirectML,
  ROCm). The alternative to evaluate is a pure-Rust runtime (`candle` or `tract`), which avoids shipping a native
  library. Measured in [`dev/ai-spike`](dev/ai-spike/README.md) with CLIP ViT-B/32: ONNX Runtime embeds 52 photos a
  second on 4 cores (about 4 minutes for 13,000 photos from the cached thumbnails), candle 23 with identical results
  and no native library, tract 14; the int8 model is faster but drifts. **Chosen: ONNX Runtime.**
- **Model**: a CLIP or SigLIP image and text model with a permissive licence. A multilingual text encoder is worth
  testing so that search works in any language. **Chosen: multilingual CLIP** (CLIP ViT-B/32 image encoder, MIT,
  with sentence-transformers' multilingual text encoder, Apache 2.0): every French test query found its English
  twin, at CLIP's speed. SigLIP 2 base matched it but indexes 6.7 times slower; it can be offered later as an
  optional higher-quality model. Each model's licence is checked before it is offered, and shown in
  the app.
- **Model manager**: models are downloaded on demand into the user data folder (`~/.local/share/cleanroom/models`),
  checked by SHA-256, and can be removed. No model ships in the binary, and nothing is downloaded unless you enable
  the feature.
- **Index**: one embedding per photo (and one per sampled video frame) stored in the catalogue. Up to a few hundred
  thousand photos, an in-memory cosine search is expected to answer in well under a second; a vector index (for
  example `sqlite-vec`) can come later if needed.
- **Background indexing** as a low-priority job: throttled, pausable, resumable, and run only when the machine is
  idle if you choose so.

Catalogue changes: `embeddings(sha, model, vector BLOB, created)`, `labels(sha, label, score, model)` and
`models(name, version, sha256, licence, enabled)`.

---

## Phase 4: face recognition

Progress on `next`: models chosen and measured. YuNet (MIT) detects faces and their landmarks, SFace (Apache 2.0)
recognises them; InsightFace's models are excluded by their non-commercial licence. `cleanroom-ai` detects, aligns
and embeds faces (8 ms per photo after decoding), and on a real library a face matched itself at another size 98 %
of the time while photos taken years apart matched 7.6 % of the time (details in `dev/ai-spike`). The server stores
faces (relative area, vector) in `faces`, `people` and `face_scans` (SQLite and PostgreSQL): an administrator installs
the face models (39 MB), a faces job scans photos decoded from the originals and attaches each face to the closest
person or a new one; people can be named, merged and hidden, and an administrator can erase every face and person
at once (audited). The web dashboard has a People page and a Faces card. Remaining: checking the grouping on real
photos, a person filter in search and smart albums, unknown-face review, and faces in the desktop app.

Group the people in your library, name them, and use them everywhere: filters, smart albums, search.

- **Detection**: find faces in every photo, with bounding box, landmarks and quality score. Tiny, blurred or
  profile faces are ignored for recognition.
- **Recognition**: one embedding per face, then clustering into people. Clustering is incremental, so new imports
  join existing people without recomputing everything.
- **People view**: unnamed clusters to name, merge, split, or mark as "not a person" or "ignore". Then a page per
  person, and "people = …" in search and smart albums.
- **Corrections are learnt**: confirmed and rejected faces steer future assignments.
- **Privacy**: off by default. When enabled, everything stays in the catalogue. One switch deletes all face data,
  and it is never exported unless you ask.

### How

- Same runtime and model manager as phase 3.
- **Models**: a light face detector and a face-embedding model, both with licences that allow redistribution and
  commercial use. Several popular face models are restricted to non-commercial research and are excluded.
  Candidates come from the OpenCV model zoo; their licences are checked before adoption.
- **Clustering**: density-based or graph-based (for example Chinese Whispers) on cosine distance, with a tunable
  threshold.

Catalogue changes: `faces(id, sha, box, landmarks, quality, embedding BLOB, person_id, state)` and
`people(id, name, cover_face_id, hidden)`.

## Android app

Done on `next`: a native app (Kotlin, Jetpack Compose; Rust through plain JNI for TLS, device keys and uploads).
Pairing with the certificate fingerprint checked by eye, timeline, albums (with their passwords), viewer, map,
backup of the phone's photos and videos (by SHA-256, only what the server lacks, by itself on Wi-Fi) and freeing
space once the server confirms, video playback, search, people and favourites, sharing photos and videos from other
apps into the library, and updates published by the server (checked by SHA-256, installed by Android's package
installer). Tried end to end on an emulator and a phone over WireGuard. Remaining: a release key of its own.

## Map

Done on `next`: a Map page places photos by their EXIF GPS coordinates on an OpenStreetMap map. Points are groups of
photos taken nearby, regrouped at each zoom level, with the newest photo as thumbnail and the count; a point opens
its photos in the viewer. Photos of locked albums are left out. The dashboard and the phone get their tiles from
the server (`/api/v1/tiles`), which fetches each one once from OpenStreetMap or from `$CLEANROOM_MAP_TILES`, keeps
it on disk (offline afterwards) and refreshes it after 30 days: the tile server never sees the devices or the
areas they look at. The desktop app's map is a page opened in the browser, after a warning, with OpenStreetMap's
tiles. Remaining: that page through a server when one is in use.

## Encrypted vault

Done on `next`: a library can be kept in a vault whose only plaintext is a FUSE mount in RAM. A 24-word BIP-39
master key, an optional Argon2id passphrase, XChaCha20-Poly1305 4 KiB blocks (random access, SQLite and videos read
from the middle), AES-256-SIV names, an HMAC-authenticated header, and a sealed inbox encrypted to an X-Wing
(ML-KEM-768 + X25519) public key so imports keep working while locked. The keys and the mount live in a daemon
process of their own. `cleanroomd --vault` starts sealed and is unlocked from the dashboard; `cleanroom vault`
creates, mounts, seals and changes the passphrase. Specification and proofs: `crates/vault/PROTOCOL.md`.
A vault can live on a network share (NAS, NFS, SMB, sshfs): a lease keeps it to one machine at a time, and an
authenticated manifest, anchored on the machine's own disk, refuses files swapped, cut, added or rolled back and
an older state of the whole vault. FUSE's write-back cache gathers SQLite's small writes: over a VPN link of a few
MB/s, 5,000 catalogue rows take 40 seconds instead of 11 minutes (`tests/network.rs` measures any share).
Remaining: the desktop app opening a vault, moving an existing library into a vault from the app, and the phone
import sealing files while the vault is locked.

---

## Decisions

Decided:

| Topic | Decision |
|---|---|
| Desktop app | Stays a native Rust app on egui, client of the server, with tray, devices and the local server. GPUI was considered and rejected: no gain that matters for a gallery, a full rewrite, a less stable API and younger Windows support |
| Web front-end | Rust compiled to WebAssembly with Leptos 0.8 (real DOM, accessible, about 350 KB of WebAssembly), types shared with the server through `cleanroom-api` |
| Passwords | Argon2id |
| Device and server authentication | Hybrid Ed25519 + SLH-DSA-SHA2-128s (FIPS 205) challenge-response, short-lived session tokens. Both signatures must verify: the `slh-dsa` crate has not been independently audited, so Ed25519 keeps sign-in secure meanwhile |
| SLH-DSA parameter set | `128s`. Measured (release build, desktop CPU): 134 ms to sign a sign-in on the device, 0.2 ms to verify on the server, 7.9 KB per signature, 18 ms to create a key. Signing happens once an hour per device, so the slower but smaller `s` set is the better trade-off |
| Two-factor authentication | TOTP, opt-in |
| AI runtime | Chosen on measured trade-offs (see the AI spike) |
| Engine model | Asynchronous: `tokio`, `sqlx` (SQLite and PostgreSQL with the same queries), `axum` server; disk and CPU-heavy work runs on blocking threads |
| Migration path | The async store and server are built next to the current engine; engine operations move over one at a time, each with its tests, until the synchronous engine is gone. `sqlx` 0.9 and `rusqlite` 0.37 share the same bundled SQLite, so both run side by side meanwhile |

Still open:

| Question | Options | Leaning |
|---|---|---|
| Multi-user | One owner only, or several accounts sharing a library | Owner plus scoped device tokens first; roles next |

---

## Spikes before committing

Short experiments, each ending with a written result in this file:

1. **Server skeleton**: axum + SSE serving thumbnails and a paged media list from an existing library; measure
   gallery scroll performance in a browser on a 20,000-photo library.
2. **AI runtime and search**: index the same 10,000 photos with the same CLIP-family model through ONNX Runtime
   (`ort`) and through a pure-Rust runtime (`candle`, `tract`). Compare, on CPU and, where available, GPU: photos per
   second, peak memory, binary and download size, cold-start time, platform support (Windows, Linux, NixOS), how
   models are packaged, and search quality on 20 typed queries. The runtime is chosen from these numbers.
3. **Authentication**: Argon2id parameters, SLH-DSA sign and verify times for `128s` and `128f` on a desktop and a
   phone (WebAssembly), the maturity of the Rust implementations, and the hybrid ML-KEM TLS handshake in `rustls`.
4. **PostgreSQL**: port the catalogue queries to `sqlx`, run the current test suite against PostgreSQL, and copy a real
   library catalogue (about 70,000 import records) from SQLite and back; measure query speed for the gallery and
   import paths.
5. **Faces**: detection + embedding + clustering on a family library; measure the precision of the clusters and the
   time per photo.

---

## Non-goals

- Cloud sync or a hosted service. Remote access means your own server.
- Uploading photos or metadata to any third-party AI service.
- Editing photos beyond lossless rotation and metadata fixes.
