use rusqlite::{OptionalExtension, params};

use crate::ports::EngineError;
use crate::types::{GeocodeCacheEntry, HabitTrip, TripLogEntry, WebCacheEntry};

use super::MemoryStore;

impl MemoryStore {
    pub async fn get_web_cache(
        &self,
        osm_id: &str,
        now_unix: i64,
    ) -> Result<Option<WebCacheEntry>, EngineError> {
        let id = osm_id.to_string();
        self.read_async(move |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT osm_id, open_hours, rating, phone, summary_json, source_url, fetched_at, expires_at
                 FROM web_cache WHERE osm_id = ?1 AND expires_at > ?2",
            )?;
            stmt.query_row(params![id, now_unix], |r| {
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
            })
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
            let mut stmt = conn.prepare_cached(
                "SELECT query_norm, display_name, locality, lat, lon, fetched_at, expires_at
                 FROM geocode_cache WHERE query_norm = ?1 AND expires_at > ?2",
            )?;
            stmt.query_row(params![q, now_unix], |r| {
                Ok(GeocodeCacheEntry {
                    query_norm: r.get(0)?,
                    display_name: r.get(1)?,
                    locality: r.get(2)?,
                    lat: r.get(3)?,
                    lon: r.get(4)?,
                    fetched_at: r.get(5)?,
                    expires_at: r.get(6)?,
                })
            })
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
            let mut stmt = conn.prepare_cached(
                "SELECT trip_id, origin_h3_8, dest_h3_8, dest_label, weekday_mask, time_bucket,
                        h3_res9_path, trip_count, last_seen_at
                 FROM habit_trips
                 WHERE origin_h3_8 = ?1
                   AND time_bucket BETWEEN ?2 AND ?3
                   AND (weekday_mask & ?4) != 0",
            )?;
            let rows = stmt.query_map(
                params![origin_h3_8, time_bucket - 2, time_bucket + 2, weekday_bit],
                |r| {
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
                },
            )?;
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
        let new_ewma = self
            .write_async(move |conn| {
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
            .await?;
        self.invalidate_global_speed_cache();
        Ok(new_ewma)
    }

    /// Estimate a congestion duration multiplier for a given `(day_of_week, slot_5min)` compared
    /// against overall baseline speeds recorded in `edge_speed_history`. Returns `1.0` when sparse.
    pub async fn get_slot_duration_multiplier(
        &self,
        day_of_week: i64,
        slot_5min: i64,
    ) -> Result<f64, EngineError> {
        let cached_global = self.cached_global_speed_avg();
        let store = self.clone();
        self.read_async(move |conn| {
            let mut slot_stmt = conn.prepare_cached(
                "SELECT AVG(ewma_kph) FROM edge_speed_history
                 WHERE day_of_week = ?1 AND slot_5min BETWEEN ?2 AND ?3",
            )?;
            let slot_avg: Option<f64> = slot_stmt
                .query_row(
                    params![day_of_week, slot_5min - 2, slot_5min + 2],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();

            let global_avg = match cached_global {
                Some(cached) => cached,
                None => {
                    let mut global_stmt =
                        conn.prepare_cached("SELECT AVG(ewma_kph) FROM edge_speed_history")?;
                    let fresh: Option<f64> =
                        global_stmt.query_row([], |r| r.get(0)).optional()?.flatten();
                    store.set_cached_global_speed_avg(fresh);
                    fresh
                }
            };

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
            let mut stmt = conn.prepare_cached(
                "SELECT AVG(ratio) FROM (
                    SELECT ratio FROM regret_log
                    WHERE vehicle = ?1 AND corridor_hash = ?2
                    ORDER BY recorded_at DESC LIMIT 20
                 )",
            )?;
            let avg: Option<f64> = stmt
                .query_row(params![veh, chash], |r| r.get(0))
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
            let mut stmt = conn.prepare_cached(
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
}
