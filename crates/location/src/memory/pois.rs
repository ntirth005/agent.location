use std::collections::HashSet;

use anyhow::Result;
use h3o::{LatLng, Resolution};
use rusqlite::{OptionalExtension, params, params_from_iter};

use crate::executor::normalize::name_rank;
use crate::ports::EngineError;
use crate::types::{OsmPoi, haversine_m};

use super::{
    MemoryStore, build_relaxed_fts5_or_query, build_safe_fts5_query, build_trigram_fts5_query,
    cell_to_i64, i64_to_cell,
};

impl MemoryStore {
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
                let mut bind_vals: Vec<rusqlite::types::Value> = chunk
                    .iter()
                    .copied()
                    .map(rusqlite::types::Value::from)
                    .collect();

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
        // Nearest to the middle first, so the limit never drops close places for far ones.
        let (mid_lat, mid_lon) = ((min_lat + max_lat) / 2.0, (min_lon + max_lon) / 2.0);
        let lon_scale = mid_lat.to_radians().cos().powi(2);
        self.read_async(move |conn| {
            let mut out = Vec::new();
            if categories.is_empty() {
                let mut stmt = conn.prepare_cached(
                    "SELECT osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10
                     FROM osm_pois
                     WHERE lat BETWEEN ?1 AND ?2 AND lon BETWEEN ?3 AND ?4
                     ORDER BY (lat - ?6) * (lat - ?6) + (lon - ?7) * (lon - ?7) * ?8
                     LIMIT ?5",
                )?;
                let rows = stmt.query_map(
                    params![min_lat, max_lat, min_lon, max_lon, lim, mid_lat, mid_lon, lon_scale],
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
                     ORDER BY (lat - {mid_lat:?}) * (lat - {mid_lat:?})
                       + (lon - {mid_lon:?}) * (lon - {mid_lon:?}) * {lon_scale:?}
                     LIMIT ?"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut bound: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(categories.len() + 5);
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

    pub async fn poi_ids_in_box(
        &self,
        min_lat: f64,
        max_lat: f64,
        min_lon: f64,
        max_lon: f64,
    ) -> Result<HashSet<String>, EngineError> {
        self.read_async(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT osm_id FROM osm_pois
                 WHERE lat BETWEEN ?1 AND ?2 AND lon BETWEEN ?3 AND ?4",
            )?;
            let rows = stmt.query_map(params![min_lat, max_lat, min_lon, max_lon], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    /// Full-text substring/token search over `osm_pois_fts`, optionally filtered by category
    /// and proximity-sorted around `bias` `(lat, lon)`. Automatically relaxes multi-word AND
    /// queries to core-token OR queries and trigram FTS5 queries for typo/substring matching.
    pub async fn search_pois_fts(
        &self,
        query: &str,
        category: Option<String>,
        bias: Option<(f64, f64)>,
        limit: usize,
    ) -> Result<Vec<OsmPoi>, EngineError> {
        let fts_expr = build_safe_fts5_query(query);
        let trigram_expr = build_trigram_fts5_query(query);
        if fts_expr.is_empty() && trigram_expr.is_empty() {
            return Ok(Vec::new());
        }
        let relaxed_expr = build_relaxed_fts5_or_query(query);
        let lim = limit.clamp(1, 50) as i64;
        let wanted = query.to_string();
        self.read_async(move |conn| {
            let run_fts = |expr: &str, cat: Option<&str>| -> rusqlite::Result<Vec<OsmPoi>> {
                if expr.is_empty() {
                    return Ok(Vec::new());
                }
                let mut rows_out = Vec::new();
                if let Some(c) = cat {
                    let mut stmt = conn.prepare_cached(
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
                    let mut stmt = conn.prepare_cached(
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

            let run_trigram = |expr: &str, cat: Option<&str>| -> rusqlite::Result<Vec<OsmPoi>> {
                if expr.is_empty() {
                    return Ok(Vec::new());
                }
                let mut rows_out = Vec::new();
                if let Some(c) = cat {
                    let mut stmt = conn.prepare_cached(
                        "SELECT p.osm_id, p.name, p.category, p.raw_tags_json, p.lat, p.lon, p.h3_res9, p.h3_res10
                         FROM osm_pois_trigram f
                         JOIN osm_pois p ON p.rowid = f.rowid
                         WHERE osm_pois_trigram MATCH ?1 AND p.category = ?2
                         ORDER BY bm25(osm_pois_trigram)
                         LIMIT ?3",
                    )?;
                    let rows = stmt.query_map(params![expr, c, lim * 4], map_poi_row)?;
                    for r in rows {
                        rows_out.push(r?);
                    }
                } else {
                    let mut stmt = conn.prepare_cached(
                        "SELECT p.osm_id, p.name, p.category, p.raw_tags_json, p.lat, p.lon, p.h3_res9, p.h3_res10
                         FROM osm_pois_trigram f
                         JOIN osm_pois p ON p.rowid = f.rowid
                         WHERE osm_pois_trigram MATCH ?1
                         ORDER BY bm25(osm_pois_trigram)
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
            if out.is_empty() && !trigram_expr.is_empty() {
                out = run_trigram(&trigram_expr, category.as_deref())?;
            }
            if out.is_empty() && category.is_some() {
                out = run_fts(&fts_expr, None)?;
                if out.is_empty() && !relaxed_expr.is_empty() && relaxed_expr != fts_expr {
                    out = run_fts(&relaxed_expr, None)?;
                }
                if out.is_empty() && !trigram_expr.is_empty() {
                    out = run_trigram(&trigram_expr, None)?;
                }
            }

            if let Some((b_lat, b_lon)) = bias {
                // A chain has more branches in the world than the limit above lets through, so the
                // ones around here are asked for by themselves.
                if !fts_expr.is_empty() && out.len() as i64 >= lim * 4 {
                    let mut stmt = conn.prepare_cached(
                        "SELECT p.osm_id, p.name, p.category, p.raw_tags_json, p.lat, p.lon, p.h3_res9, p.h3_res10
                         FROM osm_pois_fts f
                         JOIN osm_pois p ON p.rowid = f.rowid
                         WHERE osm_pois_fts MATCH ?1
                           AND p.lat BETWEEN ?2 - 0.5 AND ?2 + 0.5
                           AND p.lon BETWEEN ?3 - 0.6 AND ?3 + 0.6
                           AND (?5 IS NULL OR p.category = ?5)
                         ORDER BY bm25(osm_pois_fts)
                         LIMIT ?4",
                    )?;
                    let near = stmt
                        .query_map(params![fts_expr, b_lat, b_lon, lim * 4, category], map_poi_row)?;
                    for row in near {
                        out.push(row?);
                    }
                    let mut seen = HashSet::new();
                    out.retain(|p| seen.insert(p.osm_id.clone()));
                }
                // The exact name first, so nearer half-matches cannot push it past the limit.
                out.sort_by_cached_key(|p| name_rank(&p.name, &wanted) != 0);
                let exact = out.iter().take_while(|p| name_rank(&p.name, &wanted) == 0).count();
                let by_distance = |a: &OsmPoi, b: &OsmPoi| {
                    let da = haversine_m(b_lat, b_lon, a.lat, a.lon);
                    let db = haversine_m(b_lat, b_lon, b.lat, b.lon);
                    da.total_cmp(&db)
                };
                out[..exact].sort_by(by_distance);
                out[exact..].sort_by(by_distance);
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
        let ring2: Vec<i64> = center
            .grid_disk::<Vec<_>>(2)
            .into_iter()
            .map(cell_to_i64)
            .collect();
        let landmark_cats = vec![
            "place".to_string(),
            "landmark".to_string(),
            "mall".to_string(),
            "transit".to_string(),
            "airport".to_string(),
            "hospital".to_string(),
            "park".to_string(),
            "education".to_string(),
        ];
        let candidates = self.query_pois_by_h3_res9(ring2, landmark_cats).await?;

        let mut best_locality: Option<(f64, String)> = None;
        let mut best_landmark: Option<(f64, String)> = None;

        for poi in candidates {
            let d = haversine_m(lat, lon, poi.lat, poi.lon);
            if poi.category == "place" {
                if best_locality.as_ref().is_none_or(|(best_d, _)| d < *best_d) {
                    best_locality = Some((d, poi.name));
                }
            } else if d <= 250.0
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

/// Lightweight lookups used by the workbench OSM hydration layer (replaces the former
/// TypeScript sidecar that opened `location.db` directly).
impl MemoryStore {
    /// Lists up to `limit` POIs, nearest-first (squared-degree distance) when `near` is given.
    pub async fn list_pois_near(
        &self,
        limit: usize,
        near: Option<(f64, f64)>,
    ) -> Result<Vec<OsmPoi>, EngineError> {
        let lim = limit.clamp(1, 2000) as i64;
        self.read_async(move |conn| {
            let mut out = Vec::new();
            if let Some((lat, lon)) = near {
                let mut stmt = conn.prepare_cached(
                    "SELECT osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10
                     FROM osm_pois
                     ORDER BY ((lat - ?1) * (lat - ?1) + (lon - ?2) * (lon - ?2)) ASC
                     LIMIT ?3",
                )?;
                for row in stmt.query_map(params![lat, lon, lim], map_poi_row)? {
                    out.push(row?);
                }
            } else {
                let mut stmt = conn.prepare_cached(
                    "SELECT osm_id, name, category, raw_tags_json, lat, lon, h3_res9, h3_res10
                     FROM osm_pois LIMIT ?1",
                )?;
                for row in stmt.query_map(params![lim], map_poi_row)? {
                    out.push(row?);
                }
            }
            Ok(out)
        })
        .await
    }

    /// True when a POI whose name contains `name` (case-insensitive) exists, optionally only
    /// within `±box_deg` of `near`.
    pub async fn poi_name_exists(
        &self,
        name: &str,
        near: Option<(f64, f64, f64)>,
    ) -> Result<bool, EngineError> {
        let pattern = format!("%{}%", name.trim().to_lowercase());
        self.read_async(move |conn| {
            let found: Option<i64> = if let Some((lat, lon, deg)) = near {
                conn.query_row(
                    "SELECT 1 FROM osm_pois
                     WHERE lower(name) LIKE ?1
                       AND abs(lat - ?2) < ?4 AND abs(lon - ?3) < ?4
                     LIMIT 1",
                    params![pattern, lat, lon, deg],
                    |r| r.get(0),
                )
                .optional()?
            } else {
                conn.query_row(
                    "SELECT 1 FROM osm_pois WHERE lower(name) LIKE ?1 LIMIT 1",
                    params![pattern],
                    |r| r.get(0),
                )
                .optional()?
            };
            Ok(found.is_some())
        })
        .await
    }

    /// True when a personal-overlay entry has exactly this label (case-insensitive).
    pub async fn overlay_label_exists(&self, label: &str) -> Result<bool, EngineError> {
        let label = label.trim().to_lowercase();
        self.read_async(move |conn| {
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM private_overlay WHERE lower(target_label) = ?1 LIMIT 1",
                    params![label],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(found.is_some())
        })
        .await
    }

    /// Coordinates of the shortest-named POI whose name contains `query`.
    pub async fn lookup_poi_coords(&self, query: &str) -> Result<Option<(f64, f64)>, EngineError> {
        let pattern = format!("%{}%", query.trim().to_lowercase());
        self.read_async(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT lat, lon FROM osm_pois WHERE lower(name) LIKE ?1
                     ORDER BY length(name) ASC LIMIT 1",
                    params![pattern],
                    |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?)),
                )
                .optional()?)
        })
        .await
    }
}
