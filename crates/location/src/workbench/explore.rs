//! "Explore another city": move the pin there and download its roads in the background, so the
//! chat turn returns at once and places near the centre become routable first.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tracing::warn;

use super::Workbench;

/// Tiles (~5.5 km) downloaded on each side of the city centre: 1 gives a ~16 km square.
const RADIUS_TILES: i32 = 1;
const RETRY_PAUSE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize)]
pub struct MapDownload {
    pub place: String,
    pub done: usize,
    pub failed: usize,
    pub total: usize,
}

impl MapDownload {
    fn running(&self) -> bool {
        self.done + self.failed < self.total
    }

    fn report(&self) -> Value {
        let status = match (self.running(), self.failed) {
            (true, _) => "downloading",
            (false, 0) => "ready",
            (false, n) if n < self.total => "partly_ready",
            _ => "failed",
        };
        json!({
            "place": self.place,
            "status": status,
            "areas_downloaded": self.done,
            "areas_failed": self.failed,
            "areas_total": self.total,
        })
    }
}

impl super::WorkbenchState {
    fn count_tile(&self, ok: bool) {
        if let Some(d) = self.lock().map_download.as_mut() {
            if ok {
                d.done += 1;
            } else {
                d.failed += 1;
            }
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
        // One download at a time keeps us within the public map servers' usage limits.
        if let Some(d) = current.filter(MapDownload::running) {
            return json!({ "ok": true, "result": d.report(), "note": "another download is still running" });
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
        let tiles = match self.roads.missing_area_tiles((lat, lon), RADIUS_TILES).await {
            Ok(tiles) => tiles,
            Err(err) => return fail(&err.to_string()),
        };
        let download = MapDownload { place: name, done: 0, failed: 0, total: tiles.len() };
        let report = download.report();
        if tiles.is_empty() {
            self.state.lock().map_download = Some(download);
            return json!({ "ok": true, "result": report, "note": "the pin has moved there" });
        }
        let Ok(permit) = Arc::clone(&self.download_gate).try_acquire_owned() else {
            self.state.lock().map_download = None;
            return json!({ "ok": true, "note": "the pin has moved there, but another map download is running; ask to explore it again in a few minutes" });
        };
        self.state.lock().map_download = Some(download);

        let (roads, state) = (Arc::clone(&self.roads), Arc::clone(&self.state));
        tokio::spawn(async move {
            let _permit = permit;
            // Public map servers fail often but briefly, so failed tiles get a later second pass.
            let mut retry = Vec::new();
            for tile in tiles {
                match roads.download_tile(tile).await {
                    Ok(_) => state.count_tile(true),
                    Err(err) => {
                        warn!(error = %err, "map tile download failed; will retry at the end");
                        retry.push(tile);
                    }
                }
            }
            if !retry.is_empty() {
                tokio::time::sleep(RETRY_PAUSE).await;
            }
            for tile in retry {
                let result = roads.download_tile(tile).await;
                if let Err(err) = &result {
                    warn!(error = %err, "map tile download failed");
                }
                state.count_tile(result.is_ok());
            }
        });
        json!({ "ok": true, "result": report, "note": "the pin has moved there" })
    }
}
