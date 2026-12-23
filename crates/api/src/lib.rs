//! Types exchanged between the Cleanroom server and its clients.
//!
//! Everything here is plain data with serde: the server, the desktop app, the command line and the WebAssembly
//! front-end all use these exact definitions, so a change of the API is a compile error everywhere it matters.

use serde::{Deserialize, Serialize};

/// Version of the HTTP API, also the path prefix (`/api/v1`).
pub const API_VERSION: u32 = 1;

/// `GET /api/v1/health`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub status: String,
    pub version: String,
    /// "sqlite" or "postgres".
    pub database: String,
    /// The catalogue's integrity: "ok", or "damaged" when the daily check found a problem (details in the
    /// server's log). Absent until the first check has run, and from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalogue: Option<String>,
}

/// Kind of media item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Image,
    Video,
}

impl MediaKind {
    /// Value stored in the catalogue.
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Video => "video",
        }
    }
}

/// One item of the gallery. `path` is relative to the library (for example `dedup/2024/07/IMG_0001.jpg`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaItem {
    pub path: String,
    pub kind: Option<String>,
    pub size: Option<i64>,
    /// Capture date, `YYYY-MM-DD HH:MM:SS` or shorter; missing when unknown.
    pub date: Option<String>,
    pub camera: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub favorite: bool,
    pub rating: Option<i64>,
    pub tags: Option<String>,
    pub caption: Option<String>,
}

/// Sort order of the gallery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    #[default]
    NewestFirst,
    OldestFirst,
}

/// Query string of `GET /api/v1/media`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaQuery {
    pub kind: Option<MediaKind>,
    /// Only favourites (`true`).
    #[serde(default)]
    pub favorite: Option<bool>,
    #[serde(default)]
    pub sort: Sort,
    #[serde(default)]
    pub offset: i64,
    /// At most `MAX_PAGE` items; defaults to `DEFAULT_PAGE`.
    pub limit: Option<i64>,
}

pub const DEFAULT_PAGE: i64 = 200;
pub const MAX_PAGE: i64 = 1000;

/// `GET /api/v1/media`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaPage {
    pub items: Vec<MediaItem>,
    /// Number of items matching the query, all pages included.
    pub total: i64,
    pub offset: i64,
}

/// `GET /api/v1/stats`
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryStats {
    pub media: i64,
    pub images: i64,
    pub videos: i64,
    pub favorites: i64,
    pub undated: i64,
    pub bytes: i64,
    pub albums: i64,
    /// Near-duplicate pairs waiting for a decision.
    pub pending_review: i64,
}

/// Error body of every failed request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
}

// --------------------------------------------------------------------------- jobs

/// Work the server runs in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// Import a source folder. Sources are always kept: deleting them needs authentication (not available yet).
    Import,
    /// Dry run of an import: what would be copied, nothing written.
    Simulate,
    /// Integrity check of the whole library.
    Verify,
    /// Search the library for near-duplicates, to review (`normal` or `large` sensitivity).
    Scan,
    /// Download the AI search model (checked by SHA-256).
    InstallModel,
    /// Compute the AI search vectors of photos that have none yet.
    Index,
    /// Download the face detection and recognition models (checked by SHA-256).
    InstallFaceModels,
    /// Find faces in photos not scanned yet and group them into people.
    Faces,
    /// Download the sensitive picture detector (checked by SHA-256).
    InstallSensitiveModel,
    /// Rate photos not rated yet for sensitive content, then apply the content rules.
    Sensitive,
    /// Download the text recognition models (checked by SHA-256).
    InstallOcrModel,
    /// Read the text in photos not read yet, so a search can find them by a word they show (`ocr:"word"`).
    Ocr,
}

/// `POST /api/v1/jobs`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRequest {
    pub kind: JobKind,
    /// Source folder, for `import` and `simulate`.
    pub source: Option<String>,
    /// Duplicate detection: `exact`, `normal` (default) or `large`.
    pub sensitivity: Option<String>,
    /// Higher runs first; jobs of equal priority run in submission order. Default 0.
    #[serde(default)]
    pub priority: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Paused,
    Done,
    Failed,
    Cancelled,
    /// The server stopped while the job was queued or running.
    Interrupted,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Paused => "paused",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
            JobState::Interrupted => "interrupted",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [JobState::Queued, JobState::Running, JobState::Paused, JobState::Done, JobState::Failed,
         JobState::Cancelled, JobState::Interrupted]
            .into_iter()
            .find(|state| state.as_str() == value)
    }

    /// Finished one way or another: nothing will change any more.
    pub fn is_final(self) -> bool {
        matches!(self, JobState::Done | JobState::Failed | JobState::Cancelled | JobState::Interrupted)
    }
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Import => "import",
            JobKind::Simulate => "simulate",
            JobKind::Verify => "verify",
            JobKind::Scan => "scan",
            JobKind::InstallModel => "install_model",
            JobKind::Index => "index",
            JobKind::InstallFaceModels => "install_face_models",
            JobKind::Faces => "faces",
            JobKind::InstallSensitiveModel => "install_sensitive_model",
            JobKind::Sensitive => "sensitive",
            JobKind::InstallOcrModel => "install_ocr_model",
            JobKind::Ocr => "ocr",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [
            JobKind::Import,
            JobKind::Simulate,
            JobKind::Verify,
            JobKind::Scan,
            JobKind::InstallModel,
            JobKind::Index,
            JobKind::InstallFaceModels,
            JobKind::Faces,
            JobKind::InstallSensitiveModel,
            JobKind::Sensitive,
            JobKind::InstallOcrModel,
            JobKind::Ocr,
        ]
            .into_iter().find(|kind| kind.as_str() == value)
    }
}

/// Latest progress report of a running job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub phase: String,
    pub current: u64,
    pub total: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: i64,
    pub kind: JobKind,
    pub source: Option<String>,
    pub sensitivity: Option<String>,
    pub priority: i64,
    pub state: JobState,
    pub progress: Option<Progress>,
    pub created: String,
    pub started: Option<String>,
    pub finished: Option<String>,
    pub error: Option<String>,
    /// Engine report of a finished job (counts, warnings…), as JSON text.
    pub report: Option<String>,
}

/// One message of `GET /api/v1/events` (Server-Sent Events, `data:` is this as JSON).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// A job was created or changed state.
    Job { job: Job },
    /// Progress of a running job.
    Progress { id: i64, progress: Progress },
    /// The library content changed (after an import, for example): reload what is displayed.
    LibraryChanged,
}

// --------------------------------------------------------------------------- authentication

/// Permission carried by a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Browse the gallery, thumbnails, statistics, jobs and events.
    Read,
    /// Add photos (imports, uploads).
    Upload,
    /// Change the library without deleting: albums, tags, layout, verification.
    Organise,
    /// Delete media, clear duplicates, clean sources.
    Delete,
    /// Accounts, devices, server settings, audit log.
    Admin,
}

impl Scope {
    pub const ALL: [Scope; 5] = [Scope::Read, Scope::Upload, Scope::Organise, Scope::Delete, Scope::Admin];

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Upload => "upload",
            Scope::Organise => "organise",
            Scope::Delete => "delete",
            Scope::Admin => "admin",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scope| scope.as_str() == value)
    }

    /// Stored form: comma-separated, sorted, without duplicates.
    pub fn join(scopes: &[Scope]) -> String {
        let mut scopes = scopes.to_vec();
        scopes.sort();
        scopes.dedup();
        scopes.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(",")
    }

    pub fn split(text: &str) -> Vec<Scope> {
        text.split(',').filter_map(Scope::parse).collect()
    }
}

/// `POST /api/v1/auth/setup`: creates the owner account; only possible while no account exists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupRequest {
    /// One-time code shown in the server console until the owner account exists.
    pub setup_code: String,
    pub username: String,
    pub password: String,
}

/// `POST /api/v1/auth/login`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
    /// Required when two-factor authentication is on.
    pub totp: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthUser {
    pub id: i64,
    pub username: String,
    pub role: String,
    pub totp_enabled: bool,
}

/// `POST /api/v1/auth/users`: an administrator creates an account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateUser {
    pub username: String,
    pub password: String,
    /// `admin`, `member` (read, upload, organise) or `guest` (read).
    pub role: String,
}

/// An account, as administrators see it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInfo {
    pub user: AuthUser,
    pub disabled: bool,
}

/// `POST /api/v1/auth/password`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePassword {
    pub current: String,
    pub new: String,
}

/// A new session. The token is shown once: send it as `Authorization: Bearer <token>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionToken {
    pub token: String,
    pub expires: String,
    pub scopes: Vec<Scope>,
    pub user: AuthUser,
}

/// `GET /api/v1/auth/me`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Me {
    pub user: AuthUser,
    pub scopes: Vec<Scope>,
    pub device_id: Option<i64>,
    pub expires: String,
}

/// `POST /api/v1/auth/totp/setup`: a secret to add to an authenticator app, not active until confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpSetup {
    pub secret: String,
    pub uri: String,
}

/// `POST /api/v1/auth/totp/enable` and `…/disable`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotpCode {
    pub code: String,
}

/// `POST /api/v1/auth/devices`: enrolls a device with its hybrid Ed25519 + SLH-DSA public key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollDevice {
    pub name: String,
    pub public_key: String,
    pub scopes: Vec<Scope>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: i64,
    pub name: String,
    pub fingerprint: String,
    pub scopes: Vec<Scope>,
    pub created: String,
    pub last_used: Option<String>,
    pub revoked: Option<String>,
}

/// One line of the audit log (`GET /api/v1/auth/audit`, newest first).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: i64,
    pub at: String,
    pub user_id: Option<i64>,
    pub action: String,
    pub detail: Option<String>,
}

/// `POST /api/v1/auth/challenge`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeRequest {
    pub device_id: i64,
}

/// A one-time challenge to sign with the device key, valid for one minute.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    pub nonce: String,
    pub server_id: String,
    pub expires: String,
}

/// `POST /api/v1/auth/device-login`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceLogin {
    pub device_id: i64,
    pub nonce: String,
    pub signature: String,
}

// --------------------------------------------------------------------------- albums and sharing

/// Order of the items inside an album.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlbumSort {
    #[default]
    DateAsc,
    DateDesc,
    /// By path in the library (folders by date, then file name).
    Name,
    /// The order set by hand (drag and drop).
    Manual,
    /// By file name alone, whatever its folder.
    FileName,
    /// Largest files first.
    Largest,
}

impl AlbumSort {
    pub fn as_str(self) -> &'static str {
        match self {
            AlbumSort::DateAsc => "date_asc",
            AlbumSort::DateDesc => "date_desc",
            AlbumSort::Name => "name",
            AlbumSort::Manual => "manual",
            AlbumSort::FileName => "file_name",
            AlbumSort::Largest => "largest",
        }
    }

    pub fn parse(value: &str) -> Self {
        [AlbumSort::DateAsc, AlbumSort::DateDesc, AlbumSort::Name, AlbumSort::Manual, AlbumSort::FileName,
         AlbumSort::Largest]
            .into_iter()
            .find(|sort| sort.as_str() == value)
            .unwrap_or_default()
    }
}

/// Order of the album list.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlbumOrder {
    #[default]
    Name,
    /// Albums whose newest item is the most recent first.
    Newest,
    Oldest,
    /// Largest first.
    Count,
    /// The order set by hand.
    Manual,
}

/// Saved search of a smart album: every condition given must hold.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmartRules {
    pub kind: Option<MediaKind>,
    pub min_rating: Option<i64>,
    pub favorite: Option<bool>,
    /// Exact camera name, as listed in the gallery filters.
    pub camera: Option<String>,
    /// One tag.
    pub tag: Option<String>,
    /// `YYYY` or `YYYY-MM`.
    pub period: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Album {
    pub id: i64,
    pub name: String,
    /// `manual` or `smart`.
    pub kind: String,
    pub rules: Option<SmartRules>,
    pub sort: AlbumSort,
    pub cover: Option<String>,
    pub parent_id: Option<i64>,
    pub position: Option<i64>,
    pub count: i64,
    /// Capture dates of the oldest and newest dated items.
    pub first: Option<String>,
    pub last: Option<String>,
    /// Protected by a password: its photos stay hidden everywhere until it is unlocked.
    #[serde(default)]
    pub locked: bool,
}

/// `POST /api/v1/albums/{id}/password`: protect an album, change its password, or (`None`) remove it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumPassword {
    pub password: Option<String>,
}

/// `POST /api/v1/albums/{id}/unlock`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlockAlbum {
    pub password: String,
}

/// `POST /api/v1/albums`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateAlbum {
    pub name: String,
    /// Present for a smart album.
    pub rules: Option<SmartRules>,
    pub parent_id: Option<i64>,
}

/// `PATCH /api/v1/albums/{id}`: only the fields given change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAlbum {
    pub name: Option<String>,
    pub sort: Option<AlbumSort>,
    pub cover: Option<String>,
    pub position: Option<i64>,
    pub rules: Option<SmartRules>,
}

/// Paths of media in the library (`dedup/…`), to add, remove or put in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumPaths {
    pub paths: Vec<String>,
}

/// `POST /api/v1/albums/{id}/shares`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateShare {
    /// 1 to 365 days.
    pub days: i64,
    pub password: Option<String>,
}

/// A share link. `token` is only filled in the answer to its creation: the server keeps its hash only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    pub id: i64,
    pub album_id: i64,
    pub token: Option<String>,
    pub expires: String,
    pub has_password: bool,
    pub revoked: Option<String>,
}

/// `GET /api/v1/shared/{token}`: what a visitor of a share link sees.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SharedAlbum {
    pub name: String,
    pub items: Vec<MediaItem>,
    pub expires: String,
}

// --------------------------------------------------------------------------- review and storage

/// Two files found to be the same picture, waiting for a decision (`GET /api/v1/duplicates`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicatePair {
    pub id: i64,
    /// What the engine would keep, and the copy it would set aside.
    pub keep_path: String,
    pub other_path: String,
    /// Why they match, for people (`Same picture, resized`...).
    pub label: String,
    pub keep_size: u64,
    pub other_size: u64,
    pub keep_dims: (u32, u32),
    pub other_dims: (u32, u32),
}

/// What to do with a pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairAction {
    /// Keep `keep_path`, set the other aside in `duplicates/`.
    Confirm,
    /// Keep the other one instead.
    Swap,
    /// They are different pictures: keep both.
    Both,
}

impl PairAction {
    pub fn as_str(self) -> &'static str {
        match self {
            PairAction::Confirm => "confirm",
            PairAction::Swap => "swap",
            PairAction::Both => "both",
        }
    }
}

/// `POST /api/v1/duplicates/{id}`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvePair {
    pub action: PairAction,
}

/// One line of a storage breakdown: a label, how many files, how many bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageLine {
    pub label: String,
    pub count: i64,
    pub bytes: i64,
}

/// `GET /api/v1/storage`: where the space goes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Storage {
    pub by_kind: Vec<StorageLine>,
    /// Newest year first; undated media under `unknown`.
    pub by_year: Vec<StorageLine>,
    /// The twelve cameras with the most bytes.
    pub by_camera: Vec<StorageLine>,
}

// --------------------------------------------------------------------------- event suggestions

/// Photos taken together (a trip, a birthday, a weekend), offered as an album (`GET /api/v1/suggestions/events`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSuggestion {
    /// Stable while the photos of the event stay the same; used to accept or ignore it.
    pub id: String,
    /// Proposed name: the dates, such as `14 – 16 July 2024`.
    pub name: String,
    pub first: String,
    pub last: String,
    pub count: i64,
    /// A photo from the middle of the event.
    pub cover: String,
    /// Some photos carry a location.
    pub located: bool,
}

/// `POST /api/v1/suggestions/events/accept`: create the album, under the proposed name or another one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptEvent {
    pub id: String,
    pub name: Option<String>,
}

/// `POST /api/v1/suggestions/events/ignore`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoreEvent {
    pub id: String,
}

// --------------------------------------------------------------------------- AI search

/// `GET /api/v1/ai`: the search model and how much of the library it has seen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiStatus {
    /// This server was built with the AI runtime.
    pub available: bool,
    pub model: String,
    pub label: String,
    pub licence: String,
    /// Download size, in bytes.
    pub size: u64,
    pub installed: bool,
    /// Photos with a vector, out of `images`.
    pub indexed: i64,
    pub images: i64,
}

/// One result of a search, best first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub item: MediaItem,
    /// Cosine similarity with the query, from -1 to 1.
    pub score: f32,
}

/// `GET /api/v1/search?q=...` and `GET /api/v1/similar?path=...`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchResults {
    pub hits: Vec<SearchHit>,
    /// Photos searched (indexed), out of `images`: a partial index gives partial results.
    pub indexed: i64,
    pub images: i64,
}

/// `GET /api/v1/labels`: a content label (a filter, and optionally a rule) and how many photos it holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelCount {
    pub id: String,
    pub name: String,
    pub count: i64,
    /// `search` (described by phrases) or `sensitive` (the sensitive picture detector).
    #[serde(default)]
    pub kind: String,
    /// What the label shows, in a few phrases (any language works; English phrases are the most precise).
    #[serde(default)]
    pub prompts: Vec<String>,
    /// Its photos are blurred wherever they are shown, until revealed.
    #[serde(default)]
    pub blur: bool,
    /// Its photos are sent to this album, including photos imported later.
    #[serde(default)]
    pub album_id: Option<i64>,
}

/// `POST /api/v1/labels`, `PATCH /api/v1/labels/{id}`: only what is given changes. `album_id: 0` removes the rule's
/// album.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveLabel {
    pub name: Option<String>,
    pub prompts: Option<Vec<String>>,
    pub blur: Option<bool>,
    pub album_id: Option<i64>,
}

/// `GET /api/v1/sensitive/status`: the sensitive picture detector and how much of the library it has rated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensitiveStatus {
    pub available: bool,
    pub installed: bool,
    pub label: String,
    pub licence: String,
    pub size: u64,
    pub scanned: i64,
    pub images: i64,
    pub sensitive: i64,
}

/// `GET /api/v1/ocr/status`: the text recognition models and how much of the library they have read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrStatus {
    pub available: bool,
    pub installed: bool,
    pub label: String,
    pub licence: String,
    pub size: u64,
    /// Photos read so far, photos in all, and photos in which some text was found.
    pub read: i64,
    pub images: i64,
    pub with_text: i64,
}

// --------------------------------------------------------------------------- people

/// Someone whose face appears in the library (`GET /api/v1/people`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub id: i64,
    /// Given by a user; unnamed people are shown by their face only.
    pub name: Option<String>,
    pub faces: i64,
    pub photos: i64,
    /// Face shown for this person (`GET /api/v1/faces/{id}/thumbnail`).
    pub cover_face: Option<i64>,
    pub hidden: bool,
}

/// `PATCH /api/v1/people/{id}`
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePerson {
    pub name: Option<String>,
    pub hidden: Option<bool>,
}

/// `POST /api/v1/people/{id}/merge`: the same person seen as two.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePeople {
    pub into: i64,
}

/// `GET /api/v1/faces`: the face models and how much of the library they have seen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaceStatus {
    pub available: bool,
    pub installed: bool,
    pub label: String,
    pub licence: String,
    pub size: u64,
    pub scanned: i64,
    pub images: i64,
    pub people: i64,
}

// --------------------------------------------------------------------------- viewer

/// A face shown in a photo, and who it is when known.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PhotoFace {
    pub face: i64,
    pub person: Option<i64>,
    pub name: Option<String>,
    /// x, y, width, height, relative to the upright photo.
    pub area: [f64; 4],
}

/// `GET /api/v1/media/details?path=`: one photo or video for the viewer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaDetails {
    pub item: MediaItem,
    pub faces: Vec<PhotoFace>,
}

/// `PATCH /api/v1/media`: mark a photo as a favourite, or rate it from 0 to 5.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateMedia {
    pub path: String,
    pub favorite: Option<bool>,
    pub rating: Option<i64>,
}

/// `GET /api/v1/places?zoom=`: photos with GPS coordinates, grouped by area for a map at that zoom level.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// Mean position of the photos of the group.
    pub lat: f64,
    pub lon: f64,
    pub count: i64,
    /// The newest photo of the group.
    pub cover: String,
    /// The area of the group, for `GET /api/v1/places/photos` (south and west included, north and east not).
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
    /// Capture dates of the oldest and newest dated photos.
    pub first: Option<String>,
    pub last: Option<String>,
}

/// Where a file stands on the server, by its SHA-256: `GET /api/v1/uploads/{sha256}` and the reply to an upload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadState {
    /// In the library: the copy on the phone may go.
    Stored,
    /// Received, waiting for the import.
    Pending,
    /// Removed from the library on purpose; it is not imported again.
    Rejected,
    /// Unknown to the server.
    Missing,
}

/// `POST /api/v1/uploads/states`: where many files stand at once (a phone checking before it frees space).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadStatesRequest {
    pub sha256: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadStatus {
    pub sha256: String,
    pub state: UploadState,
}
