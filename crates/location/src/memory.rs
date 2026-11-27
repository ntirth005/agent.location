use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::{NaiveTime, Utc};
use h3o::{CellIndex, LatLng, Resolution};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};
use uuid::Uuid;

use crate::ports::EngineError;
use crate::types::{
    ActiveWatch, GeocodeCacheEntry, GeofenceRule, HabitTrip, MemoryMutation, MemoryOp,
    MemoryResult, OsmPoi, OverlayEntry, TripLogEntry, WatchCommand, WatchOp, WatchResult,
    WebCacheEntry, haversine_m,
};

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

-- 1b. External-Content FTS5 Full-Text Index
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

    fn with_reader<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let idx = self.inner.rr.fetch_add(1, Ordering::Relaxed) % self.inner.readers.len();
        let guard = self.inner.readers[idx]
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite reader mutex poisoned"))?;
        f(&guard)
    }

    fn with_writer<T, F>(&self, f: F) -> Result<T>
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

    async fn read_async<T, F>(&self, f: F) -> Result<T, EngineError>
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

    async fn write_async<T, F>(&self, f: F) -> Result<T, EngineError>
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

    /// Synchronous bulk insert used by `osm_ingest` CLI and test fixtures inside a single transaction.
    pub fn bulk_upsert_pois_sync(&self, pois: &[OsmPoi]) -> Result<usize> {
        self.with_writer(|conn| {
            let tx = conn.transaction()?;
            {
                // Use ON CONFLICT DO UPDATE (never INSERT OR REPLACE) so SQLite fires
                // AFTER UPDATE triggers and keeps external-content `osm_pois_fts` consistent.
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO osm_pois
                     (osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(osm_id) DO UPDATE SET
                         name = excluded.name,
                         category = excluded.category,
                         raw_tags_json = excluded.raw_tags_json,
                         lat = excluded.lat,
                         lon = excluded.lon,
                         h3_res9 = excluded.h3_res9,
                         h3_res10 = excluded.h3_res10",
                )?;
                for poi in pois {
                    stmt.execute(params![
                        poi.osm_id,
                        poi.name,
                        poi.category,
                        poi.raw_tags_json,
                        poi.lat,
                        poi.lon,
                        poi.h3_res9,
                        poi.h3_res10,
                    ])?;
                }
            }
            tx.commit()?;
            Ok(pois.len())
        })
    }

    pub async fn bulk_upsert_pois(&self, pois: Vec<OsmPoi>) -> Result<usize, EngineError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.bulk_upsert_pois_sync(&pois))
            .await
            .map_err(|e| EngineError::Internal(anyhow::anyhow!("DB bulk insert join error: {e}")))?
            .map_err(EngineError::Internal)
    }

    pub async fn count_pois(&self) -> Result<i64, EngineError> {
        self.read_async(|conn| {
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM osm_pois", [], |r| r.get(0))?;
            Ok(count)
        })
        .await
    }

    /// Query `osm_pois` strictly by indexed `h3_res9` cells and optional normalized categories.
    /// Chunks large cell lists so long corridors never exceed SQLite bind parameter limits.
    pub async fn query_pois_by_h3_res9(
        &self,
        cells: Vec<i64>,
        categories: Vec<String>,
    ) -> Result<Vec<OsmPoi>, EngineError> {
        if cells.is_empty() {
            return Ok(Vec::new());
        }
        self.read_async(move |conn| {
            let mut out = Vec::new();
            let mut seen_ids: HashSet<String> = HashSet::new();

            for chunk in cells.chunks(500) {
                let cell_placeholders = vec!["?"; chunk.len()].join(",");
                let mut sql = format!(
                    "SELECT osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10
                     FROM osm_pois WHERE h3_res9 IN ({cell_placeholders})"
                );
                let mut bind_vals: Vec<rusqlite::types::Value> =
                    chunk.iter().copied().map(rusqlite::types::Value::from).collect();

                if !categories.is_empty() {
                    let cat_placeholders = vec!["?"; categories.len()].join(",");
                    sql.push_str(&format!(" AND category IN ({cat_placeholders})"));
                    for cat in &categories {
                        bind_vals.push(rusqlite::types::Value::from(cat.clone()));
                    }
                }

                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(bind_vals), map_poi_row)?;
                for row in rows {
                    let poi = row?;
                    if seen_ids.insert(poi.osm_id.clone()) {
                        out.push(poi);
                    }
                }
            }
            Ok(out)
        })
        .await
    }

    /// Fast bounding-box POI query backed by `idx_pois_lat_lon` for wide regional searches
    /// (5 km -> 60 km -> 250 km) where H3 Res 9 grid disks would enumerate too many cells.
    pub async fn query_pois_by_bbox(
        &self,
        min_lat: f64,
        max_lat: f64,
        min_lon: f64,
        max_lon: f64,
        categories: Vec<String>,
        limit: usize,
    ) -> Result<Vec<OsmPoi>, EngineError> {
        let lim = limit.clamp(1, 500) as i64;
        self.read_async(move |conn| {
            let mut out = Vec::new();
            if categories.is_empty() {
                let mut stmt = conn.prepare(
                    "SELECT osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10
                     FROM osm_pois
                     WHERE lat BETWEEN ?1 AND ?2 AND lon BETWEEN ?3 AND ?4
                     LIMIT ?5",
                )?;
                let rows = stmt.query_map(
                    params![min_lat, max_lat, min_lon, max_lon, lim],
                    map_poi_row,
                )?;
                for row in rows {
                    out.push(row?);
                }
            } else {
                let cat_placeholders = (0..categories.len())
                    .map(|_| "?")
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "SELECT osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10
                     FROM osm_pois
                     WHERE lat BETWEEN ? AND ? AND lon BETWEEN ? AND ?
                       AND category IN ({cat_placeholders})
                     LIMIT ?"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut bound: Vec<rusqlite::types::Value> = Vec::with_capacity(categories.len() + 5);
                bound.push(rusqlite::types::Value::Real(min_lat));
                bound.push(rusqlite::types::Value::Real(max_lat));
                bound.push(rusqlite::types::Value::Real(min_lon));
                bound.push(rusqlite::types::Value::Real(max_lon));
                for cat in &categories {
                    bound.push(rusqlite::types::Value::Text(cat.clone()));
                }
                bound.push(rusqlite::types::Value::Integer(lim));
                let rows = stmt.query_map(rusqlite::params_from_iter(bound), map_poi_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            Ok(out)
        })
        .await
    }

    /// Full-text substring/token search over `osm_pois_fts`, optionally filtered by category
    /// and proximity-sorted around `bias` `(lat, lon)`. Automatically relaxes multi-word AND
    /// queries to core-token OR queries when exact phrase tokens return 0 rows.
    pub async fn search_pois_fts(
        &self,
        query: &str,
        category: Option<String>,
        bias: Option<(f64, f64)>,
        limit: usize,
    ) -> Result<Vec<OsmPoi>, EngineError> {
        let fts_expr = build_safe_fts5_query(query);
        if fts_expr.is_empty() {
            return Ok(Vec::new());
        }
        let relaxed_expr = build_relaxed_fts5_or_query(query);
        let lim = limit.clamp(1, 50) as i64;
        self.read_async(move |conn| {
            let run_fts = |expr: &str, cat: Option<&str>| -> rusqlite::Result<Vec<OsmPoi>> {
                let mut rows_out = Vec::new();
                if let Some(c) = cat {
                    let mut stmt = conn.prepare(
                        "SELECT p.osm_id, p.name, p.category, p.raw_tags_json, p.lat, p.lon, p.h3_res9, p.h3_res10
                         FROM osm_pois_fts f
                         JOIN osm_pois p ON p.rowid = f.rowid
                         WHERE osm_pois_fts MATCH ?1 AND p.category = ?2
                         ORDER BY bm25(osm_pois_fts)
                         LIMIT ?3",
                    )?;
                    let rows = stmt.query_map(params![expr, c, lim * 4], map_poi_row)?;
                    for r in rows {
                        rows_out.push(r?);
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT p.osm_id, p.name, p.category, p.raw_tags_json, p.lat, p.lon, p.h3_res9, p.h3_res10
                         FROM osm_pois_fts f
                         JOIN osm_pois p ON p.rowid = f.rowid
                         WHERE osm_pois_fts MATCH ?1
                         ORDER BY bm25(osm_pois_fts)
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map(params![expr, lim * 4], map_poi_row)?;
                    for r in rows {
                        rows_out.push(r?);
                    }
                }
                Ok(rows_out)
            };

            let mut out = run_fts(&fts_expr, category.as_deref())?;
            if out.is_empty() && !relaxed_expr.is_empty() && relaxed_expr != fts_expr {
                out = run_fts(&relaxed_expr, category.as_deref())?;
            }
            if out.is_empty() && category.is_some() {
                // If strict category filter missed a named match (e.g. a biryani spot stored under 'cafe' vs 'restaurant'),
                // fall back to category-agnostic FTS match.
                out = run_fts(&fts_expr, None)?;
                if out.is_empty() && !relaxed_expr.is_empty() && relaxed_expr != fts_expr {
                    out = run_fts(&relaxed_expr, None)?;
                }
            }

            if let Some((b_lat, b_lon)) = bias {
                out.sort_by(|a, b| {
                    let da = haversine_m(b_lat, b_lon, a.lat, a.lon);
                    let db = haversine_m(b_lat, b_lon, b.lat, b.lon);
                    da.total_cmp(&db)
                });
            }
            out.truncate(lim as usize);
            Ok(out)
        })
        .await
    }

    /// Resolve nearest neighborhood (`category = 'place'`) and nearest landmark (within 250 m) via H3.
    pub async fn nearest_locality_and_landmark(
        &self,
        lat: f64,
        lon: f64,
    ) -> Result<(Option<String>, Option<String>), EngineError> {
        let ll = LatLng::new(lat, lon)
            .map_err(|e| EngineError::BadArgs(format!("invalid coordinates: {e}")))?;
        let center = ll.to_cell(Resolution::Nine);
        let ring2: Vec<i64> = center.grid_disk::<Vec<_>>(2).into_iter().map(cell_to_i64).collect();
        let candidates = self.query_pois_by_h3_res9(ring2, Vec::new()).await?;

        let mut best_locality: Option<(f64, String)> = None;
        let mut best_landmark: Option<(f64, String)> = None;

        for poi in candidates {
            let d = haversine_m(lat, lon, poi.lat, poi.lon);
            if poi.category == "place" {
                if best_locality.as_ref().is_none_or(|(best_d, _)| d < *best_d) {
                    best_locality = Some((d, poi.name));
                }
            } else if d <= 250.0
                && matches!(
                    poi.category.as_str(),
                    "landmark" | "mall" | "transit" | "airport" | "hospital" | "park" | "education"
                )
                && best_landmark.as_ref().is_none_or(|(best_d, _)| d < *best_d)
            {
                best_landmark = Some((d, poi.name));
            }
        }

        Ok((
            best_locality.map(|(_, n)| n),
            best_landmark.map(|(_, n)| n),
        ))
    }

    /// Execute `MemoryMutation` with strict `allow_persistent_writes` enforcement and rule-type inference.
    pub async fn mutate_memory(
        &self,
        cmd: MemoryMutation,
        allow_persistent_writes: bool,
    ) -> Result<MemoryResult, EngineError> {
        if cmd.op != MemoryOp::List && !allow_persistent_writes {
            return Err(EngineError::Refused(
                "persistent memory write refused because allow_persistent_writes is false"
                    .to_string(),
            ));
        }

        match cmd.op {
            MemoryOp::List => {
                let entries = self.list_overlay().await?;
                let geofences = self.list_geofences().await?;
                Ok(MemoryResult {
                    ok: true,
                    op: MemoryOp::List,
                    id: None,
                    entries,
                    geofences,
                    message: "listed private overlay entries and geofence rules".to_string(),
                })
            }
            MemoryOp::UpsertNote | MemoryOp::AddAvoidRule => {
                let target = cmd
                    .target
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| EngineError::BadArgs("target is required".to_string()))?
                    .to_string();

                let inferred_rule_type = if let Some(rt) = cmd.rule_type.clone() {
                    rt
                } else if cmd.op == MemoryOp::AddAvoidRule {
                    if cmd.polygon.is_some() {
                        "avoid_polygon".to_string()
                    } else {
                        "avoid_point".to_string()
                    }
                } else if cmd.osm_id.is_some() {
                    "poi_note".to_string()
                } else if cmd.lat.is_some() && cmd.lon.is_some() {
                    "place_alias".to_string()
                } else {
                    "poi_note".to_string()
                };

                if let Some(ref vh) = cmd.valid_hours
                    && !is_valid_hours_window(vh)
                {
                    return Err(EngineError::BadArgs(format!(
                        "invalid valid_hours format '{vh}'; expected HH:MM-HH:MM"
                    )));
                }

                let h3_res9 = match (cmd.lat, cmd.lon) {
                    (Some(lat), Some(lon)) => Some(
                        lat_lon_to_h3_i64(lat, lon)
                            .map_err(|e| EngineError::BadArgs(e.to_string()))?
                            .0,
                    ),
                    (Some(_), None) | (None, Some(_)) => {
                        return Err(EngineError::BadArgs(
                            "both lat and lon must be provided together".to_string(),
                        ));
                    }
                    (None, None) => None,
                };

                if let Some(ref poly) = cmd.polygon {
                    if poly.len() < 3 {
                        return Err(EngineError::BadArgs(
                            "avoid polygon must contain at least 3 [lon, lat] vertices".to_string(),
                        ));
                    }
                    for &[plon, plat] in poly {
                        validate_lat_lon(plat, plon)
                            .map_err(|e| EngineError::BadArgs(e.to_string()))?;
                    }
                }

                if cmd.op == MemoryOp::AddAvoidRule
                    && h3_res9.is_none()
                    && cmd.polygon.is_none()
                {
                    return Err(EngineError::BadArgs(
                        "add_avoid_rule requires either (lat, lon) or polygon".to_string(),
                    ));
                }

                let polygon_json = cmd
                    .polygon
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|e| EngineError::BadArgs(format!("invalid polygon: {e}")))?;

                let tags_json = serde_json::to_string(&cmd.tags)
                    .map_err(|e| EngineError::BadArgs(format!("invalid tags: {e}")))?;
                let weight_delta = cmd.weight_delta.unwrap_or(if cmd.op == MemoryOp::AddAvoidRule {
                    -100.0
                } else {
                    0.0
                });
                let note = cmd.note.unwrap_or_default();
                let now = Utc::now().timestamp();
                let osm_id = cmd.osm_id;
                let lat = cmd.lat;
                let lon = cmd.lon;
                let valid_hours = cmd.valid_hours;
                let op = cmd.op;

                let id = self
                    .write_async(move |conn| {
                        let existing_id: Option<String> = conn
                            .query_row(
                                "SELECT id FROM private_overlay
                                 WHERE target_label = ?1 COLLATE NOCASE AND rule_type = ?2
                                 LIMIT 1",
                                params![target, inferred_rule_type],
                                |r| r.get(0),
                            )
                            .optional()?;

                        let record_id = existing_id.unwrap_or_else(|| Uuid::new_v4().to_string());
                        conn.execute(
                            "INSERT OR REPLACE INTO private_overlay
                             (id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                              tags_json, valid_hours, weight_delta, note, updated_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                            params![
                                record_id,
                                target,
                                osm_id,
                                inferred_rule_type,
                                lat,
                                lon,
                                h3_res9,
                                polygon_json,
                                tags_json,
                                valid_hours,
                                weight_delta,
                                note,
                                now
                            ],
                        )?;
                        Ok(record_id)
                    })
                    .await?;

                Ok(MemoryResult {
                    ok: true,
                    op,
                    id: Some(id),
                    entries: Vec::new(),
                    geofences: Vec::new(),
                    message: "saved private overlay entry".to_string(),
                })
            }
            MemoryOp::SetGeofence => {
                let target = cmd
                    .target
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| EngineError::BadArgs("target is required".to_string()))?
                    .to_string();
                let lat = cmd
                    .lat
                    .ok_or_else(|| EngineError::BadArgs("lat is required for set_geofence".to_string()))?;
                let lon = cmd
                    .lon
                    .ok_or_else(|| EngineError::BadArgs("lon is required for set_geofence".to_string()))?;
                validate_lat_lon(lat, lon).map_err(|e| EngineError::BadArgs(e.to_string()))?;
                let eta_threshold_min = cmd.eta_threshold_min.ok_or_else(|| {
                    EngineError::BadArgs("eta_threshold_min is required for set_geofence".to_string())
                })?;
                if eta_threshold_min <= 0 {
                    return Err(EngineError::BadArgs(
                        "eta_threshold_min must be > 0".to_string(),
                    ));
                }
                let webhook_action = cmd
                    .webhook_action
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        EngineError::BadArgs("webhook_action is required for set_geofence".to_string())
                    })?
                    .to_string();
                let min_speed_kph = cmd.min_speed_kph.unwrap_or(10.0);

                let rule_id = self
                    .write_async(move |conn| {
                        let existing_id: Option<String> = conn
                            .query_row(
                                "SELECT rule_id FROM geofence_rules
                                 WHERE target_label = ?1 COLLATE NOCASE
                                 LIMIT 1",
                                params![target],
                                |r| r.get(0),
                            )
                            .optional()?;
                        let id = existing_id.unwrap_or_else(|| Uuid::new_v4().to_string());
                        conn.execute(
                            "INSERT OR REPLACE INTO geofence_rules
                             (rule_id, target_label, lat, lon, eta_threshold_min, min_speed_kph,
                              webhook_action, enabled, last_fired_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 0)",
                            params![
                                id,
                                target,
                                lat,
                                lon,
                                eta_threshold_min,
                                min_speed_kph,
                                webhook_action
                            ],
                        )?;
                        Ok(id)
                    })
                    .await?;

                Ok(MemoryResult {
                    ok: true,
                    op: MemoryOp::SetGeofence,
                    id: Some(rule_id),
                    entries: Vec::new(),
                    geofences: Vec::new(),
                    message: "saved geofence rule".to_string(),
                })
            }
            MemoryOp::Delete => {
                let target = cmd
                    .target
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| EngineError::BadArgs("target or id is required for delete".to_string()))?
                    .to_string();

                let deleted = self
                    .write_async(move |conn| {
                        let n1 = conn.execute(
                            "DELETE FROM private_overlay WHERE id = ?1 OR target_label = ?1 COLLATE NOCASE",
                            params![target],
                        )?;
                        let n2 = conn.execute(
                            "DELETE FROM geofence_rules WHERE rule_id = ?1 OR target_label = ?1 COLLATE NOCASE",
                            params![target],
                        )?;
                        Ok(n1 + n2)
                    })
                    .await?;

                if deleted == 0 {
                    return Err(EngineError::NotFound(
                        "no matching private overlay or geofence record found".to_string(),
                    ));
                }

                Ok(MemoryResult {
                    ok: true,
                    op: MemoryOp::Delete,
                    id: None,
                    entries: Vec::new(),
                    geofences: Vec::new(),
                    message: format!("deleted {deleted} record(s)"),
                })
            }
        }
    }

    pub async fn list_overlay(&self) -> Result<Vec<OverlayEntry>, EngineError> {
        self.read_async(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                        tags_json, valid_hours, weight_delta, note, updated_at
                 FROM private_overlay ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map([], map_overlay_row)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn find_overlay_by_label(
        &self,
        label: &str,
    ) -> Result<Option<OverlayEntry>, EngineError> {
        let lbl = label.trim().to_string();
        self.read_async(move |conn| {
            conn.query_row(
                "SELECT id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                        tags_json, valid_hours, weight_delta, note, updated_at
                 FROM private_overlay
                 WHERE target_label = ?1 COLLATE NOCASE
                 ORDER BY CASE rule_type WHEN 'place_alias' THEN 0 ELSE 1 END, updated_at DESC
                 LIMIT 1",
                params![lbl],
                map_overlay_row,
            )
            .optional()
            .map_err(Into::into)
        })
        .await
    }

    pub async fn find_overlay_by_osm_ids(
        &self,
        osm_ids: Vec<String>,
    ) -> Result<Vec<OverlayEntry>, EngineError> {
        if osm_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.read_async(move |conn| {
            let placeholders = vec!["?"; osm_ids.len()].join(",");
            let sql = format!(
                "SELECT id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                        tags_json, valid_hours, weight_delta, note, updated_at
                 FROM private_overlay WHERE osm_id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(osm_ids), map_overlay_row)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await
    }

    /// Return all active exclusion entries (`avoid_point`, `avoid_polygon`, `rough_surface`)
    /// matching requested `avoid_tags`, active `rain_hazard` (`waterlogged_rain`), or active `valid_hours`.
    pub async fn query_active_exclusions(
        &self,
        avoid_tags: Vec<String>,
        rain_hazard_active: bool,
        local_time: NaiveTime,
    ) -> Result<Vec<OverlayEntry>, EngineError> {
        let mut wanted_tags: HashSet<String> =
            avoid_tags.into_iter().map(|t| t.to_lowercase()).collect();
        if rain_hazard_active {
            wanted_tags.insert("waterlogged_rain".to_string());
        }

        let candidates = self
            .read_async(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                            tags_json, valid_hours, weight_delta, note, updated_at
                     FROM private_overlay
                     WHERE rule_type IN ('avoid_point', 'avoid_polygon', 'rough_surface')",
                )?;
                let rows = stmt.query_map([], map_overlay_row)?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r?);
                }
                Ok(out)
            })
            .await?;

        let active = candidates
            .into_iter()
            .filter(|entry| {
                let tag_match = entry
                    .tags
                    .iter()
                    .any(|t| wanted_tags.contains(&t.to_lowercase()));
                let time_match = entry
                    .valid_hours
                    .as_deref()
                    .is_some_and(|vh| time_in_hours_window(local_time, vh));
                let always_active_untagged = entry.tags.is_empty() && entry.valid_hours.is_none();
                tag_match || time_match || always_active_untagged
            })
            .collect();

        Ok(active)
    }

    /// Auto-upsert `"last_parked"` place alias when transitioning from moving vehicle to stationary.
    pub async fn upsert_last_parked(&self, lat: f64, lon: f64, note: &str) -> Result<(), EngineError> {
        let h3_res9 = lat_lon_to_h3_i64(lat, lon)
            .map_err(|e| EngineError::BadArgs(e.to_string()))?
            .0;
        let now = Utc::now().timestamp();
        let note_str = note.to_string();
        self.write_async(move |conn| {
            let existing_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM private_overlay
                     WHERE target_label = 'last_parked' COLLATE NOCASE AND rule_type = 'place_alias'
                     LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let id = existing_id.unwrap_or_else(|| Uuid::new_v4().to_string());
            conn.execute(
                "INSERT OR REPLACE INTO private_overlay
                 (id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                  tags_json, valid_hours, weight_delta, note, updated_at)
                 VALUES (?1, 'last_parked', NULL, 'place_alias', ?2, ?3, ?4, NULL, '[\"parked\"]', NULL, 0.0, ?5, ?6)",
                params![id, lat, lon, h3_res9, note_str, now],
            )?;
            Ok(())
        })
        .await
    }

    /// Auto-insert a `rough_surface` (`pothole_severe`) entry at a given H3 Res 10 cell centroid.
    pub async fn upsert_pothole_surface(
        &self,
        h3_res10: i64,
        lat: f64,
        lon: f64,
    ) -> Result<String, EngineError> {
        let h3_res9 = lat_lon_to_h3_i64(lat, lon)
            .map_err(|e| EngineError::BadArgs(e.to_string()))?
            .0;
        let label = format!("pothole:{h3_res10}");
        let now = Utc::now().timestamp();
        self.write_async(move |conn| {
            let existing_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM private_overlay WHERE target_label = ?1 LIMIT 1",
                    params![label],
                    |r| r.get(0),
                )
                .optional()?;
            let id = existing_id.unwrap_or_else(|| Uuid::new_v4().to_string());
            conn.execute(
                "INSERT OR REPLACE INTO private_overlay
                 (id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                  tags_json, valid_hours, weight_delta, note, updated_at)
                 VALUES (?1, ?2, NULL, 'rough_surface', ?3, ?4, ?5, NULL,
                         '[\"pothole_severe\"]', NULL, -50.0, 'Auto-detected rough surface from IMU spikes', ?6)",
                params![id, label, lat, lon, h3_res9, now],
            )?;
            Ok(id)
        })
        .await
    }

    pub async fn sync_watch(&self, cmd: WatchCommand) -> Result<WatchResult, EngineError> {
        let now = Utc::now().timestamp();
        match cmd.op {
            WatchOp::Set => {
                let watch_id = cmd
                    .watch_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| EngineError::BadArgs("watch_id is required".to_string()))?
                    .to_string();
                let owner_module = cmd
                    .owner_module
                    .unwrap_or_else(|| "standalone".to_string());
                if cmd.categories.is_empty() {
                    return Err(EngineError::BadArgs(
                        "categories must not be empty".to_string(),
                    ));
                }
                let categories_json = serde_json::to_string(&cmd.categories)
                    .map_err(|e| EngineError::BadArgs(e.to_string()))?;
                let max_detour_m = cmd.max_detour_m.unwrap_or(250).max(10);
                let expires_at = cmd.ttl_s.map(|ttl| now + ttl.max(1));

                self.write_async(move |conn| {
                    conn.execute(
                        "INSERT OR REPLACE INTO active_watches
                         (watch_id, owner_module, categories_json, max_detour_m, expires_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![watch_id, owner_module, categories_json, max_detour_m, expires_at, now],
                    )?;
                    Ok(())
                })
                .await?;
            }
            WatchOp::Remove => {
                let watch_id = cmd
                    .watch_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| EngineError::BadArgs("watch_id is required".to_string()))?
                    .to_string();
                let deleted = self
                    .write_async(move |conn| {
                        let n = conn.execute(
                            "DELETE FROM active_watches WHERE watch_id = ?1",
                            params![watch_id],
                        )?;
                        Ok(n)
                    })
                    .await?;
                if deleted == 0 {
                    return Err(EngineError::NotFound("watch_id not found".to_string()));
                }
            }
            WatchOp::List => {}
        }

        let watches = self.list_active_watches(now).await?;
        Ok(WatchResult {
            ok: true,
            op: cmd.op,
            watches,
        })
    }

    pub async fn list_active_watches(&self, now_unix: i64) -> Result<Vec<ActiveWatch>, EngineError> {
        self.read_async(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT watch_id, owner_module, categories_json, max_detour_m, expires_at, updated_at
                 FROM active_watches
                 WHERE expires_at IS NULL OR expires_at > ?1
                 ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map(params![now_unix], |r| {
                let cats_raw: String = r.get(2)?;
                let categories: Vec<String> =
                    serde_json::from_str(&cats_raw).unwrap_or_default();
                Ok(ActiveWatch {
                    watch_id: r.get(0)?,
                    owner_module: r.get(1)?,
                    categories,
                    max_detour_m: r.get(3)?,
                    expires_at: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_web_cache(
        &self,
        osm_id: &str,
        now_unix: i64,
    ) -> Result<Option<WebCacheEntry>, EngineError> {
        let id = osm_id.to_string();
        self.read_async(move |conn| {
            conn.query_row(
                "SELECT osm_id, open_hours, rating, phone, summary_json, source_url, fetched_at, expires_at
                 FROM web_cache WHERE osm_id = ?1 AND expires_at > ?2",
                params![id, now_unix],
                |r| {
                    Ok(WebCacheEntry {
                        osm_id: r.get(0)?,
                        open_hours: r.get(1)?,
                        rating: r.get(2)?,
                        phone: r.get(3)?,
                        summary_json: r.get(4)?,
                        source_url: r.get(5)?,
                        fetched_at: r.get(6)?,
                        expires_at: r.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await
    }

    pub async fn put_web_cache(&self, entry: WebCacheEntry) -> Result<(), EngineError> {
        self.write_async(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO web_cache
                 (osm_id, open_hours, rating, phone, summary_json, source_url, fetched_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    entry.osm_id,
                    entry.open_hours,
                    entry.rating,
                    entry.phone,
                    entry.summary_json,
                    entry.source_url,
                    entry.fetched_at,
                    entry.expires_at
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn get_geocode_cache(
        &self,
        query: &str,
        now_unix: i64,
    ) -> Result<Option<GeocodeCacheEntry>, EngineError> {
        let q = query.trim().to_lowercase();
        self.read_async(move |conn| {
            conn.query_row(
                "SELECT query_norm, display_name, locality, lat, lon, fetched_at, expires_at
                 FROM geocode_cache WHERE query_norm = ?1 AND expires_at > ?2",
                params![q, now_unix],
                |r| {
                    Ok(GeocodeCacheEntry {
                        query_norm: r.get(0)?,
                        display_name: r.get(1)?,
                        locality: r.get(2)?,
                        lat: r.get(3)?,
                        lon: r.get(4)?,
                        fetched_at: r.get(5)?,
                        expires_at: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await
    }

    pub async fn put_geocode_cache(&self, entry: GeocodeCacheEntry) -> Result<(), EngineError> {
        let query_norm = entry.query_norm.trim().to_lowercase();
        self.write_async(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO geocode_cache
                 (query_norm, display_name, locality, lat, lon, fetched_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    query_norm,
                    entry.display_name,
                    entry.locality,
                    entry.lat,
                    entry.lon,
                    entry.fetched_at,
                    entry.expires_at
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn upsert_habit_trip(&self, trip: HabitTrip) -> Result<(), EngineError> {
        let path_json = serde_json::to_string(&trip.h3_res9_path)
            .map_err(|e| EngineError::BadArgs(e.to_string()))?;
        self.write_async(move |conn| {
            let existing: Option<(String, i64, i64)> = conn
                .query_row(
                    "SELECT trip_id, weekday_mask, trip_count FROM habit_trips
                     WHERE origin_h3_8 = ?1 AND dest_h3_8 = ?2 AND ABS(time_bucket - ?3) <= 1
                     LIMIT 1",
                    params![trip.origin_h3_8, trip.dest_h3_8, trip.time_bucket],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;

            if let Some((existing_id, old_mask, old_count)) = existing {
                conn.execute(
                    "UPDATE habit_trips
                     SET weekday_mask = ?1, h3_res9_path = ?2, trip_count = ?3,
                         last_seen_at = ?4, dest_label = ?5
                     WHERE trip_id = ?6",
                    params![
                        old_mask | trip.weekday_mask,
                        path_json,
                        old_count + trip.trip_count.max(1),
                        trip.last_seen_at,
                        trip.dest_label,
                        existing_id
                    ],
                )?;
            } else {
                conn.execute(
                    "INSERT INTO habit_trips
                     (trip_id, origin_h3_8, dest_h3_8, dest_label, weekday_mask, time_bucket,
                      h3_res9_path, trip_count, last_seen_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        trip.trip_id,
                        trip.origin_h3_8,
                        trip.dest_h3_8,
                        trip.dest_label,
                        trip.weekday_mask,
                        trip.time_bucket,
                        path_json,
                        trip.trip_count.max(1),
                        trip.last_seen_at
                    ],
                )?;
            }
            Ok(())
        })
        .await
    }

    pub async fn query_habit_trips(
        &self,
        origin_h3_8: i64,
        time_bucket: i64,
        weekday_bit: i64,
    ) -> Result<Vec<HabitTrip>, EngineError> {
        self.read_async(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT trip_id, origin_h3_8, dest_h3_8, dest_label, weekday_mask, time_bucket,
                        h3_res9_path, trip_count, last_seen_at
                 FROM habit_trips
                 WHERE origin_h3_8 = ?1
                   AND ABS(time_bucket - ?2) <= 2
                   AND (weekday_mask & ?3) != 0",
            )?;
            let rows = stmt.query_map(params![origin_h3_8, time_bucket, weekday_bit], |r| {
                let raw_path: String = r.get(6)?;
                let path: Vec<String> = serde_json::from_str(&raw_path).unwrap_or_default();
                Ok(HabitTrip {
                    trip_id: r.get(0)?,
                    origin_h3_8: r.get(1)?,
                    dest_h3_8: r.get(2)?,
                    dest_label: r.get(3)?,
                    weekday_mask: r.get(4)?,
                    time_bucket: r.get(5)?,
                    h3_res9_path: path,
                    trip_count: r.get(7)?,
                    last_seen_at: r.get(8)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Update Tier 2 offline EWMA speed (`v_new = 0.25 * v_obs + 0.75 * v_prev`) for a way/day/slot.
    pub async fn update_edge_speed_ewma(
        &self,
        way_id: i64,
        day_of_week: i64,
        slot_5min: i64,
        observed_kph: f64,
    ) -> Result<f64, EngineError> {
        let clamped_kph = observed_kph.clamp(1.0, 160.0);
        self.write_async(move |conn| {
            let prev: Option<(f64, i64)> = conn
                .query_row(
                    "SELECT ewma_kph, sample_count FROM edge_speed_history
                     WHERE way_id = ?1 AND day_of_week = ?2 AND slot_5min = ?3",
                    params![way_id, day_of_week, slot_5min],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;

            let (new_ewma, new_count) = match prev {
                Some((prev_kph, cnt)) => (0.25 * clamped_kph + 0.75 * prev_kph, cnt + 1),
                None => (clamped_kph, 1),
            };

            conn.execute(
                "INSERT OR REPLACE INTO edge_speed_history
                 (way_id, day_of_week, slot_5min, ewma_kph, sample_count)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![way_id, day_of_week, slot_5min, new_ewma, new_count],
            )?;
            Ok(new_ewma)
        })
        .await
    }

    /// Estimate a congestion duration multiplier for a given `(day_of_week, slot_5min)` compared
    /// against overall baseline speeds recorded in `edge_speed_history`. Returns `1.0` when sparse.
    pub async fn get_slot_duration_multiplier(
        &self,
        day_of_week: i64,
        slot_5min: i64,
    ) -> Result<f64, EngineError> {
        self.read_async(move |conn| {
            let slot_avg: Option<f64> = conn
                .query_row(
                    "SELECT AVG(ewma_kph) FROM edge_speed_history
                     WHERE day_of_week = ?1 AND ABS(slot_5min - ?2) <= 2",
                    params![day_of_week, slot_5min],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();

            let global_avg: Option<f64> = conn
                .query_row("SELECT AVG(ewma_kph) FROM edge_speed_history", [], |r| r.get(0))
                .optional()?
                .flatten();

            match (slot_avg, global_avg) {
                (Some(slot), Some(global)) if slot > 1.0 && global > 1.0 => {
                    Ok((global / slot).clamp(0.7, 2.5))
                }
                _ => Ok(1.0),
            }
        })
        .await
    }

    /// Export Tier 2 learned speeds as Valhalla-compatible CSV rows (`way_id,day_of_week,slot_5min,ewma_kph`).
    pub async fn export_predicted_traffic_csv(&self) -> Result<String, EngineError> {
        self.read_async(|conn| {
            let mut stmt = conn.prepare(
                "SELECT way_id, day_of_week, slot_5min, ewma_kph
                 FROM edge_speed_history
                 ORDER BY way_id, day_of_week, slot_5min",
            )?;
            let mut out = String::from("way_id,day_of_week,slot_5min,ewma_kph\n");
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, f64>(3)?,
                ))
            })?;
            for row in rows {
                let (w, d, s, k) = row?;
                out.push_str(&format!("{w},{d},{s},{k:.2}\n"));
            }
            Ok(out)
        })
        .await
    }

    pub async fn list_geofences(&self) -> Result<Vec<GeofenceRule>, EngineError> {
        self.read_async(|conn| {
            let mut stmt = conn.prepare(
                "SELECT rule_id, target_label, lat, lon, eta_threshold_min, min_speed_kph,
                        webhook_action, enabled, last_fired_at
                 FROM geofence_rules ORDER BY target_label",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(GeofenceRule {
                    rule_id: r.get(0)?,
                    target_label: r.get(1)?,
                    lat: r.get(2)?,
                    lon: r.get(3)?,
                    eta_threshold_min: r.get(4)?,
                    min_speed_kph: r.get(5)?,
                    webhook_action: r.get(6)?,
                    enabled: r.get::<_, i64>(7)? != 0,
                    last_fired_at: r.get(8)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn mark_geofence_fired(&self, rule_id: &str, now_unix: i64) -> Result<(), EngineError> {
        let id = rule_id.to_string();
        self.write_async(move |conn| {
            conn.execute(
                "UPDATE geofence_rules SET last_fired_at = ?1 WHERE rule_id = ?2",
                params![now_unix, id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn insert_regret(
        &self,
        trip_id: &str,
        vehicle: &str,
        predicted_s: f64,
        actual_s: f64,
        corridor_hash: &str,
        recorded_at: i64,
    ) -> Result<f64, EngineError> {
        let ratio = if predicted_s > 1.0 {
            (actual_s / predicted_s).clamp(0.3, 3.0)
        } else {
            1.0
        };
        let tid = trip_id.to_string();
        let veh = vehicle.to_string();
        let chash = corridor_hash.to_string();
        self.write_async(move |conn| {
            conn.execute(
                "INSERT INTO regret_log
                 (trip_id, vehicle, predicted_s, actual_s, ratio, corridor_hash, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![tid, veh, predicted_s, actual_s, ratio, chash, recorded_at],
            )?;
            Ok(ratio)
        })
        .await
    }

    pub async fn average_regret_ratio(
        &self,
        vehicle: &str,
        corridor_hash: &str,
    ) -> Result<f64, EngineError> {
        let veh = vehicle.to_string();
        let chash = corridor_hash.to_string();
        self.read_async(move |conn| {
            let avg: Option<f64> = conn
                .query_row(
                    "SELECT AVG(ratio) FROM (
                        SELECT ratio FROM regret_log
                        WHERE vehicle = ?1 AND corridor_hash = ?2
                        ORDER BY recorded_at DESC LIMIT 20
                     )",
                    params![veh, chash],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            Ok(avg.unwrap_or(1.0).clamp(0.7, 2.0))
        })
        .await
    }

    pub async fn insert_trip_log(&self, entry: TripLogEntry) -> Result<(), EngineError> {
        self.write_async(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO trip_log
                 (trip_id, vehicle, origin_label, dest_label, origin_lat, origin_lon,
                  dest_lat, dest_lon, started_at, ended_at, duration_s, distance_km)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    entry.trip_id,
                    entry.vehicle,
                    entry.origin_label,
                    entry.dest_label,
                    entry.origin_lat,
                    entry.origin_lon,
                    entry.dest_lat,
                    entry.dest_lon,
                    entry.started_at,
                    entry.ended_at,
                    entry.duration_s,
                    entry.distance_km
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn query_trip_history(
        &self,
        since_unix: i64,
        limit: usize,
    ) -> Result<Vec<TripLogEntry>, EngineError> {
        let lim = limit.clamp(1, 200) as i64;
        self.read_async(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT trip_id, vehicle, origin_label, dest_label, origin_lat, origin_lon,
                        dest_lat, dest_lon, started_at, ended_at, duration_s, distance_km
                 FROM trip_log
                 WHERE ended_at >= ?1
                 ORDER BY ended_at DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![since_unix, lim], |r| {
                Ok(TripLogEntry {
                    trip_id: r.get(0)?,
                    vehicle: r.get(1)?,
                    origin_label: r.get(2)?,
                    dest_label: r.get(3)?,
                    origin_lat: r.get(4)?,
                    origin_lon: r.get(5)?,
                    dest_lat: r.get(6)?,
                    dest_lon: r.get(7)?,
                    started_at: r.get(8)?,
                    ended_at: r.get(9)?,
                    duration_s: r.get(10)?,
                    distance_km: r.get(11)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Check whether at least one POI in the given H3 Res 10 cell (or its immediate 1-ring) matches
    /// any of the specified categories (used by the Fuel / EV range guard).
    pub async fn has_poi_in_h3_res10(
        &self,
        h3_res10: i64,
        categories: &[&str],
    ) -> Result<bool, EngineError> {
        if categories.is_empty() {
            return Ok(false);
        }
        let cell = i64_to_cell(h3_res10)?;
        let neighbor_cells: Vec<i64> = cell
            .grid_disk::<Vec<_>>(1)
            .into_iter()
            .map(cell_to_i64)
            .collect();
        let cats: Vec<String> = categories.iter().map(|c| c.to_lowercase()).collect();

        self.read_async(move |conn| {
            let cell_ph = vec!["?"; neighbor_cells.len()].join(",");
            let cat_ph = vec!["?"; cats.len()].join(",");
            let sql = format!(
                "SELECT 1 FROM osm_pois WHERE h3_res10 IN ({cell_ph}) AND category IN ({cat_ph}) LIMIT 1"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut bound: Vec<rusqlite::types::Value> = neighbor_cells
                .into_iter()
                .map(rusqlite::types::Value::Integer)
                .collect();
            for c in cats {
                bound.push(rusqlite::types::Value::Text(c));
            }
            let found: Option<i64> = stmt
                .query_row(rusqlite::params_from_iter(bound), |r| r.get(0))
                .optional()?;
            Ok(found.is_some())
        })
        .await
    }

    /// Auto-insert or refresh a severe pothole (`rule_type = "rough_surface"`, tag `"pothole_severe"`)
    /// in `private_overlay` after confirmed multi-trip IMU Z-axis spikes on the same H3 Res 10 cell.
    pub async fn upsert_auto_pothole(
        &self,
        lat: f64,
        lon: f64,
        h3_res9: i64,
        h3_res10: i64,
    ) -> Result<OverlayEntry, EngineError> {
        validate_lat_lon(lat, lon)?;
        let now = Utc::now().timestamp();
        let label = format!("Auto Pothole {:x}", h3_res10 as u64);
        let tags = vec!["pothole_severe".to_string()];
        let tags_json = serde_json::to_string(&tags).unwrap_or_else(|_| "[]".to_string());
        let note = "Auto-mapped severe pothole confirmed across 2 trips".to_string();

        self.write_async(move |conn| {
            let existing_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM private_overlay
                     WHERE LOWER(target_label) = LOWER(?1) AND rule_type = 'rough_surface'
                     LIMIT 1",
                    params![label],
                    |r| r.get(0),
                )
                .optional()?;

            let id = existing_id.unwrap_or_else(|| Uuid::new_v4().to_string());
            conn.execute(
                "INSERT OR REPLACE INTO private_overlay
                 (id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                  tags_json, valid_hours, weight_delta, note, updated_at)
                 VALUES (?1, ?2, NULL, 'rough_surface', ?3, ?4, ?5, NULL, ?6, NULL, -25.0, ?7, ?8)",
                params![id, label, lat, lon, h3_res9, tags_json, note, now],
            )?;

            Ok(OverlayEntry {
                id,
                target_label: label,
                osm_id: None,
                rule_type: "rough_surface".to_string(),
                lat: Some(lat),
                lon: Some(lon),
                h3_res9: Some(h3_res9),
                polygon_json: None,
                tags,
                valid_hours: None,
                weight_delta: -25.0,
                note,
                updated_at: now,
            })
        })
        .await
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

fn map_poi_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OsmPoi> {
    Ok(OsmPoi {
        osm_id: r.get(0)?,
        name: r.get(1)?,
        category: r.get(2)?,
        raw_tags_json: r.get(3)?,
        lat: r.get(4)?,
        lon: r.get(5)?,
        h3_res9: r.get(6)?,
        h3_res10: r.get(7)?,
    })
}

fn map_overlay_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OverlayEntry> {
    let tags_raw: String = r.get(8)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw).unwrap_or_default();
    Ok(OverlayEntry {
        id: r.get(0)?,
        target_label: r.get(1)?,
        osm_id: r.get(2)?,
        rule_type: r.get(3)?,
        lat: r.get(4)?,
        lon: r.get(5)?,
        h3_res9: r.get(6)?,
        polygon_json: r.get(7)?,
        tags,
        valid_hours: r.get(9)?,
        weight_delta: r.get(10)?,
        note: r.get(11)?,
        updated_at: r.get(12)?,
    })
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
        "the", "and", "for", "near", "nearby", "around", "closest", "nearest",
        "house", "houses", "shop", "shops", "store", "stores", "place", "places",
        "center", "centre", "point", "spot", "spots",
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
