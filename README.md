<p align="center">
  <img src="docs/assets/logo.svg" alt="Cleanroom" width="360">
</p>

<p align="center"><strong>A private photo and video library that sorts itself, without your files ever leaving your computer.</strong></p>

<p align="center">
  <a href="https://github.com/Kisakay/cleanroom/releases/latest">Download</a> ·
  <a href="https://cleanroom.v.bzh/">Website</a> ·
  <a href="#command-line">CLI</a> ·
  <a href="LICENSE">MIT licence</a>
</p>

---

Cleanroom is a local gallery and sorter for photos and videos. Point it at folders, SD cards, phones or
Google Takeout archives: it copies every unique item into a tidy `year/month` library, sets aside duplicates and
near-duplicates, keeps the best version of each shot, and gives you a fast gallery to browse the result.

Everything happens on your machine. There is no account, no cloud and no telemetry, and your source folders are
never modified unless you explicitly ask Cleanroom to clean them up.

Cleanroom is a single self-contained Rust binary for Windows and Linux. Nothing else is required; if `ffmpeg` is
installed, it adds video previews, video duplicate detection and HEIC/AVIF decoding.

## Features

**Import from anywhere**
- Folders, SD cards, USB drives and phones (MTP, through gvfs on Linux). When a device with a `DCIM` folder is
  plugged in, Cleanroom offers to import it.
- ZIP, TGZ, TAR.GZ and TAR archives, including Google Takeout exports, read without being modified.
  Password-protected ZIPs (ZipCrypto and AES) are supported.
- Dates are taken from EXIF, Google Photos JSON sidecars, video metadata, the file name, then a `YYYY/MM` path.
- Dry runs (*simulate*) show what would be copied and how much space it needs, without touching anything.
- Imports can be paused and resumed, and an interrupted import picks up where it stopped.
- Optional folder watching: new files in a source folder are imported automatically once they are stable.

**Duplicate detection**
- Exact duplicates by SHA-256 of the whole file, so renamed copies are recognised.
- Same pixels in another format (PNG, TIFF, BMP…) or with edited metadata.
- Same shot, matched by capture time to the second (or better), camera, and a visual check.
- Visually identical copies that were recompressed or resized (messaging apps, exports), including videos when
  `ffmpeg` is available.
- Three sensitivity levels: `exact`, `normal` (default) and `large`.
- Bursts, photos taken at different moments and very uniform images are never merged; RAW files are only matched
  when identical. When a better version of a photo arrives later, it takes the place of the old one.

**Gallery**
- Chronological timeline with search (file name, camera, tag, caption or date such as `2023-05`).
- Filters, favourites, star ratings, tags, captions, albums and smart collections (screenshots, bursts, possibly
  blurry, undated, large files, "on this day"…).
- Full-screen viewer with zoom, slideshow, shooting information and lossless JPEG rotation.
- Export to a folder or ZIP (optionally resized for sharing), side-by-side comparison, and a map of geotagged photos.

**Library maintenance**
- Deduplication review for an existing library: analyse, compare pairs side by side, apply, and undo.
- Storage statistics, hard-link compaction of identical duplicates, cache cleanup, and source cleanup.
- Integrity checks, re-organisation (`year/month`, `year/month/day`, `year`, `camera/year/month`), date fixing
  for undated photos, merging another Cleanroom library, and incremental verified backups.
- Runs in the system tray, with optional start at login, daily backup and a rolling integrity check that rereads every file once a month.
- Everything is also available from a [command line](#command-line).

## Screenshots

<!-- Screenshots will go here once they are captured. Store them in docs/assets/screenshots/
     (for example gallery.png, import.png, dedupe-review.png, storage.png) and reference them from this section. -->

Screenshots are coming soon.

## Install

### Prebuilt binaries

Download the archive for your platform from the
[latest release](https://github.com/Kisakay/cleanroom/releases/latest) and extract it completely.

- **Windows 10/11**: double-click `cleanroom.exe`.
- **Linux**: run `./run-linux.sh` (or open `Cleanroom.desktop`). The launcher uses the bundled binary and shows
  a readable message if something goes wrong.

Optional: install `ffmpeg` and make sure it is on your `PATH` for video previews and HEIC/AVIF support.

### Build from source

With a [Rust toolchain](https://rustup.rs) installed:

```sh
git clone https://github.com/Kisakay/cleanroom.git
cd cleanroom
cargo build --release
./target/release/cleanroom        # target\release\cleanroom.exe on Windows
```

The optional `heif` feature decodes HEIC/AVIF with libheif instead of `ffmpeg` (libheif must be installed):

```sh
cargo build --release -p cleanroom --features heif
```

On Linux the launcher script also builds the program on first run if no binary is present.

### NixOS

The interface loads its graphics libraries at runtime (OpenGL, xkbcommon, Wayland, X11). On NixOS,
`run-linux.sh` detects the system and starts Cleanroom inside a `nix-shell` that provides `libGL`,
`libxkbcommon`, `wayland`, the X11 libraries (`libx11`, `libxcursor`, `libxi`, `libxrandr`) and `ffmpeg`, with
`LD_LIBRARY_PATH` set accordingly. If you run the binary yourself, make sure these libraries are reachable.

On Linux, thumbnails, previews and exports are encoded with jpegli (Google's JPEG encoder from libjxl), built from
source: the build needs `cmake` and a C++ compiler. Other systems use the built-in encoder.

When building with rustup on NixOS, use the system linker:

```sh
RUSTFLAGS="-Clinker-features=-lld -Clink-self-contained=-linker" cargo build --release
```

## Quick start

1. Start Cleanroom and choose a folder for your library. Cleanroom creates its layout inside it.
2. Open **Import**, pick a source (a folder, a card, a phone or an archive) and click **Simulate** to preview, or
   import straight away.
3. Browse the result in the **Gallery**. Review near-duplicates of an existing library from **Deduplicate**.
4. Drop new files into `inbox/`: watching it is enabled by default on a new installation.

The same in a terminal:

```sh
cleanroom simulate ~/Pictures/Library /media/sdcard
cleanroom import   ~/Pictures/Library /media/sdcard
cleanroom stats    ~/Pictures/Library
```

## How it works

### Library layout

```text
<library>/
├── inbox/                     drop files here to have them imported
├── dedup/                     one copy of every unique photo and video
│   ├── 2024/
│   │   └── 07/
│   └── unknown-date/          items with no usable date
├── duplicates/                copies set aside, never mixed with dedup
└── .cleanroom/
    ├── catalogue.sqlite       catalogue: hashes, dates, favourites, albums, tags…
    ├── thumbnails/
    ├── extracted-archives/    temporary, removed once an archive is fully imported
    ├── last-import.json       report of the last import
    └── map.html               generated map of geotagged photos
```

`dedup/` holds exactly one copy of each item, filed by year and month (or another layout you choose). Every copy
that was recognised as a duplicate goes to `duplicates/`, so nothing is lost and nothing is mixed. By default,
byte-identical duplicates are stored as hard links and take no extra space.

### Duplicate detection levels

| Level | What counts as a duplicate |
|---|---|
| `exact` | Identical content only (same SHA-256). |
| `normal` (default) | Identical content, same pixels in another format or with other metadata, same shot confirmed visually, and recompressed or resized copies. |
| `large` | Everything in `normal`, plus light edits and heavy compression. |

### Safety

- **Sources are left untouched** unless you opt in (`--delete-sources`, `--delete-archives`, `clean-source`, or the
  matching options in the interface).
- **Verified before deletion**: before a source file is removed, both the source and its copy in the library are
  re-read and compared by SHA-256.
- **Trash by default**: deletions go to the system trash and ask for confirmation. Permanent deletion requires
  `--permanent`. The only exception is the opt-in "empty the device after import" option, which permanently
  removes verified photos and videos from a card or phone because devices have no trash.
- **Atomic copies**: files are written under a temporary name and only renamed into place once complete. An
  existing file is never silently overwritten.
- **Resumable imports**: copies are recorded in the catalogue before they start, so an interrupted import is
  resumed and leftover partial files are cleaned up on the next run.
- **Space check**: an import refuses to start if the disk does not have enough room.
- **Gentle on disks**: bulk reads and writes are limited to 120 MB/s. Set `CLEANROOM_IO_MBPS` to change the limit,
  or `0` to remove it.

### Privacy

Cleanroom makes no network requests during normal use. The only exception is the optional map: it opens in your
browser and loads map tiles from OpenStreetMap and the Leaflet library from unpkg, after asking for confirmation
the first time.

### Supported formats

- **Images**: JPEG, PNG, WebP, HEIC/HEIF, AVIF, GIF, BMP, TIFF. RAW files are filed too (previews depend on the
  available codecs).
- **Videos**: MP4, MOV, M4V, AVI, MKV, 3GP, MTS, WebM, MPEG, WMV.

## Command line

The same binary is a command-line tool as soon as it receives a command. Without arguments it opens the
interface; `cleanroom --minimized` starts it in the system tray. `cleanroom <library> <source>` is a shortcut for
`import`. Run `cleanroom <command> --help` for details.

| Command | Description |
|---|---|
| `import <library> <source>` | Import and file a folder, device or archive. Options: `--sensitivity exact\|normal\|large`, `--exact` (same as `--sensitivity exact`), `--delete-sources` (trash imported and verified sources), `--delete-archives` (trash fully imported archives), `--password <pw>` (ZIP password, repeatable), `--ask-password` (prompt for protected ZIPs). |
| `simulate <library> <source>` | Dry run: show what would be copied and the space needed, without touching anything. |
| `watch <library> <source>` | Import new files automatically, without the interface. `--interval <seconds>` (default 60). |
| `clean-source <library> <source>` | Remove source files that are already imported and verified. `--permanent` skips the trash. |
| `clear-duplicates <library>` | Remove copies in `duplicates/` whose original is in `dedup/`. `--permanent` skips the trash. |
| `find-duplicates <library>` | Look for near-duplicates already present in `dedup/`. |
| `dedupe <library>` | Analyse an existing library for duplicates; add `--apply` to move them to `duplicates/`. |
| `undo-dedupe <library>` | Put back the files moved by the last deduplication. |
| `verify <library>` | Check integrity: damaged or missing files, files added by hand. |
| `reorganize <library>` | Re-file the library. `--layout month\|day\|year\|camera`. |
| `date <library>` | Suggest dates for undated photos; add `--apply` to use them. |
| `merge <library> <other>` | Import another Cleanroom library with its favourites, albums, ratings and tags. |
| `backup <library> <target>` | Incremental, verified backup (never deletes anything in the target). `--with-duplicates` includes `duplicates/`. |
| `storage <library>` | Show disk usage of the library. |
| `compact <library>` | Replace identical duplicates with hard links to reclaim space. |
| `clean-cache <library>` | Remove orphaned thumbnails, finished extractions, temporary files; compact the catalogue. |
| `stats <library>` | Show library statistics. |

## Configuration and data

| What | Where |
|---|---|
| User settings | `~/.cleanroom.json` |
| Library catalogue, thumbnails, import report | `<library>/.cleanroom/` |
| Logs | `~/.local/state/cleanroom/` on Linux, `%LOCALAPPDATA%\Cleanroom` on Windows |
| Disk throughput limit | `CLEANROOM_IO_MBPS` environment variable (MB/s, `0` = unlimited) |

## Upgrading from PhotoClair

Cleanroom was previously called PhotoClair. Libraries created by PhotoClair are upgraded automatically the first
time they are opened: folders and internal files are renamed to their new names, and the catalogue is backed up to
`.cleanroom/catalogue-before-rename.sqlite` before it is updated. Settings from `~/.photoclair.json` are picked up
automatically.

## Building and testing

```sh
./dev/check.sh
```

This runs `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`.

The code is a Cargo workspace:

| Crate | Path | Role |
|---|---|---|
| `cleanroom-core` | `crates/core` | Engine: import, duplicate detection, catalogue, library maintenance and upgrades. No user interface. |
| `cleanroom-cli` | `crates/cli` | Command line, on top of the engine. |
| `cleanroom` | `crates/app` | The `cleanroom` binary: desktop app (egui) and command line. |
| `cleanroom-api` | `crates/api` | Types shared by the server and its clients (desktop, web, CLI). |
| `cleanroom-store` | `crates/store` | Asynchronous catalogue store on SQLite or PostgreSQL (`sqlx`). |
| `cleanroom-server` | `crates/server` | `cleanroomd`, the HTTP API (`axum`). |
| `cleanroom-auth` | `crates/auth` | Argon2id passwords, TOTP, hybrid Ed25519 + SLH-DSA device keys, session tokens. |
| `cleanroom-client` | `crates/client` | Named remotes, certificate pinning, device keys in the system keyring, API calls. |
| `cleanroom-web` | `crates/web` | Web dashboard (Leptos, WebAssembly), built separately with `dev/build-web.sh`. |
| `cleanroom-testkit` | `crates/testkit` | Fixtures shared by the integration tests (not published). |

`./dev/check.sh` also runs the store tests against a throwaway PostgreSQL server when PostgreSQL is installed
(`dev/test-postgres.sh`).

## Server (preview)

The `next` branch includes an early server, the start of the client/server version described in the roadmap:

```sh
# On this computer only (plain HTTP on 127.0.0.1)
cargo run -p cleanroom-server -- --library /path/to/library

# On the network: HTTPS is required (self-signed certificate, or --tls-cert and --tls-key)
cargo run -p cleanroom-server -- --library /path/to/library --bind 0.0.0.0:8740 \
    --tls-self-signed --tls-name photos.local --tls-name 192.168.1.20
```

At start the server prints its address, the SHA-256 fingerprint of its certificate (compare it on the client at
the first connection), and, while no account exists, a one-time setup code: creating the owner account requires
it, so that the first person to reach the server cannot take it over.

| Endpoint | Purpose |
|---|---|
| `GET /api/v1/health`, `/api/v1/stats` | Server status and library counters |
| `GET /api/v1/media`, `/api/v1/thumbnail` | Paged, filtered, sorted gallery and cached thumbnails |
| `GET /api/v1/media/preview`, `/original`, `/details`, `POST /api/v1/media/update` | Viewer: 1600 px preview, original file (ranges, so videos play), details with the people in a photo, favourite and rating |
| `GET /api/v1/storage` | Space used by kind, year and camera |
| `GET`/`DELETE /api/v1/faces`, `GET /api/v1/people`, `PATCH /api/v1/people/{id}`, `POST …/merge`, `GET …/photos` | Face recognition: people found in photos, named and merged; erase all face data (jobs `install_face_models`, `faces`) |
| `GET`/`POST /api/v1/labels`, `GET`/`PATCH`/`DELETE /api/v1/labels/{id}` | Content filters and rules: editable labels described in a few phrases, which can blur their photos and send them to an album |
| `POST /api/v1/albums/{id}/password`, `POST /api/v1/albums/{id}/unlock`, `POST /api/v1/albums/{id}/lock` | Album passwords (Argon2id): a locked album's photos are hidden from the gallery, search, filters, people and media routes until its password is given; unlocking lasts 15 minutes per account, wrong passwords are throttled |
| `GET /api/v1/uploads/{sha256}`, `PUT /api/v1/uploads/{sha256}?name=&modified=` | Device uploads (Upload scope): where a file stands by its SHA-256 (`stored`, `pending`, `rejected`, `missing`), and the file itself, checked against its hash, kept in the library's `uploads/` folder and imported by a job that removes it once its copy is verified. A device frees its own copy only on `stored` |
| `GET /api/v1/places?zoom=`, `GET /api/v1/places/photos?south=&west=&north=&east=` | The map: photos with EXIF GPS coordinates grouped by area for a zoom level (position, count, newest photo, dates, area), and the photos of one area; photos of locked albums are left out |
| `GET /api/v1/sensitive`, `GET /api/v1/sensitive/status` | Photos to blur; the sensitive picture detector and its progress (jobs `install_sensitive_model`, `sensitive`) |
| `GET /api/v1/ai`, `GET /api/v1/search?q=`, `GET /api/v1/similar?path=` | AI search in any language and "more like this" (jobs `install_model`, `index`) |
| `GET /api/v1/ocr/status` | Text in photos (PaddleOCR v5, Latin scripts, on the server): models and progress (jobs `install_ocr_model`, `ocr`). Searches take `ocr:"word"` (or `ocr:word`, `text:...`) to find photos by the text they show, alone or with an ordinary search; the desktop gallery understands it too |
| `GET /api/v1/duplicates`, `POST /api/v1/duplicates/{id}` | Near-duplicate pairs to review; keep one, the other, or both |
| `GET`/`POST /api/v1/jobs`, `POST /api/v1/jobs/{id}/cancel\|pause\|resume` | Background jobs (import, simulate, verify, near-duplicate scan) with priorities and a history that survives restarts |
| `GET /api/v1/events` | Live job progress and library changes (Server-Sent Events) |
| `/api/v1/auth/*` | Setup, sign-in, two-factor, devices, challenges, accounts and the audit log |
| `/api/v1/albums*`, `/api/v1/shares/*` | Albums (manual and smart), their order, cover and items; share links |
| `GET /api/v1/shared/{token}` | Public, read-only view of a shared album (with its thumbnails) |
| `GET /api/v1/suggestions/events`, `POST …/accept`, `POST …/ignore` | Event albums suggested from time gaps and places |

```sh
curl -X POST -H 'content-type: application/json' \
     -d '{"kind": "import", "source": "/path/to/photos"}' http://127.0.0.1:8740/api/v1/jobs
curl -N http://127.0.0.1:8740/api/v1/events
```

Every route except `/api/v1/health` needs a session: create the owner account once with
`POST /api/v1/auth/setup` (with the setup code), then sign in with `POST /api/v1/auth/login` (password, plus a TOTP code if two-factor
authentication is on) and send `Authorization: Bearer <token>`. Devices enroll a hybrid Ed25519 + SLH-DSA
(FIPS 205) key and sign in by signing a one-time challenge. Sessions carry scopes (`read`, `upload`, `organise`,
`delete`, `admin`) checked on every route; failed sign-ins lock an account for 15 minutes, and sign-ins, device
changes and two-factor changes are written to an audit log.

### Web dashboard

The dashboard is a Rust application compiled to WebAssembly (Leptos), served by the server itself:

```sh
rustup target add wasm32-unknown-unknown
./dev/build-web.sh                                     # builds crates/web/dist with trunk
cargo run -p cleanroom-server -- --library /path/to/library --web crates/web/dist
```

Open the server address in a browser and sign in: library counters, live job progress, a job launcher and the
gallery. The Map page places photos by their GPS tags on an OpenStreetMap map, one point per group of photos taken
nearby (Leaflet, shipped with the dashboard). The map tiles come through the server, which fetches each one once
from OpenStreetMap (or from the `{z}/{x}/{y}` URL in `$CLEANROOM_MAP_TILES`) and keeps it in
`.cleanroom/tiles`: the tile server sees neither the browsers nor the areas they look at, and viewed areas work
offline. The browser session is an HttpOnly cookie that page scripts cannot read; the dashboard is served with a
strict Content-Security-Policy.

The server looks after itself: every day it checks the catalogue's integrity (shown in `/api/v1/health`), deletes
expired sessions and audit entries older than a year, and copies the catalogue to
`.cleanroom/backups/catalogue-<date>.sqlite` (the last seven kept; a damaged catalogue is never copied over the good
ones). Uploads stop before the disk is full, keeping 2 GiB free (`CLEANROOM_MIN_FREE_BYTES` to change it). Failed
sign-ins lock an account out after 5 tries and a network address after 20, for 15 minutes.

### Connecting from another computer

```sh
cleanroom remote add home https://photos.local:8740   # shows the certificate fingerprint to confirm
cleanroom setup --username me --code <setup code>     # first time only: creates the owner account
cleanroom login --username me                          # on any other computer
cleanroom server status
cleanroom server import /photos/to-sort                # a folder on the server; sources are kept
cleanroom server jobs
```

Remotes work like `git` remotes (`cleanroom remote list|use|remove`, `--remote NAME` on every command) and are
kept in `~/.config/cleanroom/remotes.json` (`%APPDATA%\Cleanroom` on Windows), with the pinned certificate
fingerprint of each server: a changed certificate is refused. Signing in enrolls this computer with a hybrid
Ed25519 + SLH-DSA key kept in the system keyring (or in a private file with `CLEANROOM_KEY_STORE=file`); no
password or session token is written to disk.

The desktop app does the same from its **Servers** page: add a server (its certificate fingerprint is shown to
compare), choose the one in use, sign in once with the password (two-factor code when enabled), then see its
library and recent jobs, start an import of a folder on the server, an integrity check or a near-duplicate scan,
and open its web dashboard. It shares the server list and keys with the command line. Its **Remote** page then
browses that server's library from the desktop: the timeline, AI search in any language, content filters, albums
and people, and a viewer that marks favourites and ratings.

HTTPS is TLS 1.3 only, with the hybrid post-quantum key exchange X25519MLKEM768 (ML-KEM, FIPS 203) preferred and
X25519 as the fallback; responses carry HSTS, `nosniff`, `no-referrer` and `DENY` framing headers. Plain HTTP is
refused on anything but a loopback address. Jobs accepted by the server never delete anything (sources and
archives are always kept).

### Encrypted vault

A library can live in an encrypted vault: on disk there is only ciphertext (content, file names and the
catalogue), and the plaintext exists in RAM only, as a FUSE mount under `$XDG_RUNTIME_DIR`. The master key is 24
English words (BIP-39, 256 bits); an optional day-to-day passphrase is stretched with Argon2id. Files are encrypted
in 4 KiB XChaCha20-Poly1305 blocks, so a video is decrypted only where it is read; names with AES-256-SIV. Files can
be added while the vault is locked: they are encrypted to its X-Wing public key (ML-KEM-768 + X25519, post-quantum)
and enter the library at the next unlock. The format, threat model and the test behind each property are in
[crates/vault/PROTOCOL.md](crates/vault/PROTOCOL.md).

```sh
cleanroom vault create ~/Photos.vault                  # shows the 24 words, once
cleanroomd --vault ~/Photos.vault --web crates/web/dist  # starts sealed: unlock from the dashboard
cleanroom vault mount ~/Photos.vault                   # or mount it by hand, until Enter
cleanroom vault seal ~/Photos.vault IMG_0001.JPG --to 2026/12/IMG_0001.JPG   # add while locked
cleanroom vault passphrase ~/Photos.vault              # set or change the passphrase (asks for the words)
```

The server answers only `GET /api/v1/vault/status` and `POST /api/v1/vault/unlock` (`{"words": ...}` or
`{"passphrase": ...}`) while sealed; `POST /api/v1/vault/lock` (administrators) unmounts the library again. FUSE
needs `fusermount3` (on NixOS, `programs.fuse` or any desktop configuration provides it).

### Android app

`android/` is a native Android app (Kotlin and Jetpack Compose, no web view) whose network and cryptography come
from Rust (`crates/mobile`, called through plain JNI): pinned TLS to a self-signed server, a post-quantum device
key of its own (Ed25519 and SLH-DSA) kept in the app's private storage. It pairs with a server, backs up the
phone's photos and videos (only what the server lacks, checked by SHA-256, by itself on Wi-Fi if wanted), frees
the phone of what the server confirms is in the library, and browses the library, its albums and the map
(OpenStreetMap through osmdroid, a native view).

```sh
nix-shell android/shell.nix      # Android SDK, NDK, JDK, Gradle, cargo-ndk (accepts the Android SDK licence)
./android/build.sh               # android/app/build/outputs/apk/debug/app-debug.apk
adb install android/app/build/outputs/apk/debug/app-debug.apk
./android/build.sh release       # shrunk APK; signed with CLEANROOM_KEYSTORE if set, else the debug key
```

`android/emulator.nix` adds an x86_64 emulator; build for it with `CLEANROOM_ANDROID_ABIS="arm64-v8a x86_64"`.

Phones update from the server: `CLEANROOM_PUBLISH_DIR=<web root>/../android ./android/build.sh release` puts the
APK and its `version.json` next to the dashboard (or in `$CLEANROOM_ANDROID_DIR`), and the app's More tab offers
the new version, checks its SHA-256 and asks Android to install it. The version code is the commit count, and
Android only accepts an update signed with the key of the installed app.

The phone reaches the server over the network, so the server needs TLS and an address the phone can reach (the
local network or a VPN). `--tls-bind` adds an HTTPS listener while `--bind` keeps plain HTTP for this computer's
browser; a VPN address that is not up yet is tried again every 15 seconds:

```sh
cleanroomd --library ~/Photos --bind 127.0.0.1:18750 --tls-self-signed --tls-name 10.8.0.10 --tls-bind 10.8.0.10:18751
```

## Roadmap

The next major version brings a client/server mode with a web dashboard, albums sorting and smart albums, local AI
search and face recognition. See [ROADMAP.md](ROADMAP.md); work happens on the `next` branch.

## Contributing

Bug reports and pull requests are welcome. Please open an issue first for larger changes, keep pull requests
focused, and make sure `./dev/check.sh` passes before submitting.

## Licence

Cleanroom is released under the [MIT licence](LICENSE). Copyright (c) 2026 Anaïs Saraiva.
