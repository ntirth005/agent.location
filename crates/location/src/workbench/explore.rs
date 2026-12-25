//! "Explore another city": move the pin there and download its roads in the background, so the
//! chat turn returns at once and places near the centre become routable first.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tracing::warn;

use super::Workbench;
use super::places::{Got, area_box};

/// Tiles (~5.5 km) downloaded on each side of the city centre: 1 gives a ~16 km square.
const RADIUS_TILES: i32 = 1;
/// Failed downloads in a row after which the servers count as down.
const SERVERS_DOWN: usize = 2;
const RETRY_PAUSE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Places {
    /// Another visitor's download goes first.
    Waiting,
    Downloading,
    Done(Got),
}

/// The map around the pin: what is stored and what is still on its way.
#[derive(Debug, Clone)]
pub struct MapDownload {
    /// Tells this download from the ones for earlier pins.
    id: uuid::Uuid,
    place: String,
    at: (f64, f64),
    places: Places,
    places_stored: usize,
    done: usize,
    failed: usize,
    total: usize,
    problem: Option<&'static str>,
}

impl MapDownload {
    fn running(&self) -> bool {
        !matches!(self.places, Places::Done(_)) || self.done + self.failed < self.total
    }

    fn status(&self) -> &'static str {
        let roads_missing = self.total > 0 && self.failed == self.total;
        match self.places {
            _ if self.running() => "downloading",
            Places::Done(Got::All) if self.failed == 0 => "ready",
            Places::Done(Got::Nothing) if roads_missing => "failed",
            _ => "partly_ready",
        }
    }

    pub(super) fn report(&self) -> Value {
        json!({
            "place": self.place,
            "status": self.status(),
            "places": match self.places {
                Places::Waiting => "waiting",
                Places::Downloading => "downloading",
                Places::Done(Got::All) => "ready",
                Places::Done(Got::Middle) => "partly_ready",
                Places::Done(Got::Nothing) => "failed",
            },
            "places_stored": self.places_stored,
            "road_areas_downloaded": self.done,
            "road_areas_failed": self.failed,
            "road_areas_total": self.total,
            "box": area_box(self.at),
            "problem": self.problem,
        })
    }
}

impl super::WorkbenchState {
    /// Changes the running download; `false` when the pin has moved on since.
    fn update_map(&self, id: uuid::Uuid, change: impl FnOnce(&mut MapDownload)) -> bool {
        match self.lock().map_download.as_mut().filter(|d| d.id == id) {
            Some(d) => {
                change(d);
                true
            }
            None => false,
        }
    }
}

impl Workbench {
    pub(super) fn active_download(&self) -> Option<Value> {
        let g = self.state.lock();
        g.map_download.as_ref().filter(|d| d.running()).map(MapDownload::report)
    }

    pub(super) async fn explore_area(&self, args: &Value) -> Value {
        let fail = |msg: &str| json!({ "ok": false, "error": msg });
        let place = args.get("place").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let current = self.state.lock().map_download.clone();
        if place.is_empty() {
            return match current {
                Some(d) => json!({ "ok": true, "result": d.report() }),
                None => fail("no map download has been requested"),
            };
        }
        if super::server::storage_is_low(&self.engine.config().runtime.db_path) {
            return fail("the server is low on storage, so no further map can be downloaded");
        }
        let Some((lat, lon, name)) = self.osm.geocode_area(place).await else {
            return fail("could not find that place");
        };
        if let Err(err) = self.drop_pin(lat, lon, Some(name.clone()), true).await {
            warn!(error = %err, "could not move the pin to the new area");
            return fail("could not move to that place");
        }
        self.state.lock().active_route = None;
        let report = self.prepare_map().await;
        json!({ "ok": true, "result": report, "note": "the pin has moved there" })
    }

    /// Downloads whatever is missing of the places and roads around the pin, in the background.
    /// Returns where that stands; `Null` when downloads are switched off.
    pub(super) async fn prepare_map(&self) -> Value {
        if !self.osm.enabled() {
            return Value::Null;
        }
        let pin = self.pin();
        let at = (pin.lat, pin.lon);
        let known = self.osm.area_known(at);
        let tiles = self.roads.missing_area_tiles(at, RADIUS_TILES).await.unwrap_or_default();
        let id = uuid::Uuid::new_v4();
        let mut download = MapDownload {
            id,
            place: pin.label,
            at,
            places: known.map_or(Places::Waiting, Places::Done),
            places_stored: self.osm.stored_around(at).await.len(),
            done: 0,
            failed: 0,
            total: tiles.len(),
            problem: None,
        };
        let full = super::server::storage_is_low(&self.engine.config().runtime.db_path);
        if full && download.running() {
            download.problem = Some("The server is low on storage.");
            download.places = Places::Done(known.unwrap_or(Got::Nothing));
            download.failed = download.total;
        }
        let report = download.report();
        let running = download.running();
        {
            let mut g = self.state.lock();
            // The pin moved again meanwhile; that move prepares its own map.
            if (g.pin.lat, g.pin.lon) != at {
                return report;
            }
            g.map_download = Some(download);
        }
        if !running {
            return report;
        }

        let (roads, state, osm) =
            (Arc::clone(&self.roads), Arc::clone(&self.state), Arc::clone(&self.osm));
        let gate = Arc::clone(&self.download_gate);
        tokio::spawn(async move {
            // One download at a time keeps us within the public map servers' usage limits.
            let Ok(mut permit) = Arc::clone(&gate).acquire_owned().await else { return };
            if known.is_none() {
                if !state.update_map(id, |d| d.places = Places::Downloading) {
                    return;
                }
                let got = osm.load_places(at).await;
                let stored = osm.stored_around(at).await.len();
                let shown = osm.list_pois(160, Some(at)).await;
                let still_here = state.update_map(id, |d| {
                    d.places = Places::Done(got);
                    d.places_stored = stored;
                });
                if !still_here {
                    return;
                }
                state.lock().map_pois = shown;
            }
            // Another visitor may have downloaded some of these roads while this one waited.
            let tiles = roads.missing_area_tiles(at, RADIUS_TILES).await.unwrap_or(tiles);
            if !state.update_map(id, |d| d.total = tiles.len()) {
                return;
            }
            // Public map servers fail often but briefly, so failed tiles get a later second pass.
            let mut retry = Vec::new();
            let mut failures_in_a_row = 0;
            for tile in tiles {
                if failures_in_a_row >= SERVERS_DOWN {
                    retry.push(tile);
                    continue;
                }
                match roads.download_tile(tile).await {
                    Ok(_) => {
                        failures_in_a_row = 0;
                        if !state.update_map(id, |d| d.done += 1) {
                            return;
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "map tile download failed; will retry at the end");
                        failures_in_a_row += 1;
                        retry.push(tile);
                    }
                }
            }
            if failures_in_a_row >= SERVERS_DOWN {
                // Say so now; the visitor can retry.
                state.update_map(id, |d| d.failed = d.total - d.done);
                return;
            }
            if !retry.is_empty() {
                drop(permit); // others may download during the pause
                let resume = tokio::time::Instant::now() + RETRY_PAUSE;
                while tokio::time::Instant::now() < resume {
                    // A moved pin needs its own map now, so do not keep it waiting.
                    if !state.update_map(id, |_| ()) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                let Ok(again) = gate.acquire_owned().await else { return };
                permit = again;
            }
            for tile in retry {
                let result = roads.download_tile(tile).await;
                if let Err(err) = &result {
                    warn!(error = %err, "map tile download failed");
                }
                let counted = state.update_map(id, |d| match result {
                    Ok(_) => d.done += 1,
                    Err(_) => d.failed += 1,
                });
                if !counted {
                    return;
                }
            }
            drop(permit);
        });
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_only_when_everything_is_stored() {
        let mut d = MapDownload {
            id: uuid::Uuid::nil(),
            place: "Jabalpur".into(),
            at: (23.16, 79.93),
            places: Places::Downloading,
            places_stored: 0,
            done: 0,
            failed: 0,
            total: 2,
            problem: None,
        };
        assert_eq!(d.status(), "downloading");
        d.places = Places::Done(Got::All);
        assert_eq!(d.status(), "downloading", "roads are still missing");
        d.done = 2;
        assert_eq!(d.status(), "ready");
        d.places = Places::Done(Got::Middle);
        assert_eq!(d.status(), "partly_ready");
        (d.places, d.done, d.failed) = (Places::Done(Got::Nothing), 0, 2);
        assert_eq!(d.status(), "failed");
    }
}
