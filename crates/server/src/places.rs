//! The map: photos with GPS coordinates, grouped by area.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use cleanroom_api::{MediaPage, Place, Scope};
use cleanroom_store::places::{Area, Located};
use serde::Deserialize;

use crate::auth::Caller;
use crate::{AppState, Failure};

/// Groups are about a quarter of a 256-pixel map tile wide: 360° / 2^zoom / 4.
fn cell_size(zoom: u8) -> f64 {
    360.0 / f64::from(1u32 << zoom.min(22)) / 4.0
}

/// Groups photos on a grid of `cell` degrees: one group per cell, at the mean position of its photos.
pub fn group(points: &[Located], cell: f64) -> Vec<Place> {
    struct Acc<'a> {
        lat: f64,
        lon: f64,
        count: i64,
        cover: &'a Located,
        first: Option<&'a str>,
        last: Option<&'a str>,
    }
    let mut cells: HashMap<(i64, i64), Acc> = HashMap::new();
    for point in points {
        let key = ((point.lat / cell).floor() as i64, (point.lon / cell).floor() as i64);
        let acc = cells.entry(key).or_insert(Acc { lat: 0.0, lon: 0.0, count: 0, cover: point, first: None, last: None });
        acc.lat += point.lat;
        acc.lon += point.lon;
        acc.count += 1;
        // Points come oldest first: on equal dates the later one (by path) wins, the same one every time.
        if point.date.as_deref() >= acc.cover.date.as_deref() {
            acc.cover = point;
        }
        if let Some(date) = point.date.as_deref() {
            acc.first = Some(acc.first.map_or(date, |f| f.min(date)));
            acc.last = Some(acc.last.map_or(date, |l| l.max(date)));
        }
    }
    let mut places: Vec<Place> = cells
        .into_iter()
        .map(|((row, column), acc)| Place {
            lat: acc.lat / acc.count as f64,
            lon: acc.lon / acc.count as f64,
            count: acc.count,
            cover: acc.cover.path.clone(),
            south: row as f64 * cell,
            west: column as f64 * cell,
            north: (row + 1) as f64 * cell,
            east: (column + 1) as f64 * cell,
            first: acc.first.map(str::to_string),
            last: acc.last.map(str::to_string),
        })
        .collect();
    // Biggest groups first, so they are drawn under the small ones.
    places.sort_by(|a, b| b.count.cmp(&a.count).then(a.cover.cmp(&b.cover)));
    places
}

#[derive(Deserialize)]
pub struct PlacesQuery {
    zoom: Option<u8>,
}

/// `GET /api/v1/places?zoom=`
pub async fn places(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<PlacesQuery>)
                    -> Result<Json<Vec<Place>>, Failure> {
    caller.require(Scope::Read)?;
    let hidden = crate::albums::hidden_albums(&state, caller.user_id).await?;
    let points = state.store.located(&hidden).await?;
    Ok(Json(group(&points, cell_size(query.zoom.unwrap_or(2)))))
}

#[derive(Deserialize)]
pub struct AreaQuery {
    south: f64,
    west: f64,
    north: f64,
    east: f64,
    #[serde(default)]
    offset: i64,
    limit: Option<i64>,
}

/// `GET /api/v1/places/photos?south=&west=&north=&east=`: the photos of one group, newest first.
pub async fn photos(State(state): State<Arc<AppState>>, caller: Caller, Query(query): Query<AreaQuery>)
                    -> Result<Json<MediaPage>, Failure> {
    caller.require(Scope::Read)?;
    let finite = [query.south, query.west, query.north, query.east].iter().all(|v| v.is_finite());
    if !finite || query.south >= query.north || query.west >= query.east {
        return Err(Failure(StatusCode::BAD_REQUEST, "Invalid area".into()));
    }
    // A hair wider than the group, so that rounding never leaves a photo of the group out.
    let margin = 1e-9;
    let area = Area { south: query.south - margin, west: query.west - margin, north: query.north + margin,
                      east: query.east + margin };
    let hidden = crate::albums::hidden_albums(&state, caller.user_id).await?;
    let limit = query.limit.unwrap_or(cleanroom_api::DEFAULT_PAGE);
    Ok(Json(state.store.photos_in(area, query.offset, limit, &hidden).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, lat: f64, lon: f64, date: &str) -> Located {
        Located { path: path.into(), lat, lon, date: Some(date.into()) }
    }

    #[test]
    fn nearby_photos_share_a_group_whose_area_holds_them_all() {
        let points = [
            at("lisbon-1", 38.7223, -9.1393, "2024-05-01"),
            at("lisbon-2", 38.7100, -9.1400, "2024-05-03"),
            at("paris", 48.8566, 2.3522, "2025-01-01"),
        ];
        // World view: 22.5° cells keep Lisbon and Paris apart.
        let world = group(&points, cell_size(2));
        assert_eq!(world.len(), 2);
        let lisbon = world.iter().find(|p| p.count == 2).unwrap();
        assert_eq!(lisbon.cover, "lisbon-2", "the newest photo");
        assert_eq!((lisbon.first.as_deref(), lisbon.last.as_deref()), (Some("2024-05-01"), Some("2024-05-03")));
        for p in &points[..2] {
            assert!(lisbon.south <= p.lat && p.lat < lisbon.north && lisbon.west <= p.lon && p.lon < lisbon.east);
        }
        // Street level: the two Lisbon photos, 1.4 km apart, part.
        assert_eq!(group(&points, cell_size(16)).len(), 3);
        assert_eq!(group(&[], cell_size(3)), vec![]);
    }
}
