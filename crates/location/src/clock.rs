//! The local time at a place. The server's own clock says nothing about it: hosts run on UTC.
//!
//! The weather service reports each place's exact offset, summer time included, and it is
//! remembered here. Before that, India is known and elsewhere the longitude gives it to within
//! about an hour.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};

const INDIA_S: i32 = 19_800;

type Cell = (i32, i32);

fn learnt() -> &'static RwLock<HashMap<Cell, i32>> {
    static LEARNT: OnceLock<RwLock<HashMap<Cell, i32>>> = OnceLock::new();
    LEARNT.get_or_init(RwLock::default)
}

/// About 50 km.
fn cell(lat: f64, lon: f64) -> Cell {
    ((lat * 2.0).round() as i32, (lon * 2.0).round() as i32)
}

pub fn learn(lat: f64, lon: f64, offset_s: i64) {
    if let Ok(s) = i32::try_from(offset_s)
        && FixedOffset::east_opt(s).is_some()
    {
        learnt().write().unwrap_or_else(|e| e.into_inner()).insert(cell(lat, lon), s);
    }
}

/// Offset from UTC, and whether it is exact.
pub fn offset(lat: f64, lon: f64) -> (FixedOffset, bool) {
    let known = learnt().read().unwrap_or_else(|e| e.into_inner()).get(&cell(lat, lon)).copied();
    let in_india = (6.0..=37.0).contains(&lat) && (68.0..=97.5).contains(&lon);
    let (seconds, exact) = match known {
        Some(s) => (s, true),
        None if in_india => (INDIA_S, true),
        None => ((lon / 15.0).round() as i32 * 3600, false),
    };
    (FixedOffset::east_opt(seconds).unwrap_or(FixedOffset::east_opt(0).expect("zero offset")), exact)
}

pub fn now_at(lat: f64, lon: f64) -> DateTime<FixedOffset> {
    Utc::now().with_timezone(&offset(lat, lon).0)
}

/// Clock time at a place for a Unix time in milliseconds.
pub fn local_from_ms(ts_ms: i64, (lat, lon): (f64, f64)) -> NaiveDateTime {
    DateTime::from_timestamp_millis(ts_ms)
        .unwrap_or_else(Utc::now)
        .with_timezone(&offset(lat, lon).0)
        .naive_local()
}

/// Every clock time it may be at a place: one when the offset is exact, else an hour either side.
pub fn possible_times(lat: f64, lon: f64, utc: NaiveDateTime) -> Vec<NaiveDateTime> {
    let (offset, exact) = offset(lat, lon);
    let local = utc + offset;
    if exact {
        return vec![local];
    }
    [-1, 0, 1].map(|h| local + chrono::Duration::hours(h)).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_place_decides_the_time() {
        let utc = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let clock = |lat, lon| -> Vec<String> {
            possible_times(lat, lon, utc).iter().map(|t| t.format("%H:%M").to_string()).collect()
        };
        assert_eq!(clock(23.35, 85.32), ["17:30"]);
        assert_eq!(clock(40.74, -73.99), ["06:00", "07:00", "08:00"]);
        // Singapore keeps UTC+8 though its longitude says +7.
        learn(1.30, 103.83, 28_800);
        assert_eq!(clock(1.30, 103.83), ["20:00"]);
        assert_eq!(local_from_ms(0, (23.35, 85.32)).format("%H:%M").to_string(), "05:30");
    }
}
