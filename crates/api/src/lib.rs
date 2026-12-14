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
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [JobKind::Import, JobKind::Simulate, JobKind::Verify].into_iter().find(|kind| kind.as_str() == value)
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
