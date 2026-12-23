use anyhow::Result;
use rusqlite::params;

use crate::ports::EngineError;
use crate::types::{BoundingBox, OsmRoad, haversine_m, point_to_polyline_distance_m};
use crate::valhalla::decode_polyline6;

use super::{
    MemoryStore, build_relaxed_fts5_or_query, build_safe_fts5_query, build_trigram_fts5_query,
};

impl MemoryStore {
    /// Synchronous bulk insert for named/ref-tagged OSM highway segments inside a single transaction.
    pub fn bulk_upsert_roads_sync(&self, roads: &[OsmRoad]) -> Result<usize> {
        self.with_writer(|conn| {
            let tx = conn.transaction()?;
            {
                // Use ON CONFLICT DO UPDATE so SQLite fires AFTER UPDATE triggers and keeps
                // external-content `osm_roads_fts`, `osm_roads_trigram`, and `osm_roads_rtree` synchronized.
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO osm_roads
                     (way_id, name, name_norm, ref_code, highway_class, locality, oneway, bridge,
                      surface, lit, min_lat, max_lat, min_lon, max_lon, centroid_lat, centroid_lon,
                      length_m, polyline6, h3_res9_mid)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
                     ON CONFLICT(way_id) DO UPDATE SET
                         name = excluded.name,
                         name_norm = excluded.name_norm,
                         ref_code = excluded.ref_code,
                         highway_class = excluded.highway_class,
                         locality = excluded.locality,
                         oneway = excluded.oneway,
                         bridge = excluded.bridge,
                         surface = excluded.surface,
                         lit = excluded.lit,
                         min_lat = excluded.min_lat,
                         max_lat = excluded.max_lat,
                         min_lon = excluded.min_lon,
                         max_lon = excluded.max_lon,
                         centroid_lat = excluded.centroid_lat,
                         centroid_lon = excluded.centroid_lon,
                         length_m = excluded.length_m,
                         polyline6 = excluded.polyline6,
                         h3_res9_mid = excluded.h3_res9_mid",
                )?;
                for r in roads {
                    let lit_val: Option<i64> = r.lit.map(|b| if b { 1 } else { 0 });
                    stmt.execute(params![
                        r.way_id,
                        r.name,
                        r.name_norm,
                        r.ref_code,
                        r.highway_class,
                        r.locality,
                        i64::from(r.oneway),
                        if r.bridge { 1_i64 } else { 0_i64 },
                        r.surface,
                        lit_val,
                        r.min_lat,
                        r.max_lat,
                        r.min_lon,
                        r.max_lon,
                        r.centroid_lat,
                        r.centroid_lon,
                        r.length_m,
                        r.polyline6,
                        r.h3_res9_mid,
                    ])?;
                }
            }
            tx.commit()?;
            self.inner.roads_version.fetch_add(1, std::sync::atomic::Ordering::Release);
            Ok(roads.len())
        })
    }

    pub(crate) fn roads_version(&self) -> u64 {
        self.inner.roads_version.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn graph_cache(&self) -> &tokio::sync::Mutex<crate::router::GraphCache> {
        &self.inner.graph_cache
    }

    pub async fn bulk_upsert_roads(&self, roads: Vec<OsmRoad>) -> Result<usize, EngineError> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.bulk_upsert_roads_sync(&roads))
            .await
            .map_err(|e| EngineError::Internal(anyhow::anyhow!("DB roads bulk insert join error: {e}")))?
            .map_err(EngineError::Internal)
    }

    pub async fn count_roads(&self) -> Result<i64, EngineError> {
        self.read_async(|conn| {
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM osm_roads", [], |r| r.get(0))?;
            Ok(count)
        })
        .await
    }

    /// Query named OSM highway segments whose bounding box overlaps `[min_lat..max_lat, min_lon..max_lon]`
    /// using the 2D `osm_roads_rtree` spatial index.
    pub async fn query_roads_by_bbox(
        &self,
        min_lat: f64,
        max_lat: f64,
        min_lon: f64,
        max_lon: f64,
        limit: usize,
    ) -> Result<Vec<OsmRoad>, EngineError> {
        let lim = limit.clamp(1, 20_000) as i64;
        self.read_async(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT r.way_id, r.name, r.name_norm, r.ref_code, r.highway_class, r.locality,
                        r.oneway, r.bridge, r.surface, r.lit, r.min_lat, r.max_lat, r.min_lon,
                        r.max_lon, r.centroid_lat, r.centroid_lon, r.length_m, r.polyline6,
                        r.h3_res9_mid
                 FROM osm_roads_rtree rt
                 JOIN osm_roads r ON r.rowid = rt.id
                 WHERE rt.max_lat >= ?1 AND rt.min_lat <= ?2
                   AND rt.max_lon >= ?3 AND rt.min_lon <= ?4
                 LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![min_lat, max_lat, min_lon, max_lon, lim],
                map_road_row,
            )?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Query bridge/flyover segments (`bridge = 1`) overlapping a bounding box (used by `no_flyovers`)
    /// backed by the 2D `osm_roads_rtree` spatial index.
    pub async fn query_bridge_roads_by_bbox(
        &self,
        min_lat: f64,
        max_lat: f64,
        min_lon: f64,
        max_lon: f64,
        limit: usize,
    ) -> Result<Vec<OsmRoad>, EngineError> {
        let lim = limit.clamp(1, 200) as i64;
        self.read_async(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT r.way_id, r.name, r.name_norm, r.ref_code, r.highway_class, r.locality,
                        r.oneway, r.bridge, r.surface, r.lit, r.min_lat, r.max_lat, r.min_lon,
                        r.max_lon, r.centroid_lat, r.centroid_lon, r.length_m, r.polyline6,
                        r.h3_res9_mid
                 FROM osm_roads_rtree rt
                 JOIN osm_roads r ON r.rowid = rt.id
                 WHERE r.bridge = 1
                   AND rt.max_lat >= ?1 AND rt.min_lat <= ?2
                   AND rt.max_lon >= ?3 AND rt.min_lon <= ?4
                 ORDER BY r.length_m DESC
                 LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![min_lat, max_lat, min_lon, max_lon, lim],
                map_road_row,
            )?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Full-text search over `osm_roads_fts` with automatic trigram FTS5 fallback for typos/substrings,
    /// optionally scoped to a corridor bounding box (with automatic global fallback if empty).
    pub async fn search_roads_fts(
        &self,
        query: &str,
        bbox: Option<BoundingBox>,
        limit: usize,
    ) -> Result<Vec<OsmRoad>, EngineError> {
        let fts_expr = build_safe_fts5_query(query);
        let trigram_expr = build_trigram_fts5_query(query);
        if fts_expr.is_empty() && trigram_expr.is_empty() {
            return Ok(Vec::new());
        }
        let relaxed_expr = build_relaxed_fts5_or_query(query);
        let lim = limit.clamp(1, 200) as i64;

        self.read_async(move |conn| {
            let run_fts =
                |expr: &str, bb: Option<BoundingBox>| -> rusqlite::Result<Vec<OsmRoad>> {
                    if expr.is_empty() {
                        return Ok(Vec::new());
                    }
                    let mut rows_out = Vec::new();
                    if let Some(b) = bb {
                        let mut stmt = conn.prepare_cached(
                            "SELECT r.way_id, r.name, r.name_norm, r.ref_code, r.highway_class,
                                    r.locality, r.oneway, r.bridge, r.surface, r.lit,
                                    r.min_lat, r.max_lat, r.min_lon, r.max_lon,
                                    r.centroid_lat, r.centroid_lon, r.length_m, r.polyline6, r.h3_res9_mid
                             FROM osm_roads_fts f
                             JOIN osm_roads r ON r.rowid = f.rowid
                             WHERE osm_roads_fts MATCH ?1
                               AND r.max_lat >= ?2 AND r.min_lat <= ?3
                               AND r.max_lon >= ?4 AND r.min_lon <= ?5
                             ORDER BY bm25(osm_roads_fts)
                             LIMIT ?6",
                        )?;
                        let rows = stmt.query_map(
                            params![expr, b.min_lat, b.max_lat, b.min_lon, b.max_lon, lim],
                            map_road_row,
                        )?;
                        for r in rows {
                            rows_out.push(r?);
                        }
                    } else {
                        let mut stmt = conn.prepare_cached(
                            "SELECT r.way_id, r.name, r.name_norm, r.ref_code, r.highway_class,
                                    r.locality, r.oneway, r.bridge, r.surface, r.lit,
                                    r.min_lat, r.max_lat, r.min_lon, r.max_lon,
                                    r.centroid_lat, r.centroid_lon, r.length_m, r.polyline6, r.h3_res9_mid
                             FROM osm_roads_fts f
                             JOIN osm_roads r ON r.rowid = f.rowid
                             WHERE osm_roads_fts MATCH ?1
                             ORDER BY bm25(osm_roads_fts)
                             LIMIT ?2",
                        )?;
                        let rows = stmt.query_map(params![expr, lim], map_road_row)?;
                        for r in rows {
                            rows_out.push(r?);
                        }
                    }
                    Ok(rows_out)
                };

            let run_trigram =
                |expr: &str, bb: Option<BoundingBox>| -> rusqlite::Result<Vec<OsmRoad>> {
                    if expr.is_empty() {
                        return Ok(Vec::new());
                    }
                    let mut rows_out = Vec::new();
                    if let Some(b) = bb {
                        let mut stmt = conn.prepare_cached(
                            "SELECT r.way_id, r.name, r.name_norm, r.ref_code, r.highway_class,
                                    r.locality, r.oneway, r.bridge, r.surface, r.lit,
                                    r.min_lat, r.max_lat, r.min_lon, r.max_lon,
                                    r.centroid_lat, r.centroid_lon, r.length_m, r.polyline6, r.h3_res9_mid
                             FROM osm_roads_trigram f
                             JOIN osm_roads r ON r.rowid = f.rowid
                             WHERE osm_roads_trigram MATCH ?1
                               AND r.max_lat >= ?2 AND r.min_lat <= ?3
                               AND r.max_lon >= ?4 AND r.min_lon <= ?5
                             ORDER BY bm25(osm_roads_trigram)
                             LIMIT ?6",
                        )?;
                        let rows = stmt.query_map(
                            params![expr, b.min_lat, b.max_lat, b.min_lon, b.max_lon, lim],
                            map_road_row,
                        )?;
                        for r in rows {
                            rows_out.push(r?);
                        }
                    } else {
                        let mut stmt = conn.prepare_cached(
                            "SELECT r.way_id, r.name, r.name_norm, r.ref_code, r.highway_class,
                                    r.locality, r.oneway, r.bridge, r.surface, r.lit,
                                    r.min_lat, r.max_lat, r.min_lon, r.max_lon,
                                    r.centroid_lat, r.centroid_lon, r.length_m, r.polyline6, r.h3_res9_mid
                             FROM osm_roads_trigram f
                             JOIN osm_roads r ON r.rowid = f.rowid
                             WHERE osm_roads_trigram MATCH ?1
                             ORDER BY bm25(osm_roads_trigram)
                             LIMIT ?2",
                        )?;
                        let rows = stmt.query_map(params![expr, lim], map_road_row)?;
                        for r in rows {
                            rows_out.push(r?);
                        }
                    }
                    Ok(rows_out)
                };

            let mut out = run_fts(&fts_expr, bbox)?;
            if out.is_empty() && !relaxed_expr.is_empty() && relaxed_expr != fts_expr {
                out = run_fts(&relaxed_expr, bbox)?;
            }
            if out.is_empty() && !trigram_expr.is_empty() {
                out = run_trigram(&trigram_expr, bbox)?;
            }
            if out.is_empty() && bbox.is_some() {
                out = run_fts(&fts_expr, None)?;
                if out.is_empty() && !relaxed_expr.is_empty() && relaxed_expr != fts_expr {
                    out = run_fts(&relaxed_expr, None)?;
                }
                if out.is_empty() && !trigram_expr.is_empty() {
                    out = run_trigram(&trigram_expr, None)?;
                }
            }
            Ok(out)
        })
        .await
    }

    /// Find named OSM road segments passing within `radius_m` of `(lat, lon)`, sorted by
    /// perpendicular distance to their polyline geometry (closest first).
    pub async fn query_roads_near_point(
        &self,
        lat: f64,
        lon: f64,
        radius_m: f64,
        limit: usize,
    ) -> Result<Vec<(OsmRoad, f64)>, EngineError> {
        let pad_lat = (radius_m / 111_320.0).max(0.002);
        let pad_lon = (radius_m / (111_320.0 * lat.to_radians().cos().abs().max(0.2))).max(0.002);
        let raw = self
            .query_roads_by_bbox(
                lat - pad_lat,
                lat + pad_lat,
                lon - pad_lon,
                lon + pad_lon,
                300,
            )
            .await?;

        let mut scored: Vec<(OsmRoad, f64)> = raw
            .into_iter()
            .filter_map(|road| {
                let d = decode_polyline6(&road.polyline6)
                    .ok()
                    .filter(|pts| !pts.is_empty())
                    .map(|pts| point_to_polyline_distance_m(lat, lon, &pts))
                    .unwrap_or_else(|| haversine_m(lat, lon, road.centroid_lat, road.centroid_lon));
                if d <= radius_m {
                    Some((road, d))
                } else {
                    None
                }
            })
            .collect();

        scored.sort_by(|a, b| a.1.total_cmp(&b.1));
        scored.truncate(limit.max(1));
        Ok(scored)
    }
}

fn map_road_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OsmRoad> {
    let oneway_raw: i64 = r.get(6)?;
    let bridge_raw: i64 = r.get(7)?;
    let lit_raw: Option<i64> = r.get(9)?;
    Ok(OsmRoad {
        way_id: r.get(0)?,
        name: r.get(1)?,
        name_norm: r.get(2)?,
        ref_code: r.get(3)?,
        highway_class: r.get(4)?,
        locality: r.get(5)?,
        oneway: oneway_raw.clamp(-1, 1) as i8,
        bridge: bridge_raw != 0,
        surface: r.get(8)?,
        lit: lit_raw.map(|v| v != 0),
        min_lat: r.get(10)?,
        max_lat: r.get(11)?,
        min_lon: r.get(12)?,
        max_lon: r.get(13)?,
        centroid_lat: r.get(14)?,
        centroid_lon: r.get(15)?,
        length_m: r.get(16)?,
        polyline6: r.get(17)?,
        h3_res9_mid: r.get(18)?,
    })
}
