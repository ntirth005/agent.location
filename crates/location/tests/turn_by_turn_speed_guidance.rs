//! Integration tests for speed-adaptive turn-by-turn navigation, physics-based braking &
//! deceleration advisories, wet-road safety margins, back-to-back turn lookahead,
//! AmbientContext HUD telemetry, and automatic withdrawal of passed turn cues.

use std::sync::Arc;

use axum::routing::{get, post};
use axum::{Json, Router};
use location::feeds::{
    AnyGeocoderProvider, AnyTrafficProvider, AnyWeatherAqiProvider, AnyWebEnricher,
    CachedGeocoderService, CachedTrafficService, CachedWeatherAqiService, LazyWebEnrichmentService,
    NoopGeocoder, NoopTrafficProvider, NoopWeatherAqiProvider, OfflineWebEnricher,
};
use location::types::{
    AlertEventType, AlertUrgency, CueStage, IntentAction, SpatialIntent, TelemetryFix,
    TurnDirection, VehicleProfile,
};
use location::{
    AlertStatus, AppConfig, EventBufferSink, LocationEngine, MemoryStore, compute_braking_envelope,
    encode_polyline6,
};
use serde_json::json;
use tempfile::tempdir;
use tokio::net::TcpListener;

/// Polyline:
/// - Indices 0..=4: Heading north along SV Road (~444 m, ~111 m per step)
/// - Index 4 (19.0540, 72.8350): Turn LEFT onto Linking Road (heading west)
/// - Indices 4..=6: Heading west (~180 m, ~90 m per step)
/// - Index 6 (19.0540, 72.8333): Turn RIGHT onto Turner Road (heading north)
/// - Indices 6..=8: Heading north (~222 m) to Bandra West arrival at Index 8 (19.0560, 72.8333)
fn sample_turn_polyline() -> Vec<(f64, f64)> {
    vec![
        (19.0500, 72.8350), // 0: start
        (19.0510, 72.8350), // 1: +111 m
        (19.0520, 72.8350), // 2: +222 m
        (19.0530, 72.8350), // 3: +333 m
        (19.0540, 72.8350), // 4: +444 m -> LEFT onto Linking Road
        (19.0540, 72.83415), // 5: +90 m west
        (19.0540, 72.8333), // 6: +180 m west -> RIGHT onto Turner Road
        (19.0550, 72.8333), // 7: +111 m north
        (19.0560, 72.8333), // 8: +222 m north -> Arrive Bandra West
    ]
}

async fn spawn_turn_mock_valhalla(sharp_left: bool) -> String {
    let app = Router::new()
        .route("/status", get(|| async { Json(json!({ "version": "3.5.0" })) }))
        .route(
            "/route",
            post(move || async move {
                let pts = sample_turn_polyline();
                let shape = encode_polyline6(&pts).unwrap();
                let left_type = if sharp_left { 14 } else { 15 }; // 14 = SharpLeft, 15 = Left
                let left_instr = if sharp_left {
                    "Make a sharp left onto Linking Road"
                } else {
                    "Turn left onto Linking Road"
                };

                Json(json!({
                    "trip": {
                        "summary": { "time": 120.0, "length": 0.85 },
                        "legs": [{
                            "shape": shape,
                            "maneuvers": [
                                {
                                    "type": 1,
                                    "instruction": "Head north on SV Road",
                                    "street_names": ["SV Road"],
                                    "begin_shape_index": 0,
                                    "end_shape_index": 4,
                                    "length": 0.444,
                                    "time": 45.0
                                },
                                {
                                    "type": left_type,
                                    "instruction": left_instr,
                                    "street_names": ["Linking Road"],
                                    "begin_shape_index": 4,
                                    "end_shape_index": 6,
                                    "length": 0.180,
                                    "time": 30.0
                                },
                                {
                                    "type": 10,
                                    "instruction": "Turn right onto Turner Road",
                                    "street_names": ["Turner Road"],
                                    "begin_shape_index": 6,
                                    "end_shape_index": 8,
                                    "length": 0.222,
                                    "time": 45.0
                                },
                                {
                                    "type": 4,
                                    "instruction": "Arrive at Bandra West",
                                    "begin_shape_index": 8,
                                    "end_shape_index": 8,
                                    "length": 0.0,
                                    "time": 0.0
                                }
                            ]
                        }]
                    }
                }))
            }),
        )
        .route(
            "/trace_attributes",
            post(|| async {
                Json(json!({
                    "edges": [{
                        "way_id": 884422_u64,
                        "names": ["SV Road"],
                        "speed": 50.0
                    }]
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn build_offline_engine(
    valhalla_url: String,
    db_path: std::path::PathBuf,
) -> (LocationEngine<EventBufferSink>, Arc<EventBufferSink>) {
    let mut cfg = AppConfig::default();
    cfg.runtime.valhalla_url = valhalla_url;
    cfg.runtime.db_path = db_path.to_string_lossy().to_string();
    cfg.feeds.weather_aqi_enabled = false;
    let store = MemoryStore::open(&db_path).unwrap();
    let sink = Arc::new(EventBufferSink::new(100));

    let engine = LocationEngine::new_with_feeds(
        cfg,
        store,
        Arc::clone(&sink),
        Arc::new(CachedTrafficService::new(
            AnyTrafficProvider::Noop(NoopTrafficProvider),
            120,
        )),
        Arc::new(CachedWeatherAqiService::new(
            AnyWeatherAqiProvider::Noop(NoopWeatherAqiProvider),
            10.0,
        )),
        Arc::new(LazyWebEnrichmentService::new(
            AnyWebEnricher::Offline(OfflineWebEnricher),
            7,
            2500,
        )),
        Arc::new(CachedGeocoderService::new(
            AnyGeocoderProvider::Noop(NoopGeocoder),
            30,
            2000,
        )),
    );
    (engine, sink)
}

#[test]
fn test_braking_envelope_scales_with_speed_turn_sharpness_and_rain() {
    let left_target = TurnDirection::Left.safe_turn_speed_kph(VehicleProfile::TwoWheeler);
    let sharp_target = TurnDirection::SharpLeft.safe_turn_speed_kph(VehicleProfile::TwoWheeler);
    let slight_target = TurnDirection::SlightLeft.safe_turn_speed_kph(VehicleProfile::TwoWheeler);
    assert_eq!(left_target, Some(20.0));
    assert_eq!(sharp_target, Some(15.0));
    assert_eq!(slight_target, Some(35.0));

    // Higher approach speed requires significantly longer braking & slow-down lead distance.
    let fast_dry = compute_braking_envelope(18.0, left_target, 150.0, false, VehicleProfile::TwoWheeler);
    let slow_dry = compute_braking_envelope(9.0, left_target, 150.0, false, VehicleProfile::TwoWheeler);
    assert!(fast_dry.should_slow_down);
    assert!(fast_dry.braking_distance_m > slow_dry.braking_distance_m * 3.0);
    assert!(fast_dry.slow_down_lead_m > slow_dry.slow_down_lead_m);

    // Wet road (rain hazard) extends braking & slow-down lead distance vs dry road.
    let fast_wet = compute_braking_envelope(18.0, left_target, 150.0, true, VehicleProfile::TwoWheeler);
    assert!(fast_wet.braking_distance_m > fast_dry.braking_distance_m * 1.3);
    assert!(fast_wet.slow_down_lead_m > fast_dry.slow_down_lead_m);

    // Calm 18 km/h (5 m/s) approach toward a 20 km/h left turn does NOT nag to slow down.
    let calm = compute_braking_envelope(5.0, left_target, 60.0, false, VehicleProfile::TwoWheeler);
    assert!(!calm.should_slow_down);

    // Walking never triggers motorized deceleration advisories.
    let walk = compute_braking_envelope(1.5, TurnDirection::Left.safe_turn_speed_kph(VehicleProfile::Walk), 20.0, false, VehicleProfile::Walk);
    assert!(!walk.should_slow_down);
    assert!(walk.prepare_lead_m <= 120.0);
}

#[tokio::test]
async fn test_speed_adaptive_left_turn_slow_down_turn_now_and_passed_withdrawal() {
    let dir = tempdir().unwrap();
    let valhalla_url = spawn_turn_mock_valhalla(false).await;
    let (engine, sink) = build_offline_engine(valhalla_url, dir.path().join("tbt.db"));

    // Start guided two-wheeler navigation.
    let route_res = engine
        .execute(SpatialIntent {
            action: IntentAction::Route,
            vehicle: Some(VehicleProfile::TwoWheeler),
            origin: Some("19.0500,72.8350".to_string()),
            destination: Some("19.0560,72.8333".to_string()),
            start_guidance: true,
            stops: vec![],
            via_roads: vec![],
            via_areas: vec![],
            avoid_places: vec![],
            route_prefs: vec![],
            target_distance_km: None,
            category: None,
            query: None,
            radius_m: None,
            limit: None,
            depart_at: None,
            arrive_by: None,
            history_days: None,
            avoid_tags: vec![],
            max_detour_min: None,
            time_budget_min: None,
            aqi_aware: false,
            allow_web_lookup: false,
        })
        .await
        .unwrap();

    assert_eq!(route_res.maneuvers.len(), 4);
    assert_eq!(route_res.maneuvers[1].direction, TurnDirection::Left);
    assert_eq!(route_res.maneuvers[1].recommended_turn_speed_kph, Some(20.0));

    let t0: i64 = 1_795_800_000_000;

    // 1. ~333 m before left turn, riding fast at 17.5 m/s (63 km/h) -> emits Prepare cue.
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "bike-1".to_string(),
                ts_unix_ms: t0,
                lat: 19.0510,
                lon: 72.8350,
                accuracy_m: 5.0,
                speed_mps: 17.5,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::TwoWheeler),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;

    let cues_1: Vec<_> = sink
        .list()
        .into_iter()
        .filter(|b| b.alert.event == AlertEventType::NavigationCue)
        .collect();
    assert_eq!(cues_1.len(), 1, "expected Prepare cue at ~333 m");
    assert_eq!(cues_1[0].alert.payload["stage"], "prepare");
    assert_eq!(cues_1[0].alert.payload["then_direction"], "right");

    // 2. ~145 m before left turn, still riding at 17.5 m/s (63 km/h) -> emits SlowDown deceleration cue!
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "bike-1".to_string(),
                ts_unix_ms: t0 + 11_000,
                lat: 19.0527,
                lon: 72.8350,
                accuracy_m: 5.0,
                speed_mps: 17.5,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::TwoWheeler),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;

    let cues_2: Vec<_> = sink
        .list()
        .into_iter()
        .filter(|b| b.alert.event == AlertEventType::NavigationCue)
        .collect();
    assert!(
        cues_2.iter().any(|b| b.alert.payload["stage"] == "slow_down"),
        "expected speed-adaptive slow_down cue at 63 km/h ~145 m before left turn, got {:?}",
        cues_2.iter().map(|b| &b.alert.summary).collect::<Vec<_>>()
    );
    let slow_cue = cues_2
        .iter()
        .find(|b| b.alert.payload["stage"] == "slow_down")
        .unwrap();
    assert_eq!(slow_cue.alert.payload["should_slow_down"], true);
    assert_eq!(slow_cue.alert.payload["recommended_speed_kph"], 20.0);
    assert!(slow_cue.alert.spoken_brief.to_lowercase().contains("slow down"));

    // Verify AmbientContext HUD snapshot reflects live turn + slow-down advisory + next-turn lookahead.
    let snap = engine.ambient_snapshot_at(t0 + 11_000).await;
    let next_turn = snap.next_turn.expect("AmbientContext must expose upcoming turn");
    assert_eq!(next_turn.direction, TurnDirection::Left);
    assert_eq!(next_turn.stage, CueStage::SlowDown);
    assert!(next_turn.should_slow_down);
    assert!(next_turn.deceleration_advisory.is_some());
    assert_eq!(next_turn.then_direction, Some(TurnDirection::Right));

    // 3. Rider decelerates smoothly to 5.0 m/s (18 km/h) at ~22 m before junction -> calm TurnNow cue.
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "bike-1".to_string(),
                ts_unix_ms: t0 + 25_000,
                lat: 19.0538,
                lon: 72.8350,
                accuracy_m: 5.0,
                speed_mps: 5.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::TwoWheeler),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;

    let cues_3: Vec<_> = sink
        .list()
        .into_iter()
        .filter(|b| b.alert.event == AlertEventType::NavigationCue)
        .collect();
    let turn_now = cues_3
        .iter()
        .find(|b| b.alert.payload["stage"] == "turn_now")
        .expect("expected TurnNow cue at ~22 m");
    assert_eq!(turn_now.alert.payload["should_slow_down"], false);
    assert_eq!(turn_now.alert.urgency, AlertUrgency::TimelyWindow);
    assert!(turn_now.alert.spoken_brief.to_lowercase().contains("turn left now"));

    // 4. Rider completes the left turn onto Linking Road (~45 m west of junction) ->
    //    earlier left-turn cues must auto-withdraw ("passed_turn") and next_turn advances to Right!
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "bike-1".to_string(),
                ts_unix_ms: t0 + 35_000,
                lat: 19.0540,
                lon: 72.83455,
                accuracy_m: 5.0,
                speed_mps: 6.0,
                heading_deg: 270.0,
                vehicle_hint: Some(VehicleProfile::TwoWheeler),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;

    let all_after_turn = sink.list();
    let left_turn_cues: Vec<_> = all_after_turn
        .iter()
        .filter(|b| {
            b.alert.event == AlertEventType::NavigationCue
                && b.alert.payload["maneuver_index"] == 1
        })
        .collect();
    assert!(!left_turn_cues.is_empty());
    assert!(
        left_turn_cues
            .iter()
            .all(|b| b.status == AlertStatus::Withdrawn
                && b.withdraw_reason.as_deref() == Some("passed_turn")),
        "passed left-turn cues must auto-withdraw with passed_turn"
    );

    let snap_after = engine.ambient_snapshot_at(t0 + 35_000).await;
    let next_after = snap_after.next_turn.expect("must advance to next maneuver");
    assert_eq!(
        next_after.direction,
        TurnDirection::Right,
        "after completing left turn, upcoming turn must advance to Right onto Turner Road"
    );
}

#[tokio::test]
async fn test_wet_road_rain_prompts_earlier_deceleration_and_escalates_critical_when_too_fast() {
    let dir = tempdir().unwrap();
    let valhalla_url = spawn_turn_mock_valhalla(true).await; // SharpLeft (15 km/h target)
    let (engine, sink) = build_offline_engine(valhalla_url, dir.path().join("wet_tbt.db"));

    engine.set_rain_hazard(true);
    engine
        .execute(SpatialIntent {
            action: IntentAction::Route,
            vehicle: Some(VehicleProfile::TwoWheeler),
            origin: Some("19.0500,72.8350".to_string()),
            destination: Some("19.0560,72.8333".to_string()),
            start_guidance: true,
            stops: vec![],
            via_roads: vec![],
            via_areas: vec![],
            avoid_places: vec![],
            route_prefs: vec![],
            target_distance_km: None,
            category: None,
            query: None,
            radius_m: None,
            limit: None,
            depart_at: None,
            arrive_by: None,
            history_days: None,
            avoid_tags: vec![],
            max_detour_min: None,
            time_budget_min: None,
            aqi_aware: false,
            allow_web_lookup: false,
        })
        .await
        .unwrap();

    let t0: i64 = 1_795_810_000_000;
    // Approaching a sharp left turn on a WET road at 65 km/h (~18.0 m/s) with only ~120 m left ->
    // tight wet braking margin (~118 m braking + 36 m reaction) -> escalates to CriticalInterrupt!
    assert!(
        engine
            .ingest_telemetry(TelemetryFix {
                device_id: "bike-1".to_string(),
                ts_unix_ms: t0,
                lat: 19.0529,
                lon: 72.8350,
                accuracy_m: 5.0,
                speed_mps: 18.0,
                heading_deg: 0.0,
                vehicle_hint: Some(VehicleProfile::TwoWheeler),
                imu: None,
            })
            .await
            .unwrap()
    );
    engine.flush_radar().await;

    let slow_cue = sink
        .list()
        .into_iter()
        .find(|b| {
            b.alert.event == AlertEventType::NavigationCue
                && b.alert.payload["stage"] == "slow_down"
        })
        .expect("expected wet-road slow_down cue");

    assert_eq!(slow_cue.alert.payload["wet_road_margin"], true);
    assert_eq!(slow_cue.alert.payload["recommended_speed_kph"], 15.0);
    assert_eq!(slow_cue.alert.urgency, AlertUrgency::CriticalInterrupt);
    assert!(
        slow_cue.alert.spoken_brief.to_lowercase().contains("wet road"),
        "expected wet-road caution in spoken brief, got: {}",
        slow_cue.alert.spoken_brief
    );
}

#[tokio::test]
async fn test_scheduled_stop_approach_arrival_and_passed_withdrawal() {
    use location::types::SelectedStop;

    let polyline = vec![
        (19.0500, 72.8350),
        (19.0520, 72.8350),
        (19.0540, 72.8350),
        (19.0560, 72.8350),
    ];
    let stops = vec![
        SelectedStop {
            order: 1,
            osm_id: "node/ph1".to_string(),
            name: "Apollo Pharmacy".to_string(),
            category: "pharmacy".to_string(),
            lat: 19.0525,
            lon: 72.83505,
            detour_min: 1.0,
            open_now: Some(true),
            personal_note: String::new(),
        },
        SelectedStop {
            order: 2,
            osm_id: "node/fl1".to_string(),
            name: "Rose Florist".to_string(),
            category: "florist".to_string(),
            lat: 19.0550,
            lon: 72.83505,
            detour_min: 1.2,
            open_now: Some(true),
            personal_note: String::new(),
        },
    ];

    let mut passed = std::collections::HashSet::new();

    // 1. ~200 m before Stop 1 (Apollo Pharmacy) at 45 km/h (12.5 m/s) -> approaching trigger!
    let fix_approach = TelemetryFix {
        device_id: "bike-1".to_string(),
        ts_unix_ms: 1_795_820_000_000,
        lat: 19.0507,
        lon: 72.8350,
        accuracy_m: 5.0,
        speed_mps: 12.5,
        heading_deg: 0.0,
        vehicle_hint: Some(VehicleProfile::TwoWheeler),
        imu: None,
    };
    let (up1, trig1) = location::navigation::evaluate_upcoming_stop(
        &fix_approach,
        &polyline,
        &stops,
        &mut passed,
        VehicleProfile::TwoWheeler,
    )
    .expect("must detect upcoming Stop 1");
    assert_eq!(up1.order, 1);
    assert_eq!(up1.name, "Apollo Pharmacy");
    assert_eq!(up1.stage, CueStage::Prepare);
    let trig1 = trig1.expect("expected approaching stop cue within lead distance");
    assert!(trig1.spoken_brief.contains("Apollo Pharmacy"));

    // 2. Right next to Stop 1 (~25 m) -> Arrived cue!
    let fix_arrive = TelemetryFix {
        lat: 19.0523,
        speed_mps: 4.0,
        ts_unix_ms: 1_795_820_015_000,
        ..fix_approach.clone()
    };
    let (up2, trig2) = location::navigation::evaluate_upcoming_stop(
        &fix_arrive,
        &polyline,
        &stops,
        &mut passed,
        VehicleProfile::TwoWheeler,
    )
    .expect("must detect arrival at Stop 1");
    assert_eq!(up2.order, 1);
    assert_eq!(up2.stage, CueStage::Arrived);
    let trig2 = trig2.expect("expected arrived cue at Stop 1");
    assert!(trig2.title.contains("Arrived at Stop 1: Apollo Pharmacy"));

    // 3. Past Stop 1 by ~120 m -> Stop 1 marked passed and advances cleanly to Stop 2 (Rose Florist)!
    let fix_after = TelemetryFix {
        lat: 19.0536,
        speed_mps: 10.0,
        ts_unix_ms: 1_795_820_035_000,
        ..fix_approach
    };
    let (up3, trig3) = location::navigation::evaluate_upcoming_stop(
        &fix_after,
        &polyline,
        &stops,
        &mut passed,
        VehicleProfile::TwoWheeler,
    )
    .expect("must advance to Stop 2");
    assert!(passed.contains(&1), "Stop 1 must be marked passed");
    assert_eq!(up3.order, 2);
    assert_eq!(up3.name, "Rose Florist");
    assert!(trig3.is_some(), "Stop 2 (~155 m ahead) should already trigger approach cue");
}

