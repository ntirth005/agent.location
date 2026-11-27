use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use location::types::OsmPoi;
use location::{MemoryStore, lat_lon_to_h3_i64};
use osmpbf::{Element, ElementReader};
use serde_json::{Map, Value};

/// Normalize OSM tag pairs into one of the everyday `location` POI/place categories.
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
            "car_repair" | "motorcycle_repair" => return Some("mechanic"),
            "hardware" => return Some("hardware"),
            "mall" | "department_store" => return Some("mall"),
            _ => {}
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
            "opening_hours" | "brand" | "phone" | "contact:phone" | "cuisine" | "place"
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

fn parse_cli() -> Result<(PathBuf, PathBuf)> {
    let mut args = std::env::args().skip(1);
    let mut pbf: Option<PathBuf> = None;
    let mut db: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pbf" => pbf = args.next().map(PathBuf::from),
            "--db" => db = args.next().map(PathBuf::from),
            "--help" | "-h" => {
                println!("Usage: osm_ingest --pbf <path/to/region.osm.pbf> --db <path/to/location.db>");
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
    let mut needed_nodes: HashSet<i64> = HashSet::new();

    // Pass 1: Collect matching named nodes/dense-nodes directly and capture matching named ways.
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
            if let Some((name, category)) = extract_name_and_category(&tags) {
                let refs: Vec<i64> = way.refs().collect();
                if !refs.is_empty() {
                    for &nid in &refs {
                        needed_nodes.insert(nid);
                    }
                    pending_ways.push(PendingWay {
                        way_id: way.id(),
                        name,
                        category,
                        raw_tags_json: compact_tags_json(tags),
                        node_refs: refs,
                    });
                }
            }
        }
        Element::Relation(_) => {}
    })?;

    // Pass 2: Resolve coordinates only for nodes referenced by matching ways, then compute centroids.
    if !pending_ways.is_empty() {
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
    }

    let store = MemoryStore::open(&db_path)?;
    let inserted = store.bulk_upsert_pois_sync(&pois)?;
    println!(
        "Ingested {inserted} POIs/places into {} in {:.2}s",
        db_path.display(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn extract_name_and_category(tags: &[(&str, &str)]) -> Option<(String, &'static str)> {
    let name = tags
        .iter()
        .find(|(k, _)| *k == "name")
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())?;
    let cat = normalize_osm_category(tags.iter().copied())?;
    Some((name.to_string(), cat))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_everyday_categories() {
        assert_eq!(
            normalize_osm_category([("shop", "supermarket")]),
            Some("supermarket")
        );
        assert_eq!(normalize_osm_category([("shop", "bakery")]), Some("bakery"));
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
        assert_eq!(normalize_osm_category([("highway", "residential")]), None);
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
