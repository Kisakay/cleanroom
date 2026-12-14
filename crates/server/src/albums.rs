//! Albums and share links.
//!
//! Albums need `read` to look at and `organise` to change. A share link is a 256-bit token (only its SHA-256 is
//! stored) that opens one album, read-only, until it expires or is revoked; it may also ask for a password. A
//! visitor of a link reaches that album and the thumbnails of its items, nothing else.

use std::sync::Arc;

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::Json;
use cleanroom_api::{
    AcceptEvent, Album, AlbumOrder, EventSuggestion, IgnoreEvent, AlbumPaths, CreateAlbum, CreateShare, MediaPage, Scope, Share, SharedAlbum, UpdateAlbum,
};
use cleanroom_store::albums::ShareRecord;
use serde::Deserialize;

use crate::auth::{utc, Caller};
use crate::{AppState, Failure};

const SHARE_PASSWORD_HEADER: &str = "x-share-password";

fn not_found() -> Failure {
    Failure(StatusCode::NOT_FOUND, "Album not found".into())
}

fn valid_name(name: &str) -> Result<String, Failure> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err(Failure(StatusCode::BAD_REQUEST, "Give the album a name (120 characters at most)".into()));
    }
    Ok(name.to_string())
}

#[derive(Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    order: AlbumOrder,
}

pub async fn list(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<ListQuery>)
                  -> Result<Json<Vec<Album>>, Failure> {
    caller.require(Scope::Read)?;
    Ok(Json(state.store.albums(query.order).await?))
}

pub async fn create(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<CreateAlbum>)
                    -> Result<(StatusCode, Json<Album>), Failure> {
    caller.require(Scope::Organise)?;
    let name = valid_name(&request.name)?;
    if state.store.albums(AlbumOrder::Name).await?.iter().any(|a| a.name.eq_ignore_ascii_case(&name)) {
        return Err(Failure(StatusCode::CONFLICT, "An album with this name already exists".into()));
    }
    if let Some(parent) = request.parent_id {
        state.store.album(parent).await?.ok_or_else(not_found)?;
    }
    let id = state.store.create_album(&name, request.rules.as_ref(), request.parent_id).await?;
    Ok((StatusCode::CREATED, Json(state.store.album(id).await?.ok_or_else(not_found)?)))
}

pub async fn get(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                 -> Result<Json<Album>, Failure> {
    caller.require(Scope::Read)?;
    Ok(Json(state.store.album(id).await?.ok_or_else(not_found)?))
}

pub async fn update(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                    Json(mut request): Json<UpdateAlbum>) -> Result<Json<Album>, Failure> {
    caller.require(Scope::Organise)?;
    let album = state.store.album(id).await?.ok_or_else(not_found)?;
    if let Some(name) = &request.name {
        request.name = Some(valid_name(name)?);
    }
    if request.rules.is_some() && album.kind != "smart" {
        return Err(Failure(StatusCode::BAD_REQUEST, "Only a smart album has search rules".into()));
    }
    if let Some(cover) = &request.cover {
        if !state.store.album_contains(id, cover).await? {
            return Err(Failure(StatusCode::BAD_REQUEST, "The cover must be an item of the album".into()));
        }
    }
    state.store.update_album(id, &request).await?;
    Ok(Json(state.store.album(id).await?.ok_or_else(not_found)?))
}

pub async fn remove(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                    -> Result<StatusCode, Failure> {
    caller.require(Scope::Organise)?;
    if state.store.remove_album(id).await? { Ok(StatusCode::NO_CONTENT) } else { Err(not_found()) }
}

#[derive(Deserialize)]
pub struct PageQuery {
    #[serde(default)]
    offset: i64,
    limit: Option<i64>,
}

pub async fn items(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                   Query(query): Query<PageQuery>) -> Result<Json<MediaPage>, Failure> {
    caller.require(Scope::Read)?;
    let page = state.store.album_items(id, query.offset, query.limit.unwrap_or(cleanroom_api::DEFAULT_PAGE)).await?;
    Ok(Json(page.ok_or_else(not_found)?))
}

async fn manual_album(state: &AppState, id: i64) -> Result<(), Failure> {
    let album = state.store.album(id).await?.ok_or_else(not_found)?;
    if album.kind == "smart" {
        return Err(Failure(StatusCode::BAD_REQUEST, "A smart album follows its search: edit its rules instead".into()));
    }
    Ok(())
}

pub async fn add_items(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                       Json(request): Json<AlbumPaths>) -> Result<Json<Album>, Failure> {
    caller.require(Scope::Organise)?;
    manual_album(&state, id).await?;
    state.store.add_to_album(id, &request.paths).await?;
    Ok(Json(state.store.album(id).await?.ok_or_else(not_found)?))
}

pub async fn remove_items(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                          Json(request): Json<AlbumPaths>) -> Result<Json<Album>, Failure> {
    caller.require(Scope::Organise)?;
    manual_album(&state, id).await?;
    state.store.remove_from_album(id, &request.paths).await?;
    Ok(Json(state.store.album(id).await?.ok_or_else(not_found)?))
}

pub async fn reorder(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                     Json(request): Json<AlbumPaths>) -> Result<Json<Album>, Failure> {
    caller.require(Scope::Organise)?;
    manual_album(&state, id).await?;
    state.store.reorder_album(id, &request.paths).await?;
    Ok(Json(state.store.album(id).await?.ok_or_else(not_found)?))
}

// ------------------------------------------------------------------ share links

fn share_info(record: &ShareRecord, token: Option<String>) -> Share {
    Share {
        id: record.id,
        album_id: record.album_id,
        token,
        expires: record.expires.clone(),
        has_password: record.password_hash.is_some(),
        revoked: record.revoked.clone(),
    }
}

pub async fn shares(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                    -> Result<Json<Vec<Share>>, Failure> {
    caller.require(Scope::Organise)?;
    Ok(Json(state.store.shares(id).await?.iter().map(|s| share_info(s, None)).collect()))
}

pub async fn create_share(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>,
                          Json(request): Json<CreateShare>) -> Result<(StatusCode, Json<Share>), Failure> {
    caller.require(Scope::Organise)?;
    state.store.album(id).await?.ok_or_else(not_found)?;
    if !(1..=365).contains(&request.days) {
        return Err(Failure(StatusCode::BAD_REQUEST, "A share link lasts 1 to 365 days".into()));
    }
    let password_hash = match request.password.filter(|p| !p.is_empty()) {
        Some(password) => {
            if password.chars().count() < 8 {
                return Err(Failure(StatusCode::BAD_REQUEST, "A share password needs at least 8 characters".into()));
            }
            Some(tokio::task::spawn_blocking(move || cleanroom_auth::hash_password(&password))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))??)
        }
        None => None,
    };
    let token = cleanroom_auth::new_token();
    let expires = utc(chrono::Duration::days(request.days));
    let share = state.store
        .create_share(&cleanroom_auth::token_hash(&token), id, caller.user_id, &utc(chrono::Duration::zero()),
                      &expires, password_hash.as_deref())
        .await?;
    let _ = state.store
        .audit(&utc(chrono::Duration::zero()), Some(caller.user_id), "share_created", Some(&format!("album {id}, share {share}")))
        .await;
    let record = ShareRecord { id: share, album_id: id, expires, password_hash, revoked: None };
    Ok((StatusCode::CREATED, Json(share_info(&record, Some(token)))))
}

pub async fn revoke_share(State(state): State<Arc<AppState>>, caller: Caller, UrlPath(id): UrlPath<i64>)
                          -> Result<StatusCode, Failure> {
    caller.require(Scope::Organise)?;
    if !state.store.revoke_share(id, &utc(chrono::Duration::zero())).await? {
        return Err(Failure(StatusCode::NOT_FOUND, "Share link not found".into()));
    }
    let _ = state.store
        .audit(&utc(chrono::Duration::zero()), Some(caller.user_id), "share_revoked", Some(&id.to_string()))
        .await;
    Ok(StatusCode::NO_CONTENT)
}

/// The live share behind a token, with its password checked when it has one.
async fn open_share(state: &AppState, token: &str, headers: &HeaderMap) -> Result<ShareRecord, Failure> {
    let gone = || Failure(StatusCode::NOT_FOUND, "This link does not exist or has expired".into());
    let share = state.store.share(&cleanroom_auth::token_hash(token), &utc(chrono::Duration::zero())).await?
        .ok_or_else(gone)?;
    if let Some(stored) = share.password_hash.clone() {
        let key = format!("share:{}", share.id);
        if state.auth.locked(&key) {
            return Err(Failure(StatusCode::TOO_MANY_REQUESTS, "Too many wrong passwords: try again in 15 minutes".into()));
        }
        let given = headers.get(SHARE_PASSWORD_HEADER).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        if given.is_empty() {
            return Err(Failure(StatusCode::UNAUTHORIZED, "This link needs a password".into()));
        }
        let valid = tokio::task::spawn_blocking(move || cleanroom_auth::verify_password(&given, &stored))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if !valid {
            state.auth.failed(&key);
            return Err(Failure(StatusCode::UNAUTHORIZED, "Wrong password".into()));
        }
        state.auth.succeeded(&key);
    }
    Ok(share)
}

pub async fn shared(State(state): State<Arc<AppState>>, UrlPath(token): UrlPath<String>, headers: HeaderMap)
                    -> Result<Json<SharedAlbum>, Failure> {
    let share = open_share(&state, &token, &headers).await?;
    let album = state.store.album(share.album_id).await?.ok_or_else(not_found)?;
    let page = state.store.album_items(share.album_id, 0, cleanroom_api::MAX_PAGE).await?.ok_or_else(not_found)?;
    Ok(Json(SharedAlbum { name: album.name, items: page.items, expires: share.expires }))
}

#[derive(Deserialize)]
pub struct ThumbnailQuery {
    path: String,
}

pub async fn shared_thumbnail(State(state): State<Arc<AppState>>, UrlPath(token): UrlPath<String>, headers: HeaderMap,
                              Query(query): Query<ThumbnailQuery>) -> Result<Response, Failure> {
    let share = open_share(&state, &token, &headers).await?;
    if !state.store.album_contains(share.album_id, &query.path).await? {
        return Err(Failure(StatusCode::NOT_FOUND, "Not in this album".into()));
    }
    crate::serve_thumbnail(&state, &query.path).await
}

// ------------------------------------------------------------------ event suggestions

pub async fn event_suggestions(State(state): State<Arc<AppState>>, caller: Caller)
                               -> Result<Json<Vec<EventSuggestion>>, Failure> {
    caller.require(Scope::Read)?;
    Ok(Json(state.store.event_suggestions().await?))
}

pub async fn accept_event(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<AcceptEvent>)
                          -> Result<(StatusCode, Json<Album>), Failure> {
    caller.require(Scope::Organise)?;
    let name = request.name.as_deref().map(valid_name).transpose()?;
    if !state.store.event_suggestions().await?.iter().any(|s| s.id == request.id) {
        return Err(Failure(StatusCode::NOT_FOUND, "No such suggestion (already decided on, or the photos changed)".into()));
    }
    let id = state.store.accept_event(&request.id, name.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(state.store.album(id).await?.ok_or_else(not_found)?)))
}

pub async fn ignore_event(State(state): State<Arc<AppState>>, caller: Caller, Json(request): Json<IgnoreEvent>)
                          -> Result<StatusCode, Failure> {
    caller.require(Scope::Organise)?;
    if !state.store.event_suggestions().await?.iter().any(|s| s.id == request.id) {
        return Err(Failure(StatusCode::NOT_FOUND, "No such suggestion".into()));
    }
    state.store.ignore_event(&request.id).await?;
    Ok(StatusCode::NO_CONTENT)
}
