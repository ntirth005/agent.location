//! Guards for resolving user-named roads and places: local aliases, "is this really what was
//! asked for?", and whole-road exclusions for the embedded router.

use super::normalize::{distinctive_road_tokens, fuzzy_token_matches, normalize_road_name};
use crate::types::OsmRoad;

/// Names locals use that OSM does not carry, scoped to where they apply:
/// `(spoken name, OSM name, south, north, west, east)`.
const LOCAL_ALIASES: &[(&str, &str, f64, f64, f64, f64)] = &[
    ("main road", "mahatma gandhi road", 23.25, 23.45, 85.20, 85.45),
];

pub fn expand_local_alias(query: &str, near: (f64, f64)) -> String {
    let norm = normalize_road_name(query);
    LOCAL_ALIASES
        .iter()
        .find(|a| norm == a.0 && (a.2..=a.3).contains(&near.0) && (a.4..=a.5).contains(&near.1))
        .map_or_else(|| query.to_string(), |a| a.1.to_string())
}

/// Whether two spellings mean the same road here ("Main Road" / "Mahatma Gandhi Road").
pub fn same_road(a: &str, b: &str, near: (f64, f64)) -> bool {
    let canon = |q: &str| normalize_road_name(&expand_local_alias(q, near));
    canon(a) == canon(b)
}

/// Whether `label` really names what `query` asked for. Full-text fallbacks happily return any
/// entry sharing a generic word ("road"), which must not count as a match.
pub fn plausibly_named(label: &str, query: &str) -> bool {
    let wanted: Vec<String> = distinctive_road_tokens(query)
        .into_iter()
        .filter(|t| !matches!(t.as_str(), "chowk" | "more" | "junction" | "crossing" | "circle"))
        .collect();
    if wanted.is_empty() {
        return true;
    }
    let norm = normalize_road_name(label);
    let have: Vec<String> = norm.split_whitespace().map(ToString::to_string).collect();
    // The joined form covers split spellings ("Kanta Toli" / "Kantatoli").
    wanted.iter().all(|t| fuzzy_token_matches(t, &have))
        || norm.replace(' ', "").contains(&wanted.concat())
}

/// [`plausibly_named`] over everything a road can be called: name, highway ref and locality.
pub fn names_road(road: &OsmRoad, query: &str) -> bool {
    let label = [Some(road.name.as_str()), road.ref_code.as_deref(), road.locality.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    plausibly_named(&label, query)
}

/// Marker longitude of a way exclusion carried among the exclusion polygons, so it follows
/// saved plans, reroutes and loops. Only the embedded router is ever given these.
const WAY_MARKER: f64 = -999.0;

pub fn way_exclusion(way_id: &str) -> Option<Vec<[f64; 2]>> {
    let id: i64 = way_id.strip_prefix("way:").unwrap_or(way_id).parse().ok()?;
    Some(vec![[WAY_MARKER, id as f64]])
}

pub fn excluded_way_id(ring: &[[f64; 2]]) -> Option<i64> {
    match ring {
        [[lon, id]] if *lon == WAY_MARKER => Some(*id as i64),
        _ => None,
    }
}

/// Direction-free key of one road segment, on the router's ~1.1 m vertex grid.
pub fn segment_key(a: (f64, f64), b: (f64, f64)) -> [(i64, i64); 2] {
    let q = |p: (f64, f64)| ((p.0 * 1e5).round() as i64, (p.1 * 1e5).round() as i64);
    let mut key = [q(a), q(b)];
    key.sort_unstable();
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_names_do_not_count_as_matches() {
        assert!(!plausibly_named("Sweet Center", "Zzyzx Nonexistent Road"));
        assert!(!plausibly_named("Harmu Road", "Kantatoli Chowk"));
        assert!(plausibly_named("Kanta Toli Chowk", "Kantatoli Chowk"));
        assert!(plausibly_named("Kadru Road", "kadru rd"));
        assert!(!plausibly_named("Irgu Toli", "Kanta Toli"));
        assert!(!plausibly_named("Birsa Chowk", "Kantatoli Chowk"));
        assert!(!plausibly_named("Birsa Mart", "Birsa Munda Airprt"));
        assert!(plausibly_named("Birsa Munda Airport", "Birsa Munda Airprt"));
    }

    #[test]
    fn alias_applies_only_locally() {
        assert_eq!(expand_local_alias("Main Road", (23.35, 85.32)), "mahatma gandhi road");
        assert_eq!(expand_local_alias("Main Road", (19.0, 72.8)), "Main Road");
    }

    #[test]
    fn way_exclusions_round_trip() {
        let ring = way_exclusion("way:1234567890").unwrap();
        assert_eq!(excluded_way_id(&ring), Some(1_234_567_890));
        assert_eq!(excluded_way_id(&[[85.0, 23.0]]), None);
    }
}
