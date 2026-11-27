//! Integration tests for configuration parsing, H3 integer indexing, SQLite WAL + FTS5
//! storage, Private Overlay write-safety guards, watches/caches/trip logs, and EventSink
//! deduplication/withdrawal behavior.

use chrono::{NaiveTime, Utc};
use h3o::{LatLng, Resolution};
use location::memory::time_in_hours_window;
use location::types::{
    AlertEventType, AlertUrgency, GeocodeCacheEntry, MemoryMutation, MemoryOp, OsmPoi,
    SpatialAlert, TripLogEntry, WatchCommand, WatchOp, WebCacheEntry, signed_along_track_m,
};
use location::{
    AlertStatus, AppConfig, EngineError, EventBufferSink, EventSink, MemoryStore, cell_to_i64,
    deterministic_alert_id, i64_to_cell, lat_lon_to_h3_i64,
};
use serde_json::json;
use tempfile::tempdir;

/// Verifies that the default TOML template parses with expected safe offline defaults.
#[test]
fn test_config_example_parses_cleanly() {
    let cfg = AppConfig::load(Some(std::path::Path::new("config.example.toml")))
        .expect("config.example.toml must parse");
    assert_eq!(cfg.runtime.worker_threads, 2);
    assert_eq!(cfg.server.bind_addr, "0.0.0.0:8765");
    assert_eq!(cfg.feeds.traffic_provider, "noop");
    assert_eq!(cfg.enrichment.provider, "noop");
    assert_eq!(cfg.geocoding.provider, "noop");
}

/// Verifies that 64-bit H3 Res 9/10 cell indices survive SQLite signed `i64` bit-casting losslessly.
#[test]
fn test_h3_u64_i64_roundtrip_bit_exact() {
    let ll = LatLng::new(19.076012, 72.877741).unwrap();
    let r9 = ll.to_cell(Resolution::Nine);
    let r10 = ll.to_cell(Resolution::Ten);

    let r9_i64 = cell_to_i64(r9);
    let r10_i64 = cell_to_i64(r10);

    assert_eq!(i64_to_cell(r9_i64).unwrap(), r9);
    assert_eq!(i64_to_cell(r10_i64).unwrap(), r10);
}

/// Verifies SQLite WAL POI bulk ingestion, FTS5 substring/token matching, and H3 locality/landmark lookup.
#[tokio::test]
async fn test_sqlite_wal_fts5_and_locality_lookup() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("location.db");
    let store = MemoryStore::open(&db_path).unwrap();

    let (t2_r9, t2_r10) = lat_lon_to_h3_i64(19.0974, 72.8745).unwrap();
    let (andheri_r9, andheri_r10) = lat_lon_to_h3_i64(19.1197, 72.8468).unwrap();
    let (mall_r9, mall_r10) = lat_lon_to_h3_i64(19.1201, 72.8471).unwrap();

    let pois = vec![
        OsmPoi {
            osm_id: "node:1001".to_string(),
            name: "Chhatrapati Shivaji Maharaj International Airport Terminal 2".to_string(),
            category: "airport".to_string(),
            raw_tags_json: "{}".to_string(),
            lat: 19.0974,
            lon: 72.8745,
            h3_res9: t2_r9,
            h3_res10: t2_r10,
        },
        OsmPoi {
            osm_id: "node:1002".to_string(),
            name: "Andheri West".to_string(),
            category: "place".to_string(),
            raw_tags_json: "{\"place\":\"suburb\"}".to_string(),
            lat: 19.1197,
            lon: 72.8468,
            h3_res9: andheri_r9,
            h3_res10: andheri_r10,
        },
        OsmPoi {
            osm_id: "way:2001".to_string(),
            name: "Infiniti Mall".to_string(),
            category: "mall".to_string(),
            raw_tags_json: "{}".to_string(),
            lat: 19.1201,
            lon: 72.8471,
            h3_res9: mall_r9,
            h3_res10: mall_r10,
        },
    ];

    let n = store.bulk_upsert_pois(pois).await.unwrap();
    assert_eq!(n, 3);
    assert_eq!(store.count_pois().await.unwrap(), 3);

    // FTS5 substring/token match ("Terminal 2" inside long airport name)
    let matches = store
        .search_pois_fts("Terminal 2", None, Some((19.10, 72.87)), 5)
        .await
        .unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].osm_id, "node:1001");

    // Locality + nearest landmark enrichment via H3
    let (locality, landmark) = store
        .nearest_locality_and_landmark(19.1199, 72.8470)
        .await
        .unwrap();
    assert_eq!(locality.as_deref(), Some("Andheri West"));
    assert_eq!(landmark.as_deref(), Some("Infiniti Mall"));

    // Repeated upsert on existing osm_id must update FTS5 cleanly via ON CONFLICT DO UPDATE
    store
        .bulk_upsert_pois(vec![OsmPoi {
            osm_id: "way:2001".to_string(),
            name: "Infiniti Mall Renovated".to_string(),
            category: "mall".to_string(),
            raw_tags_json: "{}".to_string(),
            lat: 19.1201,
            lon: 72.8471,
            h3_res9: mall_r9,
            h3_res10: mall_r10,
        }])
        .await
        .unwrap();
    let renamed = store
        .search_pois_fts("Renovated", None, None, 5)
        .await
        .unwrap();
    assert_eq!(renamed.len(), 1);
    assert_eq!(renamed[0].osm_id, "way:2001");

    // Out-of-bounds WGS84 latitude must be rejected
    assert!(lat_lon_to_h3_i64(95.0, 72.87).is_err());
}

/// Verifies that `allow_persistent_writes = false` refuses writes, `upsert_note` infers
/// `place_alias`, and rain/time-window exclusions filter accurately.
#[tokio::test]
async fn test_write_safety_guard_and_rule_type_inference() {
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("location.db")).unwrap();

    let home_cmd = MemoryMutation {
        op: MemoryOp::UpsertNote,
        target: Some("Home".to_string()),
        rule_type: None,
        osm_id: None,
        lat: Some(19.1136),
        lon: Some(72.8697),
        polygon: None,
        note: Some("My apartment".to_string()),
        tags: vec![],
        valid_hours: None,
        weight_delta: None,
        eta_threshold_min: None,
        min_speed_kph: None,
        webhook_action: None,
    };

    // Must refuse when allow_persistent_writes == false
    let err = store
        .mutate_memory(home_cmd.clone(), false)
        .await
        .expect_err("write must be refused");
    assert!(matches!(err, EngineError::Refused(_)));
    assert!(store.list_overlay().await.unwrap().is_empty());

    // Must allow and infer rule_type == "place_alias" when lat/lon provided without osm_id
    let ok = store.mutate_memory(home_cmd, true).await.unwrap();
    assert!(ok.ok);
    let found = store.find_overlay_by_label("home").await.unwrap().unwrap();
    assert_eq!(found.rule_type, "place_alias");
    assert_eq!(found.note, "My apartment");

    // Rain-flood avoid rule + timed barricade exclusion query
    let flood_cmd = MemoryMutation {
        op: MemoryOp::AddAvoidRule,
        target: Some("Andheri Subway".to_string()),
        rule_type: None,
        osm_id: None,
        lat: Some(19.1197),
        lon: Some(72.8468),
        polygon: None,
        note: Some("Floods in heavy rain".to_string()),
        tags: vec!["waterlogged_rain".to_string()],
        valid_hours: None,
        weight_delta: Some(-100.0),
        eta_threshold_min: None,
        min_speed_kph: None,
        webhook_action: None,
    };
    store.mutate_memory(flood_cmd, true).await.unwrap();

    let noon = NaiveTime::from_hms_opt(12, 0, 0).unwrap();
    assert!(
        store
            .query_active_exclusions(vec![], false, noon)
            .await
            .unwrap()
            .is_empty()
    );
    let rain_exclusions = store
        .query_active_exclusions(vec![], true, noon)
        .await
        .unwrap();
    assert_eq!(rain_exclusions.len(), 1);
    assert_eq!(rain_exclusions[0].target_label, "Andheri Subway");

    // Overnight valid_hours window test
    assert!(time_in_hours_window(
        NaiveTime::from_hms_opt(23, 30, 0).unwrap(),
        "22:00-06:00"
    ));
    assert!(!time_in_hours_window(
        NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
        "22:00-06:00"
    ));
}

/// Verifies active corridor watch CRUD, 30-day web/geocode TTL caches, `"last_parked"` alias
/// auto-upsert, and `trip_log` history retrieval.
#[tokio::test]
async fn test_watches_caches_last_parked_and_trip_log() {
    let dir = tempdir().unwrap();
    let store = MemoryStore::open(dir.path().join("location.db")).unwrap();
    let now = Utc::now().timestamp();

    // Watches CRUD
    let res = store
        .sync_watch(WatchCommand {
            op: WatchOp::Set,
            watch_id: Some("watch:grocery".to_string()),
            owner_module: Some("grocery".to_string()),
            categories: vec!["supermarket".to_string(), "bakery".to_string()],
            max_detour_m: Some(250),
            ttl_s: Some(3600),
        })
        .await
        .unwrap();
    assert_eq!(res.watches.len(), 1);
    assert_eq!(res.watches[0].watch_id, "watch:grocery");

    // Web & Geocode caches
    store
        .put_web_cache(WebCacheEntry {
            osm_id: "node:123".to_string(),
            open_hours: Some("09:00-22:00".to_string()),
            rating: Some(4.4),
            phone: None,
            summary_json: "{}".to_string(),
            source_url: None,
            fetched_at: now,
            expires_at: now + 3600,
        })
        .await
        .unwrap();
    assert!(store.get_web_cache("node:123", now).await.unwrap().is_some());

    store
        .put_geocode_cache(GeocodeCacheEntry {
            query_norm: "14th road khar west".to_string(),
            display_name: "14th Road, Khar West, Mumbai".to_string(),
            locality: Some("Khar West".to_string()),
            lat: 19.0712,
            lon: 72.8331,
            fetched_at: now,
            expires_at: now + 3600,
        })
        .await
        .unwrap();
    assert!(
        store
            .get_geocode_cache("14th Road Khar West", now)
            .await
            .unwrap()
            .is_some()
    );

    // Auto last_parked & trip_log
    store
        .upsert_last_parked(19.1136, 72.8697, "Parked two_wheeler")
        .await
        .unwrap();
    let parked = store
        .find_overlay_by_label("last_parked")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parked.rule_type, "place_alias");

    store
        .insert_trip_log(TripLogEntry {
            trip_id: "trip-1".to_string(),
            vehicle: "two_wheeler".to_string(),
            origin_label: "Office".to_string(),
            dest_label: "Home".to_string(),
            origin_lat: 19.07,
            origin_lon: 72.87,
            dest_lat: 19.11,
            dest_lon: 72.86,
            started_at: now - 1200,
            ended_at: now,
            duration_s: 1200.0,
            distance_km: 8.4,
        })
        .await
        .unwrap();
    let history = store.query_trip_history(now - 86400, 10).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].dest_label, "Home");
}

/// Verifies deterministic UUIDv5 alert deduplication, bounded ring-buffer eviction, stale
/// alert withdrawal status, and signed along-track projection geometry.
#[tokio::test]
async fn test_event_buffer_sink_uuidv5_dedup_ring_cap_and_withdrawal() {
    let sink = EventBufferSink::new(2);
    let id1 = deterministic_alert_id("trip-1", "CORRIDOR_MATCH", "watch:grocery", "node:1");
    let id1_repeat =
        deterministic_alert_id("trip-1", "CORRIDOR_MATCH", "watch:grocery", "node:1");
    assert_eq!(id1, id1_repeat);

    let make_alert = |alert_id: String| SpatialAlert {
        alert_id,
        event: AlertEventType::CorridorMatch,
        urgency: AlertUrgency::TimelyWindow,
        requires_action: true,
        subject_id: "watch:grocery".to_string(),
        title: "Grocery Stop Ahead".to_string(),
        summary: "Reliance Fresh 600 m ahead".to_string(),
        spoken_brief: "Reliance Fresh ahead, stop?".to_string(),
        created_at: 1000,
        expires_at: 1120,
        payload: json!({}),
    };

    sink.emit_alert(make_alert(id1.clone())).await;
    sink.emit_alert(make_alert(id1.clone())).await; // duplicate suppressed
    assert_eq!(sink.list().len(), 1);

    sink.withdraw_alert(&id1, "passed_poi").await;
    assert_eq!(sink.list()[0].status, AlertStatus::Withdrawn);
    assert_eq!(
        sink.list()[0].withdraw_reason.as_deref(),
        Some("passed_poi")
    );

    // Ring buffer capacity = 2 evicts oldest when 3rd distinct alert arrives
    let id2 = deterministic_alert_id("trip-1", "CORRIDOR_MATCH", "watch:grocery", "node:2");
    let id3 = deterministic_alert_id("trip-1", "CORRIDOR_MATCH", "watch:grocery", "node:3");
    sink.emit_alert(make_alert(id2)).await;
    sink.emit_alert(make_alert(id3)).await;
    assert_eq!(sink.list().len(), 2);

    // Signed along-track geometry check (heading North = 0 deg)
    assert!(signed_along_track_m(19.0, 72.8, 0.0, 19.005, 72.8) > 500.0);
    assert!(signed_along_track_m(19.005, 72.8, 0.0, 19.0, 72.8) < -500.0);
}
