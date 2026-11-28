mod history;
mod overlay;
mod pois;
mod roads;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::NaiveTime;
use h3o::{CellIndex, LatLng, Resolution};
use rusqlite::{Connection, OpenFlags};

use crate::ports::EngineError;

/// Convert an `h3o::CellIndex` (`u64`) into SQLite signed `i64` preserving all 64 bits.
#[inline]
pub fn cell_to_i64(cell: CellIndex) -> i64 {
    u64::from(cell) as i64
}

/// Convert a SQLite signed `i64` back into an `h3o::CellIndex` (`u64`) preserving all 64 bits.
#[inline]
pub fn i64_to_cell(raw: i64) -> Result<CellIndex> {
    CellIndex::try_from(raw as u64).map_err(|e| anyhow::anyhow!("invalid H3 cell index: {e}"))
}

/// Validate finite WGS84 coordinates (`lat` in `[-90, 90]`, `lon` in `[-180, 180]`).
pub fn validate_lat_lon(lat: f64, lon: f64) -> Result<()> {
    if !lat.is_finite()
        || !lon.is_finite()
        || !(-90.0..=90.0).contains(&lat)
        || !(-180.0..=180.0).contains(&lon)
    {
        anyhow::bail!("coordinates out of WGS84 bounds: ({lat}, {lon})");
    }
    Ok(())
}

/// Compute `(h3_res9_i64, h3_res10_i64)` for a WGS84 coordinate pair.
pub fn lat_lon_to_h3_i64(lat: f64, lon: f64) -> Result<(i64, i64)> {
    validate_lat_lon(lat, lon)?;
    let ll = LatLng::new(lat, lon).map_err(|e| anyhow::anyhow!("invalid lat/lon: {e}"))?;
    let r9 = ll.to_cell(Resolution::Nine);
    let r10 = ll.to_cell(Resolution::Ten);
    Ok((cell_to_i64(r9), cell_to_i64(r10)))
}

/// Compute H3 Resolution 8 index as SQLite `i64`.
pub fn lat_lon_to_h3_res8_i64(lat: f64, lon: f64) -> Result<i64> {
    validate_lat_lon(lat, lon)?;
    let ll = LatLng::new(lat, lon).map_err(|e| anyhow::anyhow!("invalid lat/lon: {e}"))?;
    Ok(cell_to_i64(ll.to_cell(Resolution::Eight)))
}

const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 3000;
PRAGMA cache_size = -16384;

-- 1. Static Public World (Populated by osm_ingest from .osm.pbf)
CREATE TABLE IF NOT EXISTS osm_pois (
    osm_id        TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    category      TEXT NOT NULL,
    raw_tags_json TEXT NOT NULL,
    lat           REAL NOT NULL,
    lon           REAL NOT NULL,
    h3_res9       INTEGER NOT NULL,
    h3_res10      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pois_h3_res9_cat ON osm_pois(h3_res9, category);
CREATE INDEX IF NOT EXISTS idx_pois_h3_res10 ON osm_pois(h3_res10);
CREATE INDEX IF NOT EXISTS idx_pois_name_nocase ON osm_pois(name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_pois_lat_lon ON osm_pois(lat, lon);

-- 1b. External-Content FTS5 Full-Text Index for POIs
CREATE VIRTUAL TABLE IF NOT EXISTS osm_pois_fts USING fts5(
    name,
    category,
    content='osm_pois',
    content_rowid='rowid'
);
CREATE TRIGGER IF NOT EXISTS osm_pois_ai AFTER INSERT ON osm_pois BEGIN
    INSERT INTO osm_pois_fts(rowid, name, category) VALUES (new.rowid, new.name, new.category);
END;
CREATE TRIGGER IF NOT EXISTS osm_pois_ad AFTER DELETE ON osm_pois BEGIN
    INSERT INTO osm_pois_fts(osm_pois_fts, rowid, name, category) VALUES('delete', old.rowid, old.name, old.category);
END;
CREATE TRIGGER IF NOT EXISTS osm_pois_au AFTER UPDATE ON osm_pois BEGIN
    INSERT INTO osm_pois_fts(osm_pois_fts, rowid, name, category) VALUES('delete', old.rowid, old.name, old.category);
    INSERT INTO osm_pois_fts(rowid, name, category) VALUES (new.rowid, new.name, new.category);
END;

-- 1c. Named Linear OSM Highway Geometry (Named or ref-tagged highway=* ways only)
CREATE TABLE IF NOT EXISTS osm_roads (
    way_id        TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    name_norm     TEXT NOT NULL,
    ref_code      TEXT,
    highway_class TEXT NOT NULL,
    locality      TEXT,
    oneway        INTEGER NOT NULL DEFAULT 0,
    bridge        INTEGER NOT NULL DEFAULT 0,
    surface       TEXT,
    lit           INTEGER,
    min_lat       REAL NOT NULL,
    max_lat       REAL NOT NULL,
    min_lon       REAL NOT NULL,
    max_lon       REAL NOT NULL,
    centroid_lat  REAL NOT NULL,
    centroid_lon  REAL NOT NULL,
    length_m      REAL NOT NULL,
    polyline6     TEXT NOT NULL,
    h3_res9_mid   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_roads_name_norm ON osm_roads(name_norm);
CREATE INDEX IF NOT EXISTS idx_roads_ref ON osm_roads(ref_code COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_roads_bbox ON osm_roads(min_lat, max_lat, min_lon, max_lon);
CREATE INDEX IF NOT EXISTS idx_roads_h3 ON osm_roads(h3_res9_mid);
CREATE INDEX IF NOT EXISTS idx_roads_bridge ON osm_roads(bridge) WHERE bridge = 1;

-- 1d. External-Content FTS5 Full-Text Index for Named Roads
CREATE VIRTUAL TABLE IF NOT EXISTS osm_roads_fts USING fts5(
    name,
    name_norm,
    ref_code,
    locality,
    content='osm_roads',
    content_rowid='rowid'
);
CREATE TRIGGER IF NOT EXISTS osm_roads_ai AFTER INSERT ON osm_roads BEGIN
    INSERT INTO osm_roads_fts(rowid, name, name_norm, ref_code, locality)
    VALUES (new.rowid, new.name, new.name_norm, COALESCE(new.ref_code, ''), COALESCE(new.locality, ''));
END;
CREATE TRIGGER IF NOT EXISTS osm_roads_ad AFTER DELETE ON osm_roads BEGIN
    INSERT INTO osm_roads_fts(osm_roads_fts, rowid, name, name_norm, ref_code, locality)
    VALUES('delete', old.rowid, old.name, old.name_norm, COALESCE(old.ref_code, ''), COALESCE(old.locality, ''));
END;
CREATE TRIGGER IF NOT EXISTS osm_roads_au AFTER UPDATE ON osm_roads BEGIN
    INSERT INTO osm_roads_fts(osm_roads_fts, rowid, name, name_norm, ref_code, locality)
    VALUES('delete', old.rowid, old.name, old.name_norm, COALESCE(old.ref_code, ''), COALESCE(old.locality, ''));
    INSERT INTO osm_roads_fts(rowid, name, name_norm, ref_code, locality)
    VALUES (new.rowid, new.name, new.name_norm, COALESCE(new.ref_code, ''), COALESCE(new.locality, ''));
END;

-- 2. Private Overlay (Personal Ground Truth — ALWAYS read BEFORE public OSM!)
CREATE TABLE IF NOT EXISTS private_overlay (
    id            TEXT PRIMARY KEY,
    target_label  TEXT NOT NULL,
    osm_id        TEXT,
    rule_type     TEXT NOT NULL,
    lat           REAL,
    lon           REAL,
    h3_res9       INTEGER,
    polygon_json  TEXT,
    tags_json     TEXT NOT NULL,
    valid_hours   TEXT,
    weight_delta  REAL NOT NULL DEFAULT 0.0,
    note          TEXT NOT NULL DEFAULT '',
    updated_at    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_overlay_label ON private_overlay(target_label COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_overlay_h3 ON private_overlay(h3_res9);
CREATE INDEX IF NOT EXISTS idx_overlay_type ON private_overlay(rule_type);

-- 3. Active Corridor Watches
CREATE TABLE IF NOT EXISTS active_watches (
    watch_id        TEXT PRIMARY KEY,
    owner_module    TEXT NOT NULL,
    categories_json TEXT NOT NULL,
    max_detour_m    INTEGER NOT NULL DEFAULT 250,
    expires_at      INTEGER,
    updated_at      INTEGER NOT NULL
);

-- 4. Lazy Web Enrichment Cache (30-day TTL)
CREATE TABLE IF NOT EXISTS web_cache (
    osm_id        TEXT PRIMARY KEY,
    open_hours    TEXT,
    rating        REAL,
    phone         TEXT,
    summary_json  TEXT NOT NULL,
    source_url    TEXT,
    fetched_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
);

-- 5. Habit Graph (Compressed Past Trips)
CREATE TABLE IF NOT EXISTS habit_trips (
    trip_id       TEXT PRIMARY KEY,
    origin_h3_8   INTEGER NOT NULL,
    dest_h3_8     INTEGER NOT NULL,
    dest_label    TEXT NOT NULL,
    weekday_mask  INTEGER NOT NULL,
    time_bucket   INTEGER NOT NULL,
    h3_res9_path  TEXT NOT NULL,
    trip_count    INTEGER NOT NULL DEFAULT 1,
    last_seen_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_habit_origin_bucket ON habit_trips(origin_h3_8, time_bucket);

-- 6. Self-Learning Offline Traffic History (5-min Speed Bins per OSM Way/Edge)
CREATE TABLE IF NOT EXISTS edge_speed_history (
    way_id        INTEGER NOT NULL,
    day_of_week   INTEGER NOT NULL,
    slot_5min     INTEGER NOT NULL,
    ewma_kph      REAL NOT NULL,
    sample_count  INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (way_id, day_of_week, slot_5min)
);

-- 7. Dynamic ETA Geofence Rules
CREATE TABLE IF NOT EXISTS geofence_rules (
    rule_id           TEXT PRIMARY KEY,
    target_label      TEXT NOT NULL,
    lat               REAL NOT NULL,
    lon               REAL NOT NULL,
    eta_threshold_min INTEGER NOT NULL,
    min_speed_kph     REAL NOT NULL DEFAULT 10.0,
    webhook_action    TEXT NOT NULL,
    enabled           INTEGER NOT NULL DEFAULT 1,
    last_fired_at     INTEGER NOT NULL DEFAULT 0
);

-- 8. Shadow-Route Regret Audit Log
CREATE TABLE IF NOT EXISTS regret_log (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    trip_id       TEXT NOT NULL,
    vehicle       TEXT NOT NULL,
    predicted_s   REAL NOT NULL,
    actual_s      REAL NOT NULL,
    ratio         REAL NOT NULL,
    corridor_hash TEXT NOT NULL,
    recorded_at   INTEGER NOT NULL
);

-- 9. Lazy External Geocode Cache (30-day TTL)
CREATE TABLE IF NOT EXISTS geocode_cache (
    query_norm    TEXT PRIMARY KEY,
    display_name  TEXT NOT NULL,
    locality      TEXT,
    lat           REAL NOT NULL,
    lon           REAL NOT NULL,
    fetched_at    INTEGER NOT NULL,
    expires_at    INTEGER NOT NULL
);

-- 10. Compact Personal Trip Log
CREATE TABLE IF NOT EXISTS trip_log (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    trip_id       TEXT NOT NULL UNIQUE,
    vehicle       TEXT NOT NULL,
    origin_label  TEXT NOT NULL,
    dest_label    TEXT NOT NULL,
    origin_lat    REAL NOT NULL,
    origin_lon    REAL NOT NULL,
    dest_lat      REAL NOT NULL,
    dest_lon      REAL NOT NULL,
    started_at    INTEGER NOT NULL,
    ended_at      INTEGER NOT NULL,
    duration_s    REAL NOT NULL,
    distance_km   REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_trip_log_ended ON trip_log(ended_at DESC);
"#;

/// Thread-safe SQLite WAL store with a 1-writer + 2-reader connection split.
/// All public async methods offload blocking SQLite calls via `tokio::task::spawn_blocking`.
#[derive(Clone)]
pub struct MemoryStore {
    inner: Arc<MemoryInner>,
}

struct MemoryInner {
    db_path: PathBuf,
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    rr: AtomicUsize,
}

impl MemoryStore {
    /// Open or initialize the SQLite WAL database at `path` (creates parent dirs if needed).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path_buf = path.as_ref().to_path_buf();
        if let Some(parent) = path_buf.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create database directory {}", parent.display())
            })?;
        }

        let writer = Connection::open_with_flags(
            &path_buf,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("failed to open SQLite writer at {}", path_buf.display()))?;

        writer
            .execute_batch(SCHEMA_SQL)
            .context("failed to initialize SQLite WAL schema")?;

        let mut readers = Vec::with_capacity(2);
        for _ in 0..2 {
            let reader = Connection::open_with_flags(
                &path_buf,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| format!("failed to open SQLite reader at {}", path_buf.display()))?;
            reader.execute_batch(
                "PRAGMA query_only = ON; PRAGMA busy_timeout = 3000; PRAGMA cache_size = -16384;",
            )?;
            readers.push(Mutex::new(reader));
        }

        Ok(Self {
            inner: Arc::new(MemoryInner {
                db_path: path_buf,
                writer: Mutex::new(writer),
                readers,
                rr: AtomicUsize::new(0),
            }),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    pub(super) fn with_reader<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let idx = self.inner.rr.fetch_add(1, Ordering::Relaxed) % self.inner.readers.len();
        let guard = self.inner.readers[idx]
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite reader mutex poisoned"))?;
        f(&guard)
    }

    pub(super) fn with_writer<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T>,
    {
        let mut guard = self
            .inner
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite writer mutex poisoned"))?;
        f(&mut guard)
    }

    pub(super) async fn read_async<T, F>(&self, f: F) -> Result<T, EngineError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_reader(f))
            .await
            .map_err(|e| EngineError::Internal(anyhow::anyhow!("DB read join error: {e}")))?
            .map_err(EngineError::Internal)
    }

    pub(super) async fn write_async<T, F>(&self, f: F) -> Result<T, EngineError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.with_writer(f))
            .await
            .map_err(|e| EngineError::Internal(anyhow::anyhow!("DB write join error: {e}")))?
            .map_err(EngineError::Internal)
    }
}

/// Deterministic corridor key (`origin_h3_7:dest_h3_7`) used for `regret_log` ETA calibration.
pub fn corridor_hash(origin_lat: f64, origin_lon: f64, dest_lat: f64, dest_lon: f64) -> String {
    let o = LatLng::new(origin_lat, origin_lon)
        .map(|ll| ll.to_cell(Resolution::Seven).to_string())
        .unwrap_or_else(|_| format!("{origin_lat:.2},{origin_lon:.2}"));
    let d = LatLng::new(dest_lat, dest_lon)
        .map(|ll| ll.to_cell(Resolution::Seven).to_string())
        .unwrap_or_else(|_| format!("{dest_lat:.2},{dest_lon:.2}"));
    format!("{o}:{d}")
}

/// Sanitize arbitrary human text into a safe FTS5 prefix-token `MATCH` expression.
/// Example: `"Terminal-2, Andheri"` -> `"\"Terminal\"* \"2\"* \"Andheri\"*"`
pub fn build_safe_fts5_query(raw: &str) -> String {
    raw.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{tok}\"*"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Builds a relaxed OR FTS5 query from core tokens (stripping generic location/plural filler words)
/// so queries like `"biryani houses"` match `"Pista House Biryani"` or `"Meghana's Biryani"`.
pub fn build_relaxed_fts5_or_query(raw: &str) -> String {
    const STOP_WORDS: &[&str] = &[
        "the", "and", "for", "near", "nearby", "around", "closest", "nearest", "house", "houses",
        "shop", "shops", "store", "stores", "place", "places", "center", "centre", "point", "spot",
        "spots", "road", "street", "lane", "marg", "path", "avenue", "number", "no",
    ];
    let core: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|tok| tok.len() >= 3 && !STOP_WORDS.contains(&tok.as_str()))
        .map(|tok| format!("\"{tok}\"*"))
        .collect();
    if !core.is_empty() {
        return core.join(" OR ");
    }
    raw.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| format!("\"{tok}\"*"))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Validate `HH:MM-HH:MM` local time window syntax.
pub fn is_valid_hours_window(window: &str) -> bool {
    let Some((start, end)) = window.trim().split_once('-') else {
        return false;
    };
    NaiveTime::parse_from_str(start.trim(), "%H:%M").is_ok()
        && NaiveTime::parse_from_str(end.trim(), "%H:%M").is_ok()
}

/// Check if `now` falls inside an `HH:MM-HH:MM` window (supports overnight windows like `22:00-06:00`).
pub fn time_in_hours_window(now: NaiveTime, window: &str) -> bool {
    let Some((start_s, end_s)) = window.trim().split_once('-') else {
        return false;
    };
    let (Ok(start), Ok(end)) = (
        NaiveTime::parse_from_str(start_s.trim(), "%H:%M"),
        NaiveTime::parse_from_str(end_s.trim(), "%H:%M"),
    ) else {
        return false;
    };
    if start <= end {
        now >= start && now <= end
    } else {
        now >= start || now <= end
    }
}
