//! Named places for wherever the pin is. The map picture shows every shop, so the search has to
//! know them too: all named places around the pin are downloaded at once and stored.
//!
//! Also the second name server (Photon), for when the first (Nominatim) does not answer. It turns
//! away shared hosting addresses such as Render's.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tracing::{debug, info, warn};

use super::osm::{
    MapPoi, OsmHydrator, hit_f64, hit_name, hit_str, is_lat_lon_literal, normalize_osm_category,
};
use crate::executor::normalize::name_rank;
use crate::executor::road_match::plausibly_named;
use crate::types::haversine_m;

/// Half the side of the downloaded square, in degrees of latitude (~3 km).
const HALF_DEG: f64 = 0.027;
/// Keeps the busiest city centres within a small server's memory.
const MAX_PLACES: usize = 15_000;
/// A pin this close to an earlier download needs no new one.
const SAME_AREA_M: f64 = 1_000.0;
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(120);
/// Rows per write, so other users are not kept waiting for the database.
const BATCH: usize = 500;

const COLUMNS: [&str; 18] = [
    "name", "name:en", "shop", "amenity", "tourism", "leisure", "office", "healthcare", "railway",
    "public_transport", "place", "cuisine", "brand", "addr:street", "opening_hours", "phone",
    "craft", "historic",
];

pub(super) struct Area {
    at: (f64, f64),
    asked: Instant,
    got: Got,
    /// Incomplete, and to be asked for again whenever the next download comes.
    ask_again: bool,
}

/// How much of the area around a pin is stored, from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Got {
    Nothing,
    /// The main server did not answer; only the middle came from the slower one.
    Middle,
    All,
}

impl Area {
    fn is_near(&self, at: (f64, f64)) -> bool {
        haversine_m(self.at.0, self.at.1, at.0, at.1) < SAME_AREA_M
    }
}

impl OsmHydrator {
    /// Stores all named places around a point, unless that was done lately. Waits at most `wait`;
    /// the download goes on in the background after that.
    pub async fn load_places_around(self: &Arc<Self>, at: (f64, f64), wait: Duration) {
        if !self.enabled() {
            return;
        }
        let osm = Arc::clone(self);
        let work = tokio::spawn(async move { osm.load_places(at).await });
        if tokio::time::timeout(wait, work).await.is_err() {
            debug!("places around the pin are still downloading");
        }
    }

    /// What an earlier download around here brought, if there was one lately.
    pub(super) fn area_known(&self, at: (f64, f64)) -> Option<Got> {
        let mut areas = self.areas.lock().unwrap_or_else(|e| e.into_inner());
        areas.retain(|a| a.asked.elapsed() < KEEP);
        let settled =
            |a: &&Area| a.got == Got::All || (!a.ask_again && a.asked.elapsed() < RETRY_AFTER);
        areas.iter().filter(|a| a.is_near(at)).filter(settled).map(|a| a.got).max()
    }

    /// The best an earlier download brought, however long ago it was.
    fn stored_before(&self, at: (f64, f64)) -> Got {
        let areas = self.areas.lock().unwrap_or_else(|e| e.into_inner());
        areas.iter().filter(|a| a.is_near(at)).map(|a| a.got).max().unwrap_or(Got::Nothing)
    }

    fn note_area(&self, at: (f64, f64), got: Got) {
        let mut areas = self.areas.lock().unwrap_or_else(|e| e.into_inner());
        areas.retain(|a| a.got == Got::All || !a.is_near(at));
        areas.push(Area { at, asked: Instant::now(), got, ask_again: false });
    }

    /// Lets an incomplete area be downloaded again at once.
    pub(super) fn ask_again(&self, at: (f64, f64)) {
        let mut areas = self.areas.lock().unwrap_or_else(|e| e.into_inner());
        areas.iter_mut().filter(|a| a.is_near(at)).for_each(|a| a.ask_again = true);
    }

    /// The built-in map needs no download around its own start.
    pub(super) async fn trust_built_in_places(&self, at: (f64, f64)) {
        const BUILT_IN: usize = 100;
        if self.stored_around(at).await.len() >= BUILT_IN {
            self.note_area(at, Got::All);
        }
    }

    /// Ids of the places stored in the square that is downloaded around a pin.
    pub(super) async fn stored_around(&self, at: (f64, f64)) -> std::collections::HashSet<String> {
        let [south, west, north, east] = area_box(at);
        self.memory().poi_ids_in_box(south, north, west, east).await.unwrap_or_default()
    }

    /// Named places in view, nearest to its middle first.
    pub(super) async fn places_in_view(&self, [south, west, north, east]: [f64; 4]) -> Vec<Value> {
        let found =
            self.memory().query_pois_by_bbox(south, north, west, east, Vec::new(), 500).await;
        let shown = |p: crate::types::OsmPoi| {
            let tags: Value = serde_json::from_str(&p.raw_tags_json).unwrap_or(Value::Null);
            let hours = tags.get("opening_hours").cloned();
            json!({
                "osm_id": p.osm_id, "name": p.name, "category": p.category,
                "lat": p.lat, "lon": p.lon,
                "tags": hours.map_or_else(|| json!({}), |h| json!({ "opening_hours": h })),
            })
        };
        found.unwrap_or_default().into_iter().map(shown).collect()
    }

    pub(super) async fn load_places(&self, at: (f64, f64)) -> Got {
        // One download at a time, as the public map servers ask.
        let _one = self.place_download.lock().await;
        if let Some(got) = self.area_known(at) {
            return got;
        }
        let started = Instant::now();
        let mut places = self.places_from_overpass(at, HALF_DEG).await;
        if places.as_ref().is_some_and(|p| p.len() >= MAX_PLACES) {
            // The limit cut some off, so make sure the nearest are complete.
            let near = self.places_from_overpass(at, HALF_DEG / 2.5).await;
            if let (Some(all), Some(near)) = (places.as_mut(), near) {
                all.extend(near);
            }
        }
        let (mut places, got) = match places {
            Some(p) => (p, Got::All),
            // The slower server's part is stored already.
            None if self.stored_before(at) == Got::Middle => (Vec::new(), Got::Middle),
            None => match self.places_from_osm_api(at).await {
                p if p.is_empty() => (p, Got::Nothing),
                p => (p, Got::Middle),
            },
        };

        let away = |p: &MapPoi| haversine_m(at.0, at.1, p.lat, p.lon);
        places.sort_by(|a, b| away(a).total_cmp(&away(b)));
        // Places already stored keep their record.
        let mut known = self.stored_around(at).await;
        places.retain(|p| known.insert(p.osm_id.clone()));
        let mut stored = 0;
        for batch in places.chunks(BATCH) {
            stored += self.upsert_pois(batch).await;
        }
        // Only now: until every row is written, a search must keep waiting.
        self.note_area(at, got);
        info!(stored, ?got, ms = started.elapsed().as_millis() as u64, "loaded places around the pin");
        got
    }

    /// `None` when no server answered. Asks for a plain table: a tenth of the memory of JSON.
    async fn places_from_overpass(&self, (lat, lon): (f64, f64), half: f64) -> Option<Vec<MapPoi>> {
        let half_lon = half / lat.to_radians().cos().max(0.2);
        let columns = COLUMNS.map(|c| format!("\"{c}\"")).join(",");
        let query = format!(
            "[out:csv(::type,::id,::lat,::lon,{columns};true;\"\t\")][timeout:25];\
             nwr[\"name\"][~\"^(shop|amenity|tourism|leisure|office|healthcare|railway|public_transport|place|craft|historic)$\"~\".\"]\
             ({:.5},{:.5},{:.5},{:.5});out center qt {MAX_PLACES};",
            lat - half,
            lon - half_lon,
            lat + half,
            lon + half_lon
        );
        for endpoint in &self.overpass_urls {
            let sent = self
                .http
                .post(endpoint)
                .form(&[("data", query.as_str())])
                .timeout(Duration::from_secs(30))
                .send()
                .await;
            let body = match sent {
                Ok(r) if r.status().is_success() => r.text().await.unwrap_or_default(),
                Ok(r) => {
                    warn!(endpoint = %endpoint, status = %r.status(), "place download refused");
                    continue;
                }
                Err(err) => {
                    warn!(endpoint = %endpoint, error = %err, "place download failed");
                    continue;
                }
            };
            // The heading row proves this is a real answer and not an error page. An empty table may
            // be a server that ran out of time, so the next one is asked as well.
            if body.starts_with("@type") {
                let places = parse_table(&body);
                if !places.is_empty() {
                    return Some(places);
                }
            }
            warn!(endpoint = %endpoint, "place download came back empty");
        }
        None
    }

    /// Slower and smaller (~3 km square): the main OpenStreetMap server, in nine small boxes.
    async fn places_from_osm_api(&self, (lat, lon): (f64, f64)) -> Vec<MapPoi> {
        const BOX: f64 = 0.0045;
        let step = BOX * 2.0;
        let step_lon = step / lat.to_radians().cos().max(0.25);
        let mut out = Vec::new();
        for a in [0.0, -1.0, 1.0] {
            for b in [0.0, -1.0, 1.0] {
                if let Some(found) = self.fetch_osm_box(lat + a * step, lon + b * step_lon, BOX).await {
                    out.extend(found.pois);
                }
            }
        }
        out
    }

    /// Places anywhere for the search box: a city the name server puts first, then the best names,
    /// those stored around the pin before the rest. `None`: nothing stored and no name server answered.
    pub async fn search_places(&self, q: &str, pin: (f64, f64)) -> Option<Vec<Value>> {
        const SHOWN: usize = 8;
        let place = |name: &str, detail: &str, lat: f64, lon: f64| {
            let km = haversine_m(pin.0, pin.1, lat, lon) / 1000.0;
            json!({ "name": name, "detail": detail, "lat": lat, "lon": lon, "distance_km": km })
        };
        if is_lat_lon_literal(q) {
            let at: Vec<f64> = q.split(',').filter_map(|v| v.trim().parse().ok()).collect();
            let valid = at[0].abs() <= 90.0 && at[1].abs() <= 180.0;
            return Some(if valid { vec![place(q, "Coordinates", at[0], at[1])] } else { Vec::new() });
        }
        let mut params = vec![("limit", SHOWN.to_string()), ("q", q.to_string())];
        if q.is_ascii() {
            params.push(("accept-language", "en".to_string()));
        }
        let (stored, online) = tokio::join!(
            self.memory().search_pois_fts(q, None, Some(pin), 20),
            self.name_search(&params, 6000)
        );
        let mut found: Vec<Value> = stored
            .unwrap_or_default()
            .iter()
            .filter(|p| name_rank(&p.name, q) < 2)
            .take(SHOWN)
            .map(|p| place(&p.name, &p.category, p.lat, p.lon))
            .collect();
        if online.is_none() && found.is_empty() {
            return None;
        }
        let online = online.unwrap_or_default();
        let city = online.first().is_some_and(|row| is_city_for(row, q)).then_some(found.len());
        for row in online {
            if let (Some(lat), Some(lon)) = (hit_f64(&row, "lat"), hit_f64(&row, "lon")) {
                let full = hit_str(&row, "display_name").unwrap_or("");
                found.push(place(&hit_name(&row, q), full, lat, lon));
            }
        }
        // Stable, so equally good names keep the order above.
        let city = city.filter(|&i| i < found.len()).map(|i| found.remove(i));
        found.sort_by_key(|p| name_rank(text(p, "name"), q));
        found.splice(0..0, city);
        let mut kept: Vec<Value> = Vec::new();
        for p in found {
            let at = |v: &Value| (v["lat"].as_f64().unwrap_or(0.0), v["lon"].as_f64().unwrap_or(0.0));
            let (a, b) = at(&p);
            let repeat = kept.iter().any(|k| {
                let (c, d) = at(k);
                text(k, "name").eq_ignore_ascii_case(text(&p, "name"))
                    && (text(k, "detail") == text(&p, "detail") && text(k, "detail").contains(',')
                        || haversine_m(a, b, c, d) < 300.0)
            });
            if !repeat {
                kept.push(p);
            }
        }
        kept.truncate(SHOWN);
        Some(kept)
    }

    /// Asks the second name server; the rows look like the first one's. `None`: no answer.
    pub(super) async fn photon_search(
        &self,
        params: &[(&str, String)],
        timeout: Duration,
    ) -> Option<Vec<Value>> {
        let get = |key: &str| params.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str());
        let q = get("q")?;
        let mut query = vec![("q", q.to_string()), ("limit", get("limit").unwrap_or("5").to_string())];
        if q.is_ascii() {
            query.push(("lang", "en".to_string())); // "Tokyo", not "東京都"
        }
        // viewbox: west,north,east,south
        let edges: Vec<f64> =
            get("viewbox").unwrap_or("").split(',').filter_map(|v| v.parse().ok()).collect();
        if let [west, north, east, south] = edges[..] {
            query.push(("bbox", format!("{west},{south},{east},{north}")));
            query.push(("lat", format!("{:.4}", (north + south) / 2.0)));
            query.push(("lon", format!("{:.4}", (west + east) / 2.0)));
        }
        let body = self.photon_get("api", &query, timeout).await?;
        let countries = get("countrycodes").map(str::to_uppercase);
        let rows = body.get("features")?.as_array()?.iter().filter_map(photon_row);
        // It guesses generously, so keep only answers that carry the name asked for.
        Some(
            rows.filter(|r| {
                let (name, full) = (text(r, "name"), text(r, "display_name"));
                // "Paris, France" is Paris; "petrol pump" is not a shop with one in its address.
                let part = q.split(',').next().unwrap_or(q);
                name_rank(name, q) < 2
                    || plausibly_named(name, q)
                    || (name_rank(name, part) < 2 && plausibly_named(full, q))
            })
            .filter(|r| {
                countries.as_ref().is_none_or(|c| c.split(',').any(|c| c == text(r, "country_code")))
            })
            .collect(),
        )
    }

    /// Address parts of a point, under the names Nominatim uses.
    pub(super) async fn photon_reverse(&self, lat: f64, lon: f64) -> Option<Value> {
        let query = [("lat", lat.to_string()), ("lon", lon.to_string())];
        let body = self.photon_get("reverse", &query, Duration::from_millis(4500)).await?;
        let row = photon_row(body.pointer("/features/0")?)?;
        let p = body.pointer("/features/0/properties")?;
        Some(json!({
            "display_name": row["display_name"],
            "address": {
                "suburb": p.get("district").or_else(|| p.get("locality")),
                "city": p.get("city"),
                "state": p.get("state"),
            },
        }))
    }

    async fn photon_get(&self, path: &str, query: &[(&str, String)], timeout: Duration) -> Option<Value> {
        let url = format!("{}/{path}", self.photon_url);
        match self.http.get(url).query(query).timeout(timeout).send().await {
            Ok(r) if r.status().is_success() => r.json().await.ok(),
            Ok(r) => {
                warn!(status = %r.status(), "second name server refused");
                None
            }
            Err(err) => {
                warn!(error = %err, "second name server failed");
                None
            }
        }
    }
}

/// South, west, north, east of the square downloaded around a pin.
pub(super) fn area_box((lat, lon): (f64, f64)) -> [f64; 4] {
    let half_lon = HALF_DEG / lat.to_radians().cos().max(0.2);
    [lat - HALF_DEG, lon - half_lon, lat + HALF_DEG, lon + half_lon]
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or("")
}

/// One Photon answer in the shape of a Nominatim one.
fn photon_row(feature: &Value) -> Option<Value> {
    let p = feature.get("properties")?;
    let at = feature.pointer("/geometry/coordinates")?.as_array()?;
    let part = |k: &str| p.get(k).and_then(Value::as_str);
    let name = part("name").or_else(|| part("street"))?;
    let mut full: Vec<&str> = vec![name];
    for k in ["street", "locality", "district", "city", "state", "country"] {
        if let Some(v) = part(k)
            && !full.contains(&v)
        {
            full.push(v);
        }
    }
    Some(json!({
        "name": name,
        "display_name": full.join(", "),
        "lat": at.get(1)?.as_f64()?,
        "lon": at.first()?.as_f64()?,
        "osm_type": match part("osm_type") { Some("W") => "way", Some("R") => "relation", _ => "node" },
        "osm_id": p.get("osm_id"),
        "category": part("osm_key"),
        "type": part("osm_value"),
        "country_code": part("countrycode").unwrap_or("").to_uppercase(),
    }))
}

/// Whether a name server's answer is the city, town or region that was typed. Its official name may
/// be longer ("Greater London"), so an exact name elsewhere must not push it down.
fn is_city_for(row: &Value, q: &str) -> bool {
    if !matches!(text(row, "category"), "place" | "boundary") {
        return false;
    }
    let kind = hit_str(row, "addresstype").unwrap_or(text(row, "type"));
    let typed = q.split(',').next().unwrap_or(q);
    match name_rank(&hit_name(row, ""), typed) {
        0 => !matches!(kind, "hamlet" | "isolated_dwelling" | "farm" | "locality" | "plot" | "house"),
        1 => matches!(kind, "city" | "town" | "municipality" | "state" | "country"),
        _ => false,
    }
}

/// The table wraps some values in quotes and doubles the quotes inside them.
fn unquoted(cell: &str) -> String {
    match cell.strip_prefix('"').and_then(|c| c.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => cell.to_string(),
    }
}

fn parse_table(body: &str) -> Vec<MapPoi> {
    body.lines()
        .skip(1)
        .filter_map(|line| {
            let cells: Vec<&str> = line.split('\t').map(str::trim).collect();
            // A line break inside a name splits its row; leave such rows out.
            let [kind, id, lat, lon, rest @ ..] = cells.as_slice() else { return None };
            if rest.len() != COLUMNS.len() {
                return None;
            }
            let mut tags = Map::new();
            for (key, value) in COLUMNS.iter().zip(rest).filter(|(_, v)| !v.is_empty()) {
                tags.insert((*key).to_string(), json!(unquoted(value)));
            }
            Some(MapPoi {
                osm_id: format!("{kind}:{id}"),
                name: shown_name(&tags)?,
                category: normalize_osm_category(&tags).unwrap_or("landmark").to_string(),
                lat: lat.parse().ok()?,
                lon: lon.parse().ok()?,
                tags,
            })
        })
        .collect()
}

/// "渋谷駅 (Shibuya Station)": the name on the map, and the English one when it differs.
pub(super) fn shown_name(tags: &Map<String, Value>) -> Option<String> {
    let tag = |k: &str| tags.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
    let name = tag("name")?;
    Some(match tag("name:en") {
        Some(en) if !name.to_lowercase().contains(&en.to_lowercase()) => format!("{name} ({en})"),
        _ => name.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_place_table() {
        let row = |cells: &[&str]| {
            let mut all = cells.to_vec();
            all.resize(4 + COLUMNS.len(), "");
            all.join("\t")
        };
        let body = [
            "@type\t@id".to_string(),
            row(&["node", "7", "35.1", "139.2", "渋谷駅", "Shibuya Station"]),
            row(&["way", "8", "9.97", "76.27", "Cochin Cycle Emporium", "", "bicycle"]),
            "broken\"\t\t".to_string(),
            row(&["node", "9", "1", "2", "\"Joe \"\"Big\"\" Pizza\""]),
        ]
        .join("\n");
        let got = parse_table(&body);
        assert_eq!(got.len(), 3);
        assert_eq!(got[2].name, "Joe \"Big\" Pizza");
        assert_eq!(got[0].name, "渋谷駅 (Shibuya Station)");
        assert_eq!((got[1].osm_id.as_str(), got[1].category.as_str()), ("way:8", "shop"));
    }

    #[test]
    fn a_city_under_its_official_name_still_counts() {
        let row = |name: &str, category: &str, kind: &str| {
            json!({ "name": name, "category": category, "type": "administrative", "addresstype": kind })
        };
        assert!(is_city_for(&row("Greater London", "boundary", "city"), "London"));
        assert!(is_city_for(&row("Paris", "boundary", "town"), "Paris, Texas"));
        assert!(!is_city_for(&row("Apollo Pharmacy", "amenity", "amenity"), "Apollo Pharmacy"));
        assert!(!is_city_for(&row("Central Village", "place", "village"), "Central"));
        // The second name server has no address type.
        assert!(is_city_for(&json!({ "name": "London", "category": "place", "type": "city" }), "London"));
    }

    #[test]
    fn second_name_server_rows_look_like_the_first() {
        let row = photon_row(&json!({
            "properties": { "osm_type": "N", "osm_id": 5, "osm_key": "shop", "osm_value": "car",
                "name": "Monarch Yamaha", "city": "Pune", "countrycode": "IN" },
            "geometry": { "coordinates": [73.85, 18.5] }
        }))
        .unwrap();
        assert_eq!(row["display_name"], "Monarch Yamaha, Pune");
        assert_eq!((row["lat"].as_f64(), row["osm_type"].as_str()), (Some(18.5), Some("node")));
    }
}
