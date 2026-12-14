//! Automatic event albums: dated photos grouped by time gaps and places, offered as albums to accept, rename or
//! ignore. Nothing is created until someone accepts; a decision (accepted or ignored) is remembered, so a suggestion
//! is never offered twice.
//!
//! Grouping: photos in date order are cut where more than [`GAP_HOURS`] pass without any, or where more than
//! [`MOVE_GAP_HOURS`] pass between two photos taken more than [`MOVE_KM`] apart (a new trip that starts right after
//! the previous one). Groups longer than [`MAX_DAYS`] are cut again at their widest gap, and groups with fewer than
//! [`MIN_ITEMS`] photos are not offered.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use chrono::NaiveDateTime;
use cleanroom_api::EventSuggestion;
use sqlx::Row;

use crate::Store;

pub const GAP_HOURS: i64 = 24;
pub const MOVE_GAP_HOURS: i64 = 4;
pub const MOVE_KM: f64 = 200.0;
pub const MAX_DAYS: i64 = 16;
pub const MIN_ITEMS: usize = 12;
/// A long group is cut only at gaps at least this long (shorter ones are the same day).
const MIN_CUT_HOURS: i64 = 3;
const DECISIONS: &str = "event_decisions";

/// One dated photo, as the grouping sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Moment {
    pub path: String,
    pub at: NaiveDateTime,
    pub place: Option<(f64, f64)>,
}

/// Capture date to the second; dates known only to the day count as noon, coarser ones are left out.
pub fn parse_date(value: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
        .ok()
        .or_else(|| chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(12, 0, 0)))
}

fn kilometres(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (lat1, lon1, lat2, lon2) = (a.0.to_radians(), a.1.to_radians(), b.0.to_radians(), b.1.to_radians());
    let h = ((lat2 - lat1) / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * ((lon2 - lon1) / 2.0).sin().powi(2);
    2.0 * 6371.0 * h.sqrt().asin()
}

fn hours(a: &Moment, b: &Moment) -> i64 {
    (b.at - a.at).num_hours()
}

/// Cuts a group longer than [`MAX_DAYS`] at its widest gap, again and again.
fn split_long(group: Vec<Moment>, out: &mut Vec<Vec<Moment>>) {
    let span = group.last().map_or(0, |last| (last.at - group[0].at).num_days());
    if span <= MAX_DAYS {
        out.push(group);
        return;
    }
    // The widest gap; among equal ones, the one nearest the middle, so both halves keep their photos.
    let middle = group.len() / 2;
    let widest = (1..group.len())
        .max_by_key(|&i| (hours(&group[i - 1], &group[i]), std::cmp::Reverse(i.abs_diff(middle))))
        .filter(|&i| hours(&group[i - 1], &group[i]) >= MIN_CUT_HOURS);
    // Without one (photos every few minutes for weeks) there is no sensible place to cut.
    if let Some(cut) = widest {
        let mut group = group;
        let rest = group.split_off(cut);
        split_long(group, out);
        split_long(rest, out);
    }
}

/// Groups moments (in date order) into events.
pub fn group(moments: &[Moment]) -> Vec<Vec<Moment>> {
    let mut runs: Vec<Vec<Moment>> = Vec::new();
    let mut last_place: Option<(f64, f64)> = None;
    for moment in moments {
        let cut = match runs.last().and_then(|run| run.last()) {
            None => true,
            Some(previous) => {
                let gap = hours(previous, moment);
                let moved = match (last_place, moment.place) {
                    (Some(a), Some(b)) => kilometres(a, b) > MOVE_KM,
                    _ => false,
                };
                gap > GAP_HOURS || (gap > MOVE_GAP_HOURS && moved)
            }
        };
        if cut {
            runs.push(Vec::new());
        }
        if moment.place.is_some() {
            last_place = moment.place;
        }
        runs.last_mut().expect("pushed above").push(moment.clone());
    }
    let mut events = Vec::new();
    for run in runs {
        split_long(run, &mut events);
    }
    events.retain(|event| event.len() >= MIN_ITEMS);
    events
}

/// "14 July 2024", "14 – 16 July 2024", "30 June – 2 July 2024", "30 December 2024 – 2 January 2025".
pub fn event_name(first: &NaiveDateTime, last: &NaiveDateTime) -> String {
    let (a, b) = (first.date(), last.date());
    if a == b {
        a.format("%-d %B %Y").to_string()
    } else if a.format("%Y-%m").to_string() == b.format("%Y-%m").to_string() {
        format!("{} – {}", a.format("%-d"), b.format("%-d %B %Y"))
    } else if a.format("%Y").to_string() == b.format("%Y").to_string() {
        format!("{} – {}", a.format("%-d %B"), b.format("%-d %B %Y"))
    } else {
        format!("{} – {}", a.format("%-d %B %Y"), b.format("%-d %B %Y"))
    }
}

fn suggestion(event: &[Moment]) -> EventSuggestion {
    let (first, last) = (&event[0], &event[event.len() - 1]);
    EventSuggestion {
        id: format!("{}/{}", first.at.format("%Y%m%dT%H%M%S"), last.at.format("%Y%m%dT%H%M%S")),
        name: event_name(&first.at, &last.at),
        first: first.at.format("%Y-%m-%d %H:%M:%S").to_string(),
        last: last.at.format("%Y-%m-%d %H:%M:%S").to_string(),
        count: event.len() as i64,
        cover: event[event.len() / 2].path.clone(),
        located: event.iter().any(|m| m.place.is_some()),
    }
}

impl Store {
    async fn moments(&self) -> Result<Vec<Moment>> {
        let rows = sqlx::query("SELECT path, date, lat, lon FROM media WHERE date IS NOT NULL ORDER BY date, path")
            .fetch_all(self.pool())
            .await?;
        let mut moments = Vec::with_capacity(rows.len());
        for row in rows {
            let date: String = row.try_get(1)?;
            let Some(at) = parse_date(&date) else { continue };
            let (lat, lon): (Option<f64>, Option<f64>) = (row.try_get(2)?, row.try_get(3)?);
            moments.push(Moment { path: row.try_get(0)?, at, place: lat.zip(lon) });
        }
        moments.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.path.cmp(&b.path)));
        Ok(moments)
    }

    async fn decisions(&self) -> Result<BTreeMap<String, String>> {
        Ok(self.setting(DECISIONS).await?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default())
    }

    async fn decide(&self, id: &str, decision: &str) -> Result<()> {
        let mut decisions = self.decisions().await?;
        decisions.insert(id.to_string(), decision.to_string());
        self.set_setting(DECISIONS, &serde_json::to_string(&decisions)?).await
    }

    /// Events not decided on yet, newest first.
    pub async fn event_suggestions(&self) -> Result<Vec<EventSuggestion>> {
        let decisions = self.decisions().await?;
        let mut suggestions: Vec<EventSuggestion> = group(&self.moments().await?)
            .iter()
            .map(|event| suggestion(event))
            .filter(|s| !decisions.contains_key(&s.id))
            .collect();
        suggestions.reverse();
        Ok(suggestions)
    }

    /// Creates the album of a suggestion (kind `event`, its items in date order) and returns its id.
    pub async fn accept_event(&self, id: &str, name: Option<&str>) -> Result<i64> {
        let events = group(&self.moments().await?);
        let Some(event) = events.iter().find(|event| suggestion(event).id == id) else {
            bail!("unknown event suggestion");
        };
        if self.decisions().await?.contains_key(id) {
            bail!("this suggestion was already decided on");
        }
        let base = name.map(str::trim).filter(|n| !n.is_empty()).map(str::to_string)
            .unwrap_or_else(|| suggestion(event).name);
        let taken: Vec<String> = sqlx::query("SELECT name FROM albums")
            .fetch_all(self.pool())
            .await?
            .iter()
            .map(|row| row.try_get::<String, _>(0).map(|n| n.to_lowercase()))
            .collect::<Result<_, _>>()?;
        let mut name = base.clone();
        let mut number = 2;
        while taken.contains(&name.to_lowercase()) {
            name = format!("{base} ({number})");
            number += 1;
        }
        let album: i64 = sqlx::query("INSERT INTO albums(name, kind, cover) VALUES($1, 'event', $2) RETURNING id")
            .bind(&name)
            .bind(&suggestion(event).cover)
            .fetch_one(self.pool())
            .await?
            .try_get(0)?;
        let paths: Vec<String> = event.iter().map(|m| m.path.clone()).collect();
        self.add_to_album(album, &paths).await?;
        self.decide(id, "accepted").await?;
        Ok(album)
    }

    /// Never offers this suggestion again.
    pub async fn ignore_event(&self, id: &str) -> Result<()> {
        self.decide(id, "ignored").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> NaiveDateTime {
        parse_date(text).unwrap()
    }

    fn burst(day: &str, count: usize, place: Option<(f64, f64)>) -> Vec<Moment> {
        (0..count)
            .map(|i| Moment {
                path: format!("{day}-{i}.jpg"),
                at: at(&format!("{day} 10:00:00")) + chrono::Duration::minutes(10 * i as i64),
                place,
            })
            .collect()
    }

    #[test]
    fn time_gaps_make_events_and_small_groups_are_left_out() {
        let mut moments = burst("2024-07-14", 8, None);
        moments.extend(burst("2024-07-15", 8, None)); // the next morning: same trip
        moments.extend(burst("2024-08-01", 5, None)); // too few
        moments.extend(burst("2024-09-10", 20, None));
        let events = group(&moments);
        assert_eq!(events.iter().map(Vec::len).collect::<Vec<_>>(), [16, 20]);
        assert_eq!(suggestion(&events[0]).name, "14 – 15 July 2024");
    }

    #[test]
    fn a_far_away_place_soon_after_starts_a_new_event() {
        let paris = Some((48.85, 2.35));
        let tokyo = Some((35.68, 139.69));
        let mut moments = burst("2024-07-14", 12, paris);
        let mut far = burst("2024-07-14", 12, tokyo);
        for m in &mut far {
            m.at += chrono::Duration::hours(8);
        }
        moments.extend(far);
        assert_eq!(group(&moments).len(), 2);
        // Without places the same photos are one event.
        let blind: Vec<Moment> = moments.iter().cloned().map(|m| Moment { place: None, ..m }).collect();
        assert_eq!(group(&blind).len(), 1);
    }

    #[test]
    fn a_long_run_is_cut_into_stays_of_at_most_max_days() {
        // One photo every 12 hours for two months: no gap is long enough to end an event by itself.
        let daily: Vec<Moment> = (0..120)
            .map(|i| Moment { path: format!("{i}.jpg"), at: at("2024-01-01 08:00:00") + chrono::Duration::hours(12 * i), place: None })
            .collect();
        let events = group(&daily);
        assert!(events.iter().all(|e| (e.last().unwrap().at - e[0].at).num_days() <= MAX_DAYS));
        assert!(events.len() >= 4);
    }

    #[test]
    fn names_follow_the_span() {
        assert_eq!(event_name(&at("2024-07-14 10:00:00"), &at("2024-07-14 22:00:00")), "14 July 2024");
        assert_eq!(event_name(&at("2024-06-30 10:00:00"), &at("2024-07-02 10:00:00")), "30 June – 2 July 2024");
        assert_eq!(event_name(&at("2024-12-30 10:00:00"), &at("2025-01-02 10:00:00")),
                   "30 December 2024 – 2 January 2025");
        assert_eq!(parse_date("2024-07"), None, "a month alone is too coarse");
        assert_eq!(parse_date("2024-07-14"), Some(at("2024-07-14 12:00:00")));
    }
}
