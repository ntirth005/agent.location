use std::collections::HashSet;

use chrono::{NaiveTime, Utc};
use rusqlite::{OptionalExtension, params, params_from_iter};
use uuid::Uuid;

use crate::ports::EngineError;
use crate::types::{
    ActiveWatch, GeofenceRule, MemoryMutation, MemoryOp, MemoryResult, OverlayEntry, WatchCommand,
    WatchOp, WatchResult,
};

use super::{
    MemoryStore, is_valid_hours_window, lat_lon_to_h3_i64, time_in_hours_window, validate_lat_lon,
};

impl MemoryStore {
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
                    && inferred_rule_type != "avoid_road"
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
                let lat = cmd.lat.ok_or_else(|| {
                    EngineError::BadArgs("lat is required for set_geofence".to_string())
                })?;
                let lon = cmd.lon.ok_or_else(|| {
                    EngineError::BadArgs("lon is required for set_geofence".to_string())
                })?;
                validate_lat_lon(lat, lon).map_err(|e| EngineError::BadArgs(e.to_string()))?;
                let eta_threshold_min = cmd.eta_threshold_min.ok_or_else(|| {
                    EngineError::BadArgs(
                        "eta_threshold_min is required for set_geofence".to_string(),
                    )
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
                        EngineError::BadArgs(
                            "webhook_action is required for set_geofence".to_string(),
                        )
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
                    .ok_or_else(|| {
                        EngineError::BadArgs("target or id is required for delete".to_string())
                    })?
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
            let mut stmt = conn.prepare_cached(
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
            let mut stmt = conn.prepare_cached(
                "SELECT id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                        tags_json, valid_hours, weight_delta, note, updated_at
                 FROM private_overlay
                 WHERE target_label = ?1 COLLATE NOCASE
                 ORDER BY CASE rule_type WHEN 'place_alias' THEN 0 ELSE 1 END, updated_at DESC
                 LIMIT 1",
            )?;
            stmt.query_row(params![lbl], map_overlay_row)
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
                let mut stmt = conn.prepare_cached(
                    "SELECT id, target_label, osm_id, rule_type, lat, lon, h3_res9, polygon_json,
                            tags_json, valid_hours, weight_delta, note, updated_at
                     FROM private_overlay
                     WHERE rule_type IN ('avoid_point', 'avoid_polygon', 'rough_surface', 'avoid_road')",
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

    pub async fn sync_watch(&self, cmd: WatchCommand) -> Result<WatchResult, EngineError> {
        let now = Utc::now().timestamp();
        match cmd.op {
            WatchOp::Set => {
                // Callers need not invent an id; the generated one is returned for later removal.
                let watch_id = cmd
                    .watch_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| format!("watch_{}", uuid::Uuid::new_v4().simple()), ToString::to_string);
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
            let mut stmt = conn.prepare_cached(
                "SELECT watch_id, owner_module, categories_json, max_detour_m, expires_at, updated_at
                 FROM active_watches
                 WHERE expires_at IS NULL OR expires_at > ?1
                 ORDER BY updated_at DESC",
            )?;
            let rows = stmt.query_map(params![now_unix], |r| {
                let cats_raw: String = r.get(2)?;
                let categories: Vec<String> = serde_json::from_str(&cats_raw).unwrap_or_default();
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

    pub async fn list_geofences(&self) -> Result<Vec<GeofenceRule>, EngineError> {
        self.read_async(|conn| {
            let mut stmt = conn.prepare_cached(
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
