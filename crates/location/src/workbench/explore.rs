//! "Explore another city": move the pin there and download its roads in the background, so the
//! chat turn returns at once and places near the centre become routable first.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tracing::warn;

use super::Workbench;
use super::osm::OsmHydrator;
use super::places::{Got, area_box};
use crate::road_source::RoadSource;

/// Tiles (~5.5 km) downloaded on each side of the city centre: 1 gives a ~16 km square.
const RADIUS_TILES: i32 = 1;
/// Failed downloads in a row after which the servers count as down.
const SERVERS_DOWN: usize = 2;
const RETRY_PAUSE: Duration = Duration::from_secs(30);
/// Waits before an incomplete map is tried again by itself.
const AUTO_RETRY: [Duration; 3] =
    [Duration::from_secs(90), Duration::from_secs(5 * 60), Duration::from_secs(15 * 60)];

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
    /// When what is missing is tried again.
    next_try: Option<Instant>,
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
            "retry_in_s": self.next_try.map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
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
            next_try: None,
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
        if full || report["status"] == "ready" {
            return report;
        }

        let job = Job {
            id,
            at,
            roads: Arc::clone(&self.roads),
            state: Arc::clone(&self.state),
            osm: Arc::clone(&self.osm),
            gate: Arc::clone(&self.download_gate),
        };
        tokio::spawn(async move {
            if running && !job.run(known.is_none()).await {
                return;
            }
            for wait in AUTO_RETRY {
                if !job.wait_to_retry(wait).await || !job.run_again().await {
                    return;
                }
            }
        });
        report
    }
}

/// The download for one pin. Its steps return `false` once the pin has moved on.
struct Job {
    id: uuid::Uuid,
    at: (f64, f64),
    roads: Arc<RoadSource>,
    state: Arc<super::WorkbenchState>,
    osm: Arc<OsmHydrator>,
    gate: Arc<Semaphore>,
}

impl Job {
    fn update(&self, change: impl FnOnce(&mut MapDownload)) -> bool {
        self.state.update_map(self.id, change)
    }

    async fn pause(&self, wait: Duration) -> bool {
        let resume = Instant::now() + wait;
        while Instant::now() < resume {
            // A moved pin needs its own map now, so do not keep it waiting.
            if !self.update(|_| ()) {
                return false;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        true
    }

    /// `false` also when nothing is missing, or when the visitor's session is gone.
    async fn wait_to_retry(&self, wait: Duration) -> bool {
        let mut incomplete = false;
        self.update(|d| {
            incomplete = d.status() != "ready";
            d.next_try = incomplete.then(|| Instant::now() + wait);
        });
        incomplete && self.pause(wait).await && Arc::strong_count(&self.state) > 1
    }

    async fn run_again(&self) -> bool {
        self.osm.ask_again(self.at);
        let places_missing = self.osm.area_known(self.at).is_none();
        let still_here = self.update(|d| {
            d.next_try = None;
            (d.done, d.failed) = (0, 0);
            if places_missing {
                d.places = Places::Waiting;
            }
        });
        still_here && self.run(places_missing).await
    }

    async fn run(&self, places_missing: bool) -> bool {
        // One download at a time keeps us within the public map servers' usage limits.
        let Ok(mut permit) = Arc::clone(&self.gate).acquire_owned().await else { return false };
        if places_missing {
            if !self.update(|d| d.places = Places::Downloading) {
                return false;
            }
            let got = self.osm.load_places(self.at).await;
            let stored = self.osm.stored_around(self.at).await.len();
            let shown = self.osm.list_pois(160, Some(self.at)).await;
            let still_here = self.update(|d| {
                d.places = Places::Done(got);
                d.places_stored = stored;
            });
            if !still_here {
                return false;
            }
            self.state.lock().map_pois = shown;
        }
        // Another visitor may have downloaded some of these roads while this one waited.
        let tiles = self.roads.missing_area_tiles(self.at, RADIUS_TILES).await.unwrap_or_default();
        if !self.update(|d| d.total = tiles.len()) {
            return false;
        }
        // Public map servers fail often but briefly, so failed tiles get a later second pass.
        let mut retry = Vec::new();
        let mut failures_in_a_row = 0;
        for tile in tiles {
            if failures_in_a_row >= SERVERS_DOWN {
                break;
            }
            match self.roads.download_tile(tile).await {
                Ok(_) => {
                    failures_in_a_row = 0;
                    if !self.update(|d| d.done += 1) {
                        return false;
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
            // Say so now; it is tried again in a few minutes.
            return self.update(|d| d.failed = d.total - d.done);
        }
        if !retry.is_empty() {
            drop(permit); // others may download during the pause
            if !self.pause(RETRY_PAUSE).await {
                return false;
            }
            let Ok(again) = Arc::clone(&self.gate).acquire_owned().await else { return false };
            permit = again;
        }
        for tile in retry {
            let result = self.roads.download_tile(tile).await;
            if let Err(err) = &result {
                warn!(error = %err, "map tile download failed");
            }
            let counted = self.update(|d| match result {
                Ok(_) => d.done += 1,
                Err(_) => d.failed += 1,
            });
            if !counted {
                return false;
            }
        }
        drop(permit);
        true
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
            next_try: None,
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
