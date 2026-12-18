//! Daily upkeep of a running server: the catalogue's integrity is checked (the result shows in `/health`),
//! expired sessions and old audit entries are deleted, and the catalogue is copied to `.cleanroom/backups/` (the
//! last 7 kept), so that a bug or a damaged disk never costs more than a day of albums, people and settings. A
//! damaged catalogue is not copied: the copies keep the last sound state.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::AppState;

/// Copies of the catalogue kept.
const SNAPSHOTS: usize = 7;
/// Audit entries are kept a year.
const AUDIT_DAYS: i64 = 365;

/// Runs the upkeep now, then every day, for as long as the server runs.
pub fn start(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            run(&state).await;
            tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
        }
    });
}

pub async fn run(state: &AppState) {
    let sound = match state.store.quick_check().await {
        Ok(found) if found == "ok" => true,
        Ok(found) => {
            log::error!("The catalogue is damaged: {found}. Its daily copies are in {}", backups(&state.library).display());
            false
        }
        Err(error) => {
            log::error!("Could not check the catalogue: {error:#}");
            false
        }
    };
    *state.catalogue_sound.lock().unwrap() = Some(sound);
    let now = crate::auth::utc(chrono::Duration::zero());
    let audit_before = crate::auth::utc(-chrono::Duration::days(AUDIT_DAYS));
    match state.store.purge_expired(&now, &audit_before).await {
        Ok((0, 0)) => {}
        Ok((sessions, audit)) => log::info!("Deleted {sessions} expired sessions and {audit} old audit entries"),
        Err(error) => log::warn!("Could not delete expired sessions: {error:#}"),
    }
    if !sound {
        return;
    }
    if let Err(error) = snapshot(&state.store, &state.library).await {
        log::warn!("Could not copy the catalogue: {error:#}");
    }
}

pub fn backups(library: &Path) -> PathBuf {
    library.join(".cleanroom").join("backups")
}

/// Today's copy of the catalogue, once a day; older copies beyond [`SNAPSHOTS`] are deleted.
pub async fn snapshot(store: &cleanroom_store::Store, library: &Path) -> anyhow::Result<()> {
    let dir = backups(library);
    tokio::fs::create_dir_all(&dir).await?;
    let name = format!("catalogue-{}.sqlite", chrono::Utc::now().format("%Y-%m-%d"));
    let target = dir.join(&name);
    if target.exists() {
        return Ok(());
    }
    // Written under a temporary name: a copy cut short is never taken for a good one.
    let partial = dir.join(format!("{name}.partial"));
    let _ = tokio::fs::remove_file(&partial).await;
    if !store.snapshot(&partial).await? {
        return Ok(());
    }
    tokio::fs::rename(&partial, &target).await?;
    log::info!("Catalogue copied to {}", target.display());
    let mut copies: Vec<PathBuf> = std::fs::read_dir(&dir)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.file_name().and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("catalogue-") && n.ends_with(".sqlite")))
        .collect();
    copies.sort();
    for old in copies.iter().rev().skip(SNAPSHOTS) {
        let _ = tokio::fs::remove_file(old).await;
    }
    Ok(())
}
