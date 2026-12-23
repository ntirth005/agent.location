use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use location::executor::normalize::normalize_road_name;
use location::types::{OsmPoi, OsmRoad, haversine_m};
use location::{MemoryStore, encode_polyline6, lat_lon_to_h3_i64};
use osmpbf::{Element, ElementReader};
use serde_json::{Map, Value};

/// Normalize OSM tag pairs into one of the everyday `location` POI/place categories.
/// Note: linear `highway=*` ways are intentionally NOT stored as POIs; they are indexed into `osm_roads`.
pub fn normalize_osm_category<'a, I>(tags: I) -> Option<&'static str>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut shop: Option<&str> = None;
    let mut amenity: Option<&str> = None;
    let mut place: Option<&str> = None;
    let mut railway: Option<&str> = None;
    let mut public_transport: Option<&str> = None;
    let mut aeroway: Option<&str> = None;
    let mut leisure: Option<&str> = None;
    let mut tourism: Option<&str> = None;
    let mut natural: Option<&str> = None;
    let mut junction: Option<&str> = None;
    let mut highway: Option<&str> = None;

    for (k, v) in tags {
        match k {
            "shop" => shop = Some(v),
            "amenity" => amenity = Some(v),
            "place" => place = Some(v),
            "railway" => railway = Some(v),
            "public_transport" => public_transport = Some(v),
            "aeroway" => aeroway = Some(v),
            "leisure" => leisure = Some(v),
            "tourism" => tourism = Some(v),
            "natural" => natural = Some(v),
            "junction" => junction = Some(v),
            "highway" => highway = Some(v),
            _ => {}
        }
    }

    if let Some(v) = aeroway
        && matches!(v, "aerodrome" | "terminal")
    {
        return Some("airport");
    }
    if let Some(v) = railway
        && matches!(v, "station" | "halt" | "subway_entrance")
    {
        return Some("transit");
    }
    if public_transport == Some("station") {
        return Some("transit");
    }
    if let Some(v) = shop {
        match v {
            "supermarket" | "convenience" | "grocery" => return Some("supermarket"),
            "bakery" => return Some("bakery"),
            "florist" => return Some("florist"),
            "chemist" | "medical_supply" => return Some("pharmacy"),
            "car_repair" | "motorcycle_repair" => return Some("mechanic"),
            "hardware" => return Some("hardware"),
            "mall" | "department_store" => return Some("mall"),
            "vacant" | "no" => {}
            // Kept as "shop"; the exact type stays searchable in the tags.
            _ => return Some("shop"),
        }
    }
    if let Some(v) = amenity {
        match v {
            "pharmacy" => return Some("pharmacy"),
            "fuel" => return Some("fuel"),
            "charging_station" => return Some("ev_charge"),
            "hospital" | "clinic" | "dentist" => return Some("hospital"),
            "cafe" | "restaurant" | "fast_food" => return Some("food"),
            "atm" | "bank" => return Some("atm"),
            "bus_station" => return Some("transit"),
            "parking" => return Some("parking"),
            "cinema" | "theatre" => return Some("cinema"),
            "school" | "college" | "university" => return Some("education"),
            "police" | "post_office" => return Some("civic"),
            "toilets" => return Some("toilets"),
            "place_of_worship" | "marketplace" => return Some("landmark"),
            "doctors" => return Some("hospital"),
            _ => {}
        }
    }
    if let Some(v) = leisure {
        match v {
            "park" | "garden" => return Some("park"),
            "fitness_centre" | "sports_centre" => return Some("gym"),
            _ => {}
        }
    }
    if let Some(v) = tourism {
        match v {
            "hotel" | "guest_house" => return Some("hotel"),
            "attraction" | "monument" | "viewpoint" => return Some("landmark"),
            _ => {}
        }
    }
    if natural == Some("beach") {
        return Some("landmark");
    }
    if junction.is_some()
        || matches!(
            highway,
            Some("mini_roundabout" | "turning_circle" | "motorway_junction")
        )
    {
        return Some("landmark");
    }
    if let Some(v) = place
        && matches!(
            v,
            "suburb" | "neighbourhood" | "quarter" | "locality" | "town" | "city"
        )
    {
        return Some("place");
    }
    None
}

/// Extract compact JSON metadata subset (opening_hours, brand, phone, cuisine, place).
pub fn compact_tags_json<'a, I>(tags: I) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut map = Map::new();
    for (k, v) in tags {
        if matches!(
            k,
            "opening_hours" | "brand" | "phone" | "contact:phone" | "cuisine" | "place" | "shop"
                | "amenity" | "alt_name" | "name:en" | "name:hi" | "operator" | "addr:street"
        ) {
            let key = if k == "contact:phone" { "phone" } else { k };
            map.entry(key.to_string())
                .or_insert_with(|| Value::String(v.to_string()));
        }
    }
    Value::Object(map).to_string()
}

struct PendingWay {
    way_id: i64,
    name: String,
    category: &'static str,
    raw_tags_json: String,
    node_refs: Vec<i64>,
}

struct PendingRoadWay {
    way_id: i64,
    name: String,
    ref_code: Option<String>,
    highway_class: String,
    locality: Option<String>,
    oneway: i8,
    bridge: bool,
    surface: Option<String>,
    lit: Option<bool>,
    node_refs: Vec<i64>,
}

/// Extract metadata for drivable `highway=*` ways. Unnamed ones are kept under a synthetic
/// "Unnamed <class>" label so the routing graph stays connected; tracks/service/footway ways are
/// skipped to keep `location.db` compact.
pub fn extract_road_meta(tags: &[(&str, &str)]) -> Option<RoadMeta> {
    let mut highway: Option<&str> = None;
    let mut name: Option<&str> = None;
    let mut alt_name: Option<&str> = None;
    let mut ref_code: Option<&str> = None;
    let mut locality: Option<&str> = None;
    let mut oneway: i8 = 0;
    let mut bridge = false;
    let mut surface: Option<&str> = None;
    let mut lit: Option<bool> = None;

    for &(k, v) in tags {
        match k {
            "highway" => highway = Some(v),
            "name" => name = Some(v.trim()).filter(|s| !s.is_empty()),
            "alt_name" | "official_name" | "short_name" => {
                if alt_name.is_none() {
                    alt_name = Some(v.trim()).filter(|s| !s.is_empty());
                }
            }
            "ref" => ref_code = Some(v.trim()).filter(|s| !s.is_empty()),
            "addr:suburb" | "addr:neighbourhood" | "addr:city" => {
                if locality.is_none() {
                    locality = Some(v.trim()).filter(|s| !s.is_empty());
                }
            }
            "oneway" => {
                oneway = match v {
                    "yes" | "1" | "true" => 1,
                    "-1" | "reverse" => -1,
                    _ => 0,
                };
            }
            "bridge" => {
                bridge = !matches!(v, "no" | "false" | "0" | "");
            }
            "surface" => surface = Some(v.trim()).filter(|s| !s.is_empty()),
            "lit" => {
                lit = match v {
                    "yes" | "24/7" | "automatic" => Some(true),
                    "no" => Some(false),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    let hw = highway?;
    if !matches!(
        hw,
        "motorway"
            | "motorway_link"
            | "trunk"
            | "trunk_link"
            | "primary"
            | "primary_link"
            | "secondary"
            | "secondary_link"
            | "tertiary"
            | "tertiary_link"
            | "unclassified"
            | "residential"
            | "living_street"
            | "road"
    ) {
        return None;
    }

    let display_name = name.or(alt_name).or(ref_code).map_or_else(
        || format!("Unnamed {}", hw.replace('_', " ")),
        ToString::to_string,
    );
    Some(RoadMeta {
        name: display_name,
        ref_code: ref_code.map(ToString::to_string),
        highway_class: hw.to_string(),
        locality: locality.map(ToString::to_string),
        oneway,
        bridge,
        surface: surface.map(ToString::to_string),
        lit,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoadMeta {
    pub name: String,
    pub ref_code: Option<String>,
    pub highway_class: String,
    pub locality: Option<String>,
    pub oneway: i8,
    pub bridge: bool,
    pub surface: Option<String>,
    pub lit: Option<bool>,
}

fn parse_cli() -> Result<(PathBuf, PathBuf)> {
    let mut args = std::env::args().skip(1);
    let mut pbf: Option<PathBuf> = None;
    let mut db: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pbf" => pbf = args.next().map(PathBuf::from),
            "--db" => db = args.next().map(PathBuf::from),
            "--help" | "-h" => {
                println!(
                    "Usage: osm_ingest --pbf <path/to/region.osm.pbf> --db <path/to/location.db>"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument: {other}"),
        }
    }

    let pbf_path = pbf.ok_or_else(|| anyhow::anyhow!("missing required --pbf <path>"))?;
    let db_path = db.unwrap_or_else(|| PathBuf::from("./data/location.db"));
    Ok((pbf_path, db_path))
}

fn main() -> Result<()> {
    let (pbf_path, db_path) = parse_cli()?;
    let started = Instant::now();

    let mut pois: Vec<OsmPoi> = Vec::new();
    let mut pending_ways: Vec<PendingWay> = Vec::new();
    let mut pending_roads: Vec<PendingRoadWay> = Vec::new();
    let mut needed_nodes: HashSet<i64> = HashSet::new();

    // Pass 1: Collect matching named nodes/dense-nodes, matching POI ways, and drivable highway ways.
    let reader1 = ElementReader::from_path(&pbf_path)
        .with_context(|| format!("failed to open PBF {}", pbf_path.display()))?;
    reader1.for_each(|element| match element {
        Element::Node(node) => {
            let tags: Vec<(&str, &str)> = node.tags().collect();
            if let Some((name, category)) = extract_name_and_category(&tags)
                && let Ok((h3_res9, h3_res10)) = lat_lon_to_h3_i64(node.lat(), node.lon())
            {
                pois.push(OsmPoi {
                    osm_id: format!("node:{}", node.id()),
                    name,
                    category: category.to_string(),
                    raw_tags_json: compact_tags_json(tags),
                    lat: node.lat(),
                    lon: node.lon(),
                    h3_res9,
                    h3_res10,
                });
            }
        }
        Element::DenseNode(node) => {
            let tags: Vec<(&str, &str)> = node.tags().collect();
            if let Some((name, category)) = extract_name_and_category(&tags)
                && let Ok((h3_res9, h3_res10)) = lat_lon_to_h3_i64(node.lat(), node.lon())
            {
                pois.push(OsmPoi {
                    osm_id: format!("node:{}", node.id()),
                    name,
                    category: category.to_string(),
                    raw_tags_json: compact_tags_json(tags),
                    lat: node.lat(),
                    lon: node.lon(),
                    h3_res9,
                    h3_res10,
                });
            }
        }
        Element::Way(way) => {
            let tags: Vec<(&str, &str)> = way.tags().collect();
            let refs: Vec<i64> = way.refs().collect();
            if refs.is_empty() {
                return;
            }
            if let Some((name, category)) = extract_name_and_category(&tags) {
                for &nid in &refs {
                    needed_nodes.insert(nid);
                }
                pending_ways.push(PendingWay {
                    way_id: way.id(),
                    name,
                    category,
                    raw_tags_json: compact_tags_json(tags.iter().copied()),
                    node_refs: refs.clone(),
                });
            }
            if let Some(meta) = extract_road_meta(&tags)
                && refs.len() >= 2
            {
                for &nid in &refs {
                    needed_nodes.insert(nid);
                }
                pending_roads.push(PendingRoadWay {
                    way_id: way.id(),
                    name: meta.name,
                    ref_code: meta.ref_code,
                    highway_class: meta.highway_class,
                    locality: meta.locality,
                    oneway: meta.oneway,
                    bridge: meta.bridge,
                    surface: meta.surface,
                    lit: meta.lit,
                    node_refs: refs,
                });
            }
        }
        Element::Relation(_) => {}
    })?;

    // Pass 2: Resolve coordinates for referenced nodes and materialize POI centroids + road polylines.
    let mut roads: Vec<OsmRoad> = Vec::with_capacity(pending_roads.len());
    if !pending_ways.is_empty() || !pending_roads.is_empty() {
        let mut node_coords: HashMap<i64, (f64, f64)> = HashMap::with_capacity(needed_nodes.len());
        let reader2 = ElementReader::from_path(&pbf_path)
            .with_context(|| format!("failed to reopen PBF {}", pbf_path.display()))?;
        reader2.for_each(|element| match element {
            Element::Node(node) if needed_nodes.contains(&node.id()) => {
                node_coords.insert(node.id(), (node.lat(), node.lon()));
            }
            Element::DenseNode(node) if needed_nodes.contains(&node.id()) => {
                node_coords.insert(node.id(), (node.lat(), node.lon()));
            }
            _ => {}
        })?;

        for mut way in pending_ways {
            if way.node_refs.len() > 1 && way.node_refs.first() == way.node_refs.last() {
                way.node_refs.pop();
            }
            let mut sum_lat = 0.0;
            let mut sum_lon = 0.0;
            let mut count = 0usize;
            for nid in way.node_refs {
                if let Some(&(lat, lon)) = node_coords.get(&nid) {
                    sum_lat += lat;
                    sum_lon += lon;
                    count += 1;
                }
            }
            if count > 0 {
                let lat = sum_lat / count as f64;
                let lon = sum_lon / count as f64;
                if let Ok((h3_res9, h3_res10)) = lat_lon_to_h3_i64(lat, lon) {
                    pois.push(OsmPoi {
                        osm_id: format!("way:{}", way.way_id),
                        name: way.name,
                        category: way.category.to_string(),
                        raw_tags_json: way.raw_tags_json,
                        lat,
                        lon,
                        h3_res9,
                        h3_res10,
                    });
                }
            }
        }

        for rway in pending_roads {
            let pts: Vec<(f64, f64)> = rway
                .node_refs
                .iter()
                .filter_map(|nid| node_coords.get(nid).copied())
                .collect();
            if pts.len() < 2 {
                continue;
            }
            let mut min_lat = f64::INFINITY;
            let mut max_lat = f64::NEG_INFINITY;
            let mut min_lon = f64::INFINITY;
            let mut max_lon = f64::NEG_INFINITY;
            for &(lat, lon) in &pts {
                min_lat = min_lat.min(lat);
                max_lat = max_lat.max(lat);
                min_lon = min_lon.min(lon);
                max_lon = max_lon.max(lon);
            }
            let length_m: f64 = pts
                .windows(2)
                .map(|w| haversine_m(w[0].0, w[0].1, w[1].0, w[1].1))
                .sum();
            let mid_pt = pts[pts.len() / 2];
            let Ok((h3_res9_mid, _)) = lat_lon_to_h3_i64(mid_pt.0, mid_pt.1) else {
                continue;
            };
            let Ok(polyline6) = encode_polyline6(&pts) else {
                continue;
            };
            let name_norm = normalize_road_name(&rway.name);
            roads.push(OsmRoad {
                way_id: format!("way:{}", rway.way_id),
                name: rway.name,
                name_norm,
                ref_code: rway.ref_code,
                highway_class: rway.highway_class,
                locality: rway.locality,
                oneway: rway.oneway,
                bridge: rway.bridge,
                surface: rway.surface,
                lit: rway.lit,
                min_lat,
                max_lat,
                min_lon,
                max_lon,
                centroid_lat: mid_pt.0,
                centroid_lon: mid_pt.1,
                length_m,
                polyline6,
                h3_res9_mid,
            });
        }
    }

    let store = MemoryStore::open(&db_path)?;
    let inserted_pois = store.bulk_upsert_pois_sync(&pois)?;
    let inserted_roads = store.bulk_upsert_roads_sync(&roads)?;
    drop(store);
    // Fold the WAL back in so the `.db` file alone is complete (it is what gets shipped/copied).
    rusqlite::Connection::open(&db_path)?
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    println!(
        "Ingested {inserted_pois} POIs/places and {inserted_roads} roads into {} in {:.2}s",
        db_path.display(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn extract_name_and_category(tags: &[(&str, &str)]) -> Option<(String, &'static str)> {
    let tag = |key: &str| {
        tags.iter().find(|(k, _)| *k == key).map(|(_, v)| v.trim()).filter(|v| !v.is_empty())
    };
    let cat = normalize_osm_category(tags.iter().copied())?;
    if let Some(name) = ["name", "name:en", "brand", "operator"].into_iter().find_map(tag) {
        return Some((name.to_string(), cat));
    }
    // Useful even without a name: an unnamed pharmacy still sells medicine.
    let label = match cat {
        "pharmacy" => "Unnamed pharmacy",
        "fuel" => "Unnamed fuel station",
        "ev_charge" => "Unnamed EV charger",
        "atm" => "Unnamed ATM or bank",
        "hospital" => "Unnamed clinic or hospital",
        "supermarket" => "Unnamed grocery shop",
        "florist" => "Unnamed flower shop",
        "bakery" => "Unnamed bakery",
        "mechanic" => "Unnamed repair shop",
        "parking" => "Unnamed parking",
        "toilets" => "Unnamed toilets",
        _ => return None,
    };
    Some((label.to_string(), cat))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unnamed_useful_places_are_kept() {
        let label = |tags: &[(&str, &str)]| extract_name_and_category(tags);
        assert_eq!(
            label(&[("amenity", "pharmacy")]),
            Some(("Unnamed pharmacy".to_string(), "pharmacy"))
        );
        assert_eq!(
            label(&[("shop", "clothes"), ("name", "Style")]),
            Some(("Style".to_string(), "shop"))
        );
        assert_eq!(label(&[("shop", "clothes")]), None);
    }

    #[test]
    fn test_normalize_everyday_categories() {
        assert_eq!(
            normalize_osm_category([("shop", "supermarket")]),
            Some("supermarket")
        );
        assert_eq!(normalize_osm_category([("shop", "bakery")]), Some("bakery"));
        assert_eq!(
            normalize_osm_category([("shop", "florist")]),
            Some("florist")
        );
        assert_eq!(
            normalize_osm_category([("shop", "chemist")]),
            Some("pharmacy")
        );
        assert_eq!(
            normalize_osm_category([("amenity", "pharmacy")]),
            Some("pharmacy")
        );
        assert_eq!(normalize_osm_category([("amenity", "fuel")]), Some("fuel"));
        assert_eq!(
            normalize_osm_category([("amenity", "charging_station")]),
            Some("ev_charge")
        );
        assert_eq!(
            normalize_osm_category([("shop", "motorcycle_repair")]),
            Some("mechanic")
        );
        assert_eq!(
            normalize_osm_category([("amenity", "dentist")]),
            Some("hospital")
        );
        assert_eq!(normalize_osm_category([("amenity", "cafe")]), Some("food"));
        assert_eq!(normalize_osm_category([("amenity", "atm")]), Some("atm"));
        assert_eq!(
            normalize_osm_category([("shop", "hardware")]),
            Some("hardware")
        );
        assert_eq!(normalize_osm_category([("place", "suburb")]), Some("place"));
        assert_eq!(
            normalize_osm_category([("railway", "station")]),
            Some("transit")
        );
        assert_eq!(
            normalize_osm_category([("aeroway", "terminal")]),
            Some("airport")
        );
        assert_eq!(normalize_osm_category([("shop", "mall")]), Some("mall"));
        assert_eq!(normalize_osm_category([("leisure", "park")]), Some("park"));
        assert_eq!(
            normalize_osm_category([("amenity", "parking")]),
            Some("parking")
        );
        assert_eq!(
            normalize_osm_category([("amenity", "cinema")]),
            Some("cinema")
        );
        assert_eq!(
            normalize_osm_category([("leisure", "fitness_centre")]),
            Some("gym")
        );
        assert_eq!(
            normalize_osm_category([("tourism", "hotel")]),
            Some("hotel")
        );
        assert_eq!(
            normalize_osm_category([("amenity", "university")]),
            Some("education")
        );
        assert_eq!(
            normalize_osm_category([("amenity", "police")]),
            Some("civic")
        );
        assert_eq!(
            normalize_osm_category([("natural", "beach")]),
            Some("landmark")
        );
        assert_eq!(
            normalize_osm_category([("junction", "roundabout")]),
            Some("landmark")
        );
        assert_eq!(normalize_osm_category([("highway", "residential")]), None);
    }

    #[test]
    fn test_extract_road_meta() {
        let meta = extract_road_meta(&[
            ("highway", "primary"),
            ("name", "Ranchi Ring Road"),
            ("ref", "NH-33"),
            ("bridge", "yes"),
            ("lit", "yes"),
        ])
        .expect("named primary road should extract");
        assert_eq!(meta.name, "Ranchi Ring Road");
        assert_eq!(meta.ref_code.as_deref(), Some("NH-33"));
        assert!(meta.bridge);
        assert_eq!(meta.lit, Some(true));

        // Unnamed drivable ways are kept for graph connectivity; service ways are skipped.
        let unnamed = extract_road_meta(&[("highway", "residential")]).unwrap();
        assert_eq!(unnamed.name, "Unnamed residential");
        assert!(
            extract_road_meta(&[("highway", "service"), ("name", "Driveway")]).is_none()
        );
    }

    #[test]
    fn test_compact_tags_subset() {
        let json = compact_tags_json([
            ("name", "Apollo Pharmacy"),
            ("opening_hours", "08:00-23:00"),
            ("contact:phone", "+91-22-12345678"),
            ("wheelchair", "yes"),
        ]);
        let v: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["opening_hours"], "08:00-23:00");
        assert_eq!(v["phone"], "+91-22-12345678");
        assert!(v.get("wheelchair").is_none());
    }
}
