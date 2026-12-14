//! Library upkeep: where the space goes, and the review of near-duplicates found by imports or by a scan.
//!
//! Pairs live in the engine's catalogue; deciding on one moves files (the copy set aside goes to `duplicates/`,
//! from where it can be restored), so it needs the `delete` scope and runs on a blocking thread.

use std::sync::Arc;

use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::Json;
use cleanroom_api::{DuplicatePair, ResolvePair, Scope, Storage};
use cleanroom_core::catalog::Catalog;
use cleanroom_core::sorter::PhotoSorter;

use crate::auth::{utc, Caller};
use crate::{AppState, Failure};

pub async fn storage(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Storage>, Failure> {
    caller.require(Scope::Read)?;
    Ok(Json(state.store.storage().await?))
}

pub async fn duplicates(State(state): State<Arc<AppState>>, caller: Caller) -> Result<Json<Vec<DuplicatePair>>, Failure> {
    caller.require(Scope::Read)?;
    let library = state.library.clone();
    let pairs = tokio::task::spawn_blocking(move || PhotoSorter::open(&library)?.pending_pairs())
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))??;
    Ok(Json(pairs.into_iter().map(|p| DuplicatePair {
        id: p.id,
        keep_path: p.keep_path,
        other_path: p.other_path,
        label: p.label,
        keep_size: p.keep_size,
        other_size: p.other_size,
        keep_dims: p.keep_dims,
        other_dims: p.other_dims,
    }).collect()))
}

pub async fn resolve(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                     Json(request): Json<ResolvePair>) -> Result<StatusCode, Failure> {
    caller.require(Scope::Delete)?;
    let library = state.library.clone();
    let action = request.action.as_str();
    let found = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
        let mut sorter = PhotoSorter::open(&library)?;
        if !sorter.pending_pairs()?.iter().any(|p| p.id == id) {
            return Ok(false);
        }
        sorter.resolve_pair(id, action)?;
        drop(sorter);
        Catalog::open(&library)?.refresh(None, None, None)?;
        Ok(true)
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))??;
    if !found {
        return Err(Failure(StatusCode::NOT_FOUND, "No pending pair with this id".into()));
    }
    let _ = state.store
        .audit(&utc(chrono::Duration::zero()), Some(caller.user_id), "duplicate_resolved", Some(&format!("pair {id}: {action}")))
        .await;
    Ok(StatusCode::NO_CONTENT)
}
