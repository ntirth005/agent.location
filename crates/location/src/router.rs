use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::executor::road_match::excluded_way_id;
use crate::memory::MemoryStore;
use crate::ports::EngineError;
use crate::types::{
    OsmRoad, RouteManeuver, RoutePreference, RouteWaypoint, TurnDirection, VehicleProfile,
    WaypointKind, bearing_deg, haversine_m,
};
use crate::valhalla::{
    MatrixCell, RouteRequest, RoutingBackend, TraceMatch, ValhallaRouteOption, decode_polyline6,
    encode_polyline6,
};

const NODE_QUANTIZE: f64 = 100_000.0; // ~1.1 m grid for shared OSM vertex merging
const EXCLUDE_POINT_RADIUS_M: f64 = 55.0;
const ISOCHRONE_SECTORS: usize = 24;
const MAX_GRAPH_ROADS: usize = 20_000;
const CONNECTOR_MAX_SNAP_M: f64 = 450.0;
const CONNECTOR_PENALTY_FACTOR: f64 = 3.5;
/// Road graphs kept in memory for reuse; the newest always stays, older ones only up to this size.
const CACHED_NODES: usize = 150_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct NodeKey(i64, i64);

impl NodeKey {
    fn from_lat_lon(lat: f64, lon: f64) -> Self {
        Self(
            (lat * NODE_QUANTIZE).round() as i64,
            (lon * NODE_QUANTIZE).round() as i64,
        )
    }
}

#[derive(Debug, Clone)]
struct GraphNode {
    lat: f64,
    lon: f64,
}

/// Kept small: a long trip loads hundreds of thousands of these.
#[derive(Debug, Clone)]
struct GraphEdge {
    to: u32,
    /// Index into `RoadGraph::roads`.
    road: u32,
    length_m: f64,
    bearing_deg: f64,
}

/// What all edges of one road have in common.
#[derive(Debug)]
struct GraphRoad {
    name: Box<str>,
    highway_class: Box<str>,
    speed_mps: f64,
    bridge: bool,
    surface_unpaved: bool,
    lit: Option<bool>,
    is_connector: bool,
    way_id: Option<i64>,
}

struct RoadGraph {
    nodes: Vec<GraphNode>,
    /// Only needed while building.
    node_index: HashMap<NodeKey, usize>,
    roads: Vec<GraphRoad>,
    adj: Vec<Vec<GraphEdge>>,
    rev_adj: Vec<Vec<(u32, u32)>>, // (from, index into adj[from])
}

/// What one request changes about a shared graph, keyed by (from node, index into `adj[from]`).
#[derive(Default)]
struct Overlay {
    excluded: HashSet<(usize, usize)>,
    penalty: HashMap<(usize, usize), f64>,
}

impl Overlay {
    fn new(graph: &RoadGraph, locations: &[(f64, f64)], polygons: &[Vec<[f64; 2]>]) -> Self {
        let mut overlay = Self::default();
        if locations.is_empty() && polygons.is_empty() {
            return overlay;
        }
        let ways: HashSet<i64> = polygons.iter().filter_map(|ring| excluded_way_id(ring)).collect();
        let hit = |lat: f64, lon: f64| is_excluded_point(lat, lon, locations, polygons);
        let node_hit: Vec<bool> = graph.nodes.iter().map(|n| hit(n.lat, n.lon)).collect();
        for (from, edges) in graph.adj.iter().enumerate() {
            let a = &graph.nodes[from];
            for (idx, e) in edges.iter().enumerate() {
                let road = &graph.roads[e.road as usize];
                if road.is_connector {
                    continue;
                }
                let b = &graph.nodes[e.to as usize];
                if road.way_id.is_some_and(|id| ways.contains(&id))
                    || node_hit[from]
                    || node_hit[e.to as usize]
                    || hit((a.lat + b.lat) * 0.5, (a.lon + b.lon) * 0.5)
                {
                    overlay.excluded.insert((from, idx));
                }
            }
        }
        overlay
    }

    fn is_excluded(&self, edge: (usize, usize)) -> bool {
        !self.excluded.is_empty() && self.excluded.contains(&edge)
    }

    fn penalty(&self, edge: (usize, usize)) -> f64 {
        if self.penalty.is_empty() {
            return 1.0;
        }
        self.penalty.get(&edge).copied().unwrap_or(1.0)
    }

    fn penalize_path(&mut self, graph: &RoadGraph, node_path: &[usize], factor: f64) {
        for pair in node_path.windows(2) {
            for (idx, e) in graph.adj[pair[0]].iter().enumerate() {
                if e.to as usize == pair[1] {
                    *self.penalty.entry((pair[0], idx)).or_insert(1.0) *= factor;
                }
            }
        }
    }
}

struct CachedGraph {
    vehicle: VehicleProfile,
    bbox: [f64; 4], // min_lat, max_lat, min_lon, max_lon
    roads_version: u64,
    /// The area held more roads than one graph may; only an identical request may reuse it.
    truncated: bool,
    graph: Arc<RoadGraph>,
}

/// Recently used road graphs, newest first. One per database, shared by all sessions.
#[derive(Default)]
pub struct GraphCache(Vec<CachedGraph>);

impl GraphCache {
    fn find(&mut self, vehicle: VehicleProfile, b: [f64; 4], version: u64) -> Option<Arc<RoadGraph>> {
        self.0.retain(|c| c.roads_version == version);
        let at = self.0.iter().position(|c| {
            let covers = c.bbox[0] <= b[0] && c.bbox[1] >= b[1] && c.bbox[2] <= b[2] && c.bbox[3] >= b[3];
            c.vehicle == vehicle && (c.bbox == b || (covers && !c.truncated))
        })?;
        let hit = self.0.remove(at);
        let graph = Arc::clone(&hit.graph);
        self.0.insert(0, hit);
        Some(graph)
    }

    fn insert(&mut self, entry: CachedGraph) {
        self.0.insert(0, entry);
        let mut nodes = 0;
        let mut kept = 0;
        self.0.retain(|c| {
            nodes += c.graph.nodes.len();
            kept += 1;
            kept == 1 || nodes <= CACHED_NODES
        });
    }

    /// Drops older graphs before a new one is built, so both are never in memory at once.
    fn make_room(&mut self) {
        let mut nodes = 0;
        self.0.retain(|c| {
            nodes += c.graph.nodes.len();
            nodes <= CACHED_NODES
        });
    }
}

impl RoadGraph {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            node_index: HashMap::new(),
            roads: Vec::new(),
            adj: Vec::new(),
            rev_adj: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    fn get_or_insert_node(&mut self, lat: f64, lon: f64) -> usize {
        let key = NodeKey::from_lat_lon(lat, lon);
        if let Some(&idx) = self.node_index.get(&key) {
            return idx;
        }
        let idx = self.nodes.len();
        self.nodes.push(GraphNode { lat, lon });
        self.node_index.insert(key, idx);
        self.adj.push(Vec::new());
        self.rev_adj.push(Vec::new());
        idx
    }

    fn add_edge(&mut self, from: usize, to: usize, length_m: f64, road: u32) {
        if from == to || length_m <= 0.1 {
            return;
        }
        let (a, b) = (&self.nodes[from], &self.nodes[to]);
        let bearing_deg = bearing_deg(a.lat, a.lon, b.lat, b.lon);
        self.rev_adj[to].push((from as u32, self.adj[from].len() as u32));
        self.adj[from].push(GraphEdge { to: to as u32, road, length_m, bearing_deg });
    }

    fn road_of(&self, edge: &GraphEdge) -> &GraphRoad {
        &self.roads[edge.road as usize]
    }

    fn build_from_roads(
        roads: &[OsmRoad],
        vehicle: VehicleProfile,
    ) -> Self {
        let mut graph = Self::new();
        let is_ped = matches!(vehicle, VehicleProfile::Walk | VehicleProfile::Run);

        for road in roads {
            let Ok(pts) = decode_polyline6(&road.polyline6) else {
                continue;
            };
            if pts.len() < 2 {
                continue;
            }
            let road_idx = graph.roads.len() as u32;
            graph.roads.push(GraphRoad {
                name: road.name.as_str().into(),
                highway_class: road.highway_class.as_str().into(),
                speed_mps: class_speed_mps(&road.highway_class, vehicle),
                bridge: road.bridge,
                surface_unpaved: is_unpaved_surface(road.surface.as_deref(), &road.highway_class),
                lit: road.lit,
                is_connector: false,
                way_id: parse_numeric_way_id(&road.way_id),
            });
            for seg in pts.windows(2) {
                let (lat1, lon1) = seg[0];
                let (lat2, lon2) = seg[1];
                let u = graph.get_or_insert_node(lat1, lon1);
                let v = graph.get_or_insert_node(lat2, lon2);
                let len_m = haversine_m(lat1, lon1, lat2, lon2);
                let allow_fwd = is_ped || road.oneway >= 0;
                let allow_rev = is_ped || road.oneway <= 0;

                if allow_fwd {
                    graph.add_edge(u, v, len_m, road_idx);
                }
                if allow_rev {
                    graph.add_edge(v, u, len_m, road_idx);
                }
            }
        }

        // Bridge small gaps between disconnected named-road components so partial OSM extracts
        // still route continuously across unnamed side streets instead of dead-ending.
        graph.connect_nearby_components(vehicle);
        graph.node_index = HashMap::new();
        graph.nodes.shrink_to_fit();
        graph
    }

    fn connect_nearby_components(&mut self, vehicle: VehicleProfile) {
        let n = self.nodes.len();
        if n <= 1 || n > 12_000 {
            return;
        }
        let mut comp = vec![usize::MAX; n];
        let mut comp_count = 0usize;
        let mut undir: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (u, edges) in self.adj.iter().enumerate() {
            for e in edges {
                undir[u].push(e.to as usize);
                undir[e.to as usize].push(u);
            }
        }
        let mut stack = Vec::new();
        for start in 0..n {
            if comp[start] != usize::MAX {
                continue;
            }
            comp[start] = comp_count;
            stack.push(start);
            while let Some(u) = stack.pop() {
                for &v in &undir[u] {
                    if comp[v] == usize::MAX {
                        comp[v] = comp_count;
                        stack.push(v);
                    }
                }
            }
            comp_count += 1;
        }

        if comp_count <= 1 || comp_count > 120 {
            return;
        }

        // Connect each component to its nearest neighbor component via shortest endpoint bridge.
        let mut members: Vec<Vec<usize>> = vec![Vec::new(); comp_count];
        for (idx, &c) in comp.iter().enumerate() {
            members[c].push(idx);
        }

        // Simple deterministic union-find bridging across components within CONNECTOR_MAX_SNAP_M.
        let mut parent: Vec<usize> = (0..comp_count).collect();
        fn find(parent: &mut [usize], mut x: usize) -> usize {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        }

        let mut bridges: Vec<(f64, usize, usize, usize, usize)> = Vec::new();
        for c1 in 0..comp_count {
            let sample1: Vec<usize> = members[c1].iter().copied().step_by((members[c1].len() / 16).max(1)).collect();
            for c2 in (c1 + 1)..comp_count {
                let sample2: Vec<usize> = members[c2].iter().copied().step_by((members[c2].len() / 16).max(1)).collect();
                let mut best = (f64::INFINITY, 0usize, 0usize);
                for &u in &sample1 {
                    for &v in &sample2 {
                        let d = haversine_m(
                            self.nodes[u].lat,
                            self.nodes[u].lon,
                            self.nodes[v].lat,
                            self.nodes[v].lon,
                        );
                        if d < best.0 {
                            best = (d, u, v);
                        }
                    }
                }
                if best.0 <= CONNECTOR_MAX_SNAP_M {
                    bridges.push((best.0, c1, c2, best.1, best.2));
                }
            }
        }
        bridges.sort_by(|a, b| a.0.total_cmp(&b.0));

        let connector = self.roads.len() as u32;
        self.roads.push(GraphRoad {
            name: "Connector".into(),
            highway_class: "service".into(),
            speed_mps: vehicle_fallback_speed_mps(vehicle) * 0.7,
            bridge: false,
            surface_unpaved: false,
            lit: None,
            is_connector: true,
            way_id: None,
        });
        for (dist, c1, c2, u, v) in bridges {
            let r1 = find(&mut parent, c1);
            let r2 = find(&mut parent, c2);
            if r1 != r2 {
                parent[r1] = r2;
                self.add_edge(u, v, dist, connector);
                self.add_edge(v, u, dist, connector);
            }
        }
    }

    fn nearest_node(&self, lat: f64, lon: f64) -> Option<(usize, f64)> {
        let mut best: Option<(usize, f64)> = None;
        for (idx, node) in self.nodes.iter().enumerate() {
            // Too far north or south already (a degree of latitude is over 111 km).
            if best.is_some_and(|(_, bd)| (node.lat - lat).abs() * 111_000.0 > bd) {
                continue;
            }
            let d = haversine_m(lat, lon, node.lat, node.lon);
            if best.is_none_or(|(_, bd)| d < bd) {
                best = Some((idx, d));
            }
        }
        best
    }
}

#[derive(Debug, Clone)]
struct SearchState {
    cost: f64,
    node: usize,
    prev_bearing: Option<f64>,
}

impl Eq for SearchState {}

impl PartialEq for SearchState {
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node && self.cost.to_bits() == other.cost.to_bits()
    }
}

impl Ord for SearchState {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap via reversed comparison.
        other.cost.total_cmp(&self.cost).then_with(|| self.node.cmp(&other.node))
    }
}

impl PartialOrd for SearchState {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Pure-Rust in-process routing backend replacing external Docker Valhalla.
///
/// Builds directed, weighted street graphs directly from SQLite `osm_roads` (backed by
/// `osm_roads_rtree`), honoring `oneway`, `bridge` (`no_flyovers`), `surface`, `lit`,
/// `exclude_locations`, `exclude_polygons`, vehicle costing profiles, and turn-angle penalties.
#[derive(Clone)]
pub struct EmbeddedRouter {
    memory: MemoryStore,
    road_source: Option<std::sync::Arc<crate::road_source::RoadSource>>,
    allow_synthetic_route: bool,
}

impl EmbeddedRouter {
    pub fn new(memory: MemoryStore) -> Self {
        Self {
            memory,
            road_source: None,
            allow_synthetic_route: false,
        }
    }

    pub fn road_source(&self) -> Option<std::sync::Arc<crate::road_source::RoadSource>> {
        self.road_source.clone()
    }

    /// Opt in to the legacy synthetic curve when no real road path exists (off by default:
    /// it fabricates geometry, distance and ETA).
    pub fn with_synthetic_route(mut self, allow: bool) -> Self {
        self.allow_synthetic_route = allow;
        self
    }

    /// Enables lazy Overpass road hydration: roads around every routed corridor are fetched
    /// and persisted on first use instead of requiring a pre-ingested `.osm.pbf`.
    pub fn with_road_source(mut self, road_source: std::sync::Arc<crate::road_source::RoadSource>) -> Self {
        self.road_source = Some(road_source);
        self
    }

    async fn load_graph_for_points(
        &self,
        points: &[(f64, f64)],
        vehicle: VehicleProfile,
        min_pad_deg: f64,
    ) -> Result<Arc<RoadGraph>, EngineError> {
        if points.is_empty() {
            return Ok(Arc::new(RoadGraph::new()));
        }
        if let Some(source) = &self.road_source
            && let Err(err) = source
                .ensure_coverage(points, min_pad_deg.max(0.03))
                .await
        {
            tracing::warn!(error = %err, "road hydration failed; routing with locally stored roads only");
        }
        let mut min_lat = f64::INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        let mut min_lon = f64::INFINITY;
        let mut max_lon = f64::NEG_INFINITY;
        for &(lat, lon) in points {
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            min_lon = min_lon.min(lon);
            max_lon = max_lon.max(lon);
        }

        // Held while building: one graph at a time, and a second request finds it ready.
        let mut cache = self.memory.graph_cache().lock().await;
        let pads = [min_pad_deg, (min_pad_deg * 2.5).max(0.06)];
        for pad in pads {
            let bbox = [min_lat - pad, max_lat + pad, min_lon - pad, max_lon + pad];
            let roads_version = self.memory.roads_version();
            if let Some(graph) = cache.find(vehicle, bbox, roads_version) {
                return Ok(graph);
            }
            let roads = self
                .memory
                .query_roads_by_bbox(bbox[0], bbox[1], bbox[2], bbox[3], MAX_GRAPH_ROADS)
                .await?;
            if !roads.is_empty() {
                cache.make_room();
                let graph = Arc::new(RoadGraph::build_from_roads(&roads, vehicle));
                cache.insert(CachedGraph {
                    vehicle,
                    bbox,
                    roads_version,
                    truncated: roads.len() >= MAX_GRAPH_ROADS,
                    graph: Arc::clone(&graph),
                });
                return Ok(graph);
            }
        }

        Ok(Arc::new(RoadGraph::new()))
    }

    fn run_astar_leg(
        (graph, overlay): (&RoadGraph, &Overlay),
        start: usize,
        goal: usize,
        vehicle: VehicleProfile,
        prefs: &[RoutePreference],
        after_sunset: bool,
        strict_exclude: bool,
    ) -> Option<(Vec<usize>, Vec<EdgeStep>)> {
        let n = graph.nodes.len();
        if start >= n || goal >= n {
            return None;
        }
        if start == goal {
            return Some((vec![start], Vec::new()));
        }

        let shortest = prefs.contains(&RoutePreference::Shortest);
        let max_speed_mps = max_heuristic_speed_mps(vehicle);
        let goal_node = &graph.nodes[goal];

        let mut dist = vec![f64::INFINITY; n];
        let mut prev: Vec<Option<(usize, usize)>> = vec![None; n]; // (from_node, edge_index)
        let mut heap = BinaryHeap::new();

        dist[start] = 0.0;
        let h0 = heuristic_cost(
            graph.nodes[start].lat,
            graph.nodes[start].lon,
            goal_node.lat,
            goal_node.lon,
            shortest,
            max_speed_mps,
        );
        heap.push(SearchState {
            cost: h0,
            node: start,
            prev_bearing: None,
        });

        while let Some(cur) = heap.pop() {
            if cur.node == goal {
                break;
            }
            let best_g = dist[cur.node];
            let cur_h = heuristic_cost(
                graph.nodes[cur.node].lat,
                graph.nodes[cur.node].lon,
                goal_node.lat,
                goal_node.lon,
                shortest,
                max_speed_mps,
            );
            if cur.cost > best_g + cur_h + 1e-3 {
                continue;
            }

            for (edge_idx, edge) in graph.adj[cur.node].iter().enumerate() {
                let id = (cur.node, edge_idx);
                let excluded = overlay.is_excluded(id);
                if strict_exclude && excluded {
                    continue;
                }
                let to = edge.to as usize;
                let step_cost = edge_weight(
                    (edge, graph.road_of(edge)),
                    (excluded, overlay.penalty(id)),
                    cur.prev_bearing,
                    vehicle,
                    prefs,
                    after_sunset,
                );
                let next_g = best_g + step_cost;
                if next_g < dist[to] {
                    dist[to] = next_g;
                    prev[to] = Some((cur.node, edge_idx));
                    let h = heuristic_cost(
                        graph.nodes[to].lat,
                        graph.nodes[to].lon,
                        goal_node.lat,
                        goal_node.lon,
                        shortest,
                        max_speed_mps,
                    );
                    heap.push(SearchState {
                        cost: next_g + h,
                        node: to,
                        prev_bearing: Some(edge.bearing_deg),
                    });
                }
            }
        }

        if !dist[goal].is_finite() {
            return None;
        }

        let mut rev_nodes = vec![goal];
        let mut rev_edges = Vec::new();
        let mut cursor = goal;
        while cursor != start {
            let (u, e_idx) = prev[cursor]?;
            let edge = &graph.adj[u][e_idx];
            rev_edges.push(EdgeStep {
                from: u,
                to: cursor,
                length_m: edge.length_m,
                duration_s: edge.length_m / graph.road_of(edge).speed_mps.max(0.5),
                bearing_deg: edge.bearing_deg,
                street_name: graph.road_of(edge).name.to_string(),
                is_connector: graph.road_of(edge).is_connector,
            });
            rev_nodes.push(u);
            cursor = u;
        }
        rev_nodes.reverse();
        rev_edges.reverse();
        Some((rev_nodes, rev_edges))
    }

    fn route_via_graph(
        (graph, overlay): (&RoadGraph, &Overlay),
        waypoints: &[RouteWaypoint],
        vehicle: VehicleProfile,
        prefs: &[RoutePreference],
        after_sunset: bool,
    ) -> Option<(Vec<usize>, ValhallaRouteOption)> {
        if graph.is_empty() || waypoints.len() < 2 {
            return None;
        }

        let mut all_points: Vec<(f64, f64)> = Vec::new();
        let mut all_steps: Vec<EdgeStep> = Vec::new();
        let mut all_nodes: Vec<usize> = Vec::new();
        let mut total_dist_m = 0.0;
        let mut total_dur_s = 0.0;

        for pair in waypoints.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let (start_idx, snap_a) = graph.nearest_node(a.lat, a.lon)?;
            let (goal_idx, snap_b) = graph.nearest_node(b.lat, b.lon)?;
            // If waypoints are completely outside the loaded street extract (> 2.5 km from any road),
            // let the caller emit a clean fallback route.
            if snap_a > 2_500.0 || snap_b > 2_500.0 {
                return None;
            }

            let (leg_nodes, leg_steps) = Self::run_astar_leg(
                (graph, overlay),
                start_idx,
                goal_idx,
                vehicle,
                prefs,
                after_sunset,
                true,
            )
            .or_else(|| {
                Self::run_astar_leg(
                    (graph, overlay),
                    start_idx,
                    goal_idx,
                    vehicle,
                    prefs,
                    after_sunset,
                    false,
                )
            })?;

            if all_points.is_empty() {
                all_points.push((a.lat, a.lon));
            }
            for &nid in &leg_nodes {
                let pt = (graph.nodes[nid].lat, graph.nodes[nid].lon);
                if all_points.last().is_none_or(|last| haversine_m(last.0, last.1, pt.0, pt.1) > 0.5) {
                    all_points.push(pt);
                }
            }
            if matches!(b.kind, WaypointKind::Break) {
                let b_pt = (b.lat, b.lon);
                if all_points.last().is_none_or(|last| haversine_m(last.0, last.1, b_pt.0, b_pt.1) > 1.0) {
                    all_points.push(b_pt);
                }
            }

            for step in leg_steps {
                total_dist_m += step.length_m;
                total_dur_s += step.duration_s;
                all_steps.push(step);
            }
            if all_nodes.is_empty() {
                all_nodes.extend(leg_nodes);
            } else if leg_nodes.len() > 1 {
                all_nodes.extend_from_slice(&leg_nodes[1..]);
            }
        }

        // Start and end on the same road point: a trip of no length, not a missing road.
        if let [only] = all_points[..] {
            all_points.push(only);
        }
        if all_points.len() < 2 {
            return None;
        }

        let (maneuvers, rich_maneuvers) = build_maneuvers(&all_steps, &all_points, graph, vehicle);
        let encoded_polyline6 = encode_polyline6(&all_points).unwrap_or_default();

        let option = ValhallaRouteOption {
            duration_s: total_dur_s.max(1.0),
            distance_km: (total_dist_m / 1000.0).max(0.01),
            encoded_polyline6,
            points: all_points,
            maneuvers,
            rich_maneuvers,
        };
        Some((all_nodes, option))
    }

    fn build_fallback_option(req: &RouteRequest) -> ValhallaRouteOption {
        let mut points: Vec<(f64, f64)> = Vec::new();
        for pair in req.waypoints.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let mid1 = (
                a.lat + (b.lat - a.lat) * 0.52,
                a.lon + (b.lon - a.lon) * 0.14,
            );
            let mid2 = (
                a.lat + (b.lat - a.lat) * 0.62,
                a.lon + (b.lon - a.lon) * 0.84,
            );
            let ctrl = [(a.lat, a.lon), mid1, mid2, (b.lat, b.lon)];
            for seg in ctrl.windows(2) {
                let (lat1, lon1) = seg[0];
                let (lat2, lon2) = seg[1];
                for s in 0..6 {
                    let t = s as f64 / 6.0;
                    let pt = (lat1 + (lat2 - lat1) * t, lon1 + (lon2 - lon1) * t);
                    if points.last().is_none_or(|p| haversine_m(p.0, p.1, pt.0, pt.1) > 0.5) {
                        points.push(pt);
                    }
                }
            }
            points.push((b.lat, b.lon));
        }

        let mut total_m = 0.0;
        for seg in points.windows(2) {
            total_m += haversine_m(seg[0].0, seg[0].1, seg[1].0, seg[1].1);
        }
        let speed_mps = vehicle_fallback_speed_mps(req.vehicle);
        let duration_s = (total_m / speed_mps).max(30.0);
        let encoded_polyline6 = encode_polyline6(&points).unwrap_or_default();

        let last_idx = points.len().saturating_sub(1);
        let first_pt = points.first().copied().unwrap_or((0.0, 0.0));
        let last_pt = points.last().copied().unwrap_or(first_pt);
        let rich_maneuvers = vec![
            RouteManeuver {
                index: 0,
                direction: TurnDirection::Depart,
                instruction: "Head out along local road".to_string(),
                street_name: Some("Local Road".to_string()),
                lat: first_pt.0,
                lon: first_pt.1,
                begin_shape_index: 0,
                end_shape_index: last_idx,
                length_m: total_m,
                time_s: duration_s,
                recommended_turn_speed_kph: None,
            },
            RouteManeuver {
                index: 1,
                direction: TurnDirection::Arrive,
                instruction: "Arrive at destination".to_string(),
                street_name: None,
                lat: last_pt.0,
                lon: last_pt.1,
                begin_shape_index: last_idx,
                end_shape_index: last_idx,
                length_m: 0.0,
                time_s: 0.0,
                recommended_turn_speed_kph: TurnDirection::Arrive.safe_turn_speed_kph(req.vehicle),
            },
        ];

        ValhallaRouteOption {
            duration_s,
            distance_km: (total_m / 1000.0).max(0.01),
            encoded_polyline6,
            points,
            maneuvers: vec![
                format!("Head out along local road ({:.1} km)", total_m / 1000.0),
                "Arrive at destination".to_string(),
            ],
            rich_maneuvers,
        }
    }

    fn run_dijkstra_from(
        graph: &RoadGraph,
        start: usize,
        reverse: bool,
        max_time_s: Option<f64>,
        targets: Option<&HashSet<usize>>, // stop once all of these are reached
    ) -> Vec<(f64, f64)> {
        // Returns (time_s, dist_m) per node.
        let n = graph.nodes.len();
        let mut best = vec![(f64::INFINITY, f64::INFINITY); n];
        if start >= n {
            return best;
        }
        best[start] = (0.0, 0.0);
        let mut waiting = targets.cloned();
        let mut heap = BinaryHeap::new();
        heap.push(SearchState {
            cost: 0.0,
            node: start,
            prev_bearing: None,
        });

        while let Some(cur) = heap.pop() {
            if cur.cost > best[cur.node].0 + 1e-6 {
                continue;
            }
            if let Some(waiting) = &mut waiting {
                waiting.remove(&cur.node);
                if waiting.is_empty() {
                    break;
                }
            }
            if let Some(limit) = max_time_s
                && cur.cost > limit
            {
                continue;
            }

            if reverse {
                for &(from, idx) in &graph.rev_adj[cur.node] {
                    let from = from as usize;
                    let edge = &graph.adj[from][idx as usize];
                    let len_m = edge.length_m;
                    let dt = len_m / graph.road_of(edge).speed_mps.max(0.5);
                    let next_t = cur.cost + dt;
                    if max_time_s.is_some_and(|l| next_t > l) {
                        continue;
                    }
                    if next_t < best[from].0 {
                        best[from] = (next_t, best[cur.node].1 + len_m);
                        heap.push(SearchState {
                            cost: next_t,
                            node: from,
                            prev_bearing: None,
                        });
                    }
                }
            } else {
                for edge in &graph.adj[cur.node] {
                    let to = edge.to as usize;
                    let road = graph.road_of(edge);
                    let penalty = if road.is_connector { CONNECTOR_PENALTY_FACTOR } else { 1.0 };
                    let dt = (edge.length_m / road.speed_mps.max(0.5)) * penalty;
                    let next_t = cur.cost + dt;
                    if max_time_s.is_some_and(|l| next_t > l) {
                        continue;
                    }
                    if next_t < best[to].0 {
                        best[to] = (next_t, best[cur.node].1 + edge.length_m);
                        heap.push(SearchState {
                            cost: next_t,
                            node: to,
                            prev_bearing: None,
                        });
                    }
                }
            }
        }
        best
    }
}

#[derive(Debug, Clone)]
struct EdgeStep {
    from: usize,
    to: usize,
    length_m: f64,
    duration_s: f64,
    bearing_deg: f64,
    street_name: String,
    is_connector: bool,
}

impl RoutingBackend for EmbeddedRouter {
    async fn status(&self) -> bool {
        true
    }

    async fn route(&self, req: &RouteRequest) -> Result<Vec<ValhallaRouteOption>, EngineError> {
        if req.waypoints.len() < 2 {
            return Err(EngineError::BadArgs(
                "Embedded router requires at least 2 waypoints".to_string(),
            ));
        }

        let pts: Vec<(f64, f64)> = req.waypoints.iter().map(|w| (w.lat, w.lon)).collect();
        let graph = self.load_graph_for_points(&pts, req.vehicle, 0.025).await?;
        let mut overlay = Overlay::new(&graph, &req.exclude_locations, &req.exclude_polygons);

        let mut results: Vec<ValhallaRouteOption> = Vec::new();
        let mut used_node_sets: Vec<HashSet<usize>> = Vec::new();

        let target_count = 1usize + usize::from(req.alternates);
        for attempt in 0..target_count {
            let Some((nodes, opt)) = Self::route_via_graph(
                (&graph, &overlay),
                &req.waypoints,
                req.vehicle,
                &req.route_prefs,
                req.after_sunset,
            ) else {
                break;
            };

            let node_set: HashSet<usize> = nodes.iter().copied().collect();
            let is_duplicate = attempt > 0
                && used_node_sets.iter().any(|prev| {
                    let inter = prev.intersection(&node_set).count();
                    let denom = prev.len().min(node_set.len()).max(1);
                    (inter as f64 / denom as f64) > 0.88
                });

            if !is_duplicate {
                results.push(opt);
                used_node_sets.push(node_set);
            }

            if attempt + 1 < target_count {
                overlay.penalize_path(&graph, &nodes, 2.4);
            }
        }

        if results.is_empty() {
            if self.allow_synthetic_route {
                results.push(Self::build_fallback_option(req));
            } else {
                return Err(EngineError::Unavailable(
                    "no drivable path between the requested waypoints in the stored OpenStreetMap road network"
                        .to_string(),
                ));
            }
        }

        Ok(results)
    }

    async fn trace_attributes(
        &self,
        points: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<TraceMatch, EngineError> {
        if points.is_empty() {
            return Err(EngineError::BadArgs(
                "trace_attributes requires at least 1 point".to_string(),
            ));
        }
        let &(lat, lon) = points.last().unwrap();
        let heading = if points.len() >= 2 {
            let prev = points[points.len() - 2];
            Some(bearing_deg(prev.0, prev.1, lat, lon))
        } else {
            None
        };

        let near = self
            .memory
            .query_roads_near_point(lat, lon, 120.0, 1)
            .await?;

        if let Some((road, _dist_m)) = near.into_iter().next() {
            let speed_kph = class_speed_mps(&road.highway_class, vehicle) * 3.6;
            return Ok(TraceMatch {
                road_name: Some(road.name),
                way_id: parse_numeric_way_id(&road.way_id),
                speed_limit_kph: Some((speed_kph / 5.0).round() * 5.0),
                heading_deg: heading,
            });
        }

        Ok(TraceMatch {
            road_name: None,
            way_id: None,
            speed_limit_kph: None,
            heading_deg: heading,
        })
    }

    async fn sources_to_targets(
        &self,
        sources: &[(f64, f64)],
        targets: &[(f64, f64)],
        vehicle: VehicleProfile,
    ) -> Result<Vec<Vec<MatrixCell>>, EngineError> {
        if sources.is_empty() || targets.is_empty() {
            return Ok(Vec::new());
        }

        let mut all_pts = Vec::with_capacity(sources.len() + targets.len());
        all_pts.extend_from_slice(sources);
        all_pts.extend_from_slice(targets);

        let graph = self
            .load_graph_for_points(&all_pts, vehicle, 0.02)
            .await?;

        let fallback_speed_mps = vehicle_fallback_speed_mps(vehicle);
        let target_snaps: Vec<Option<(usize, f64)>> = targets
            .iter()
            .map(|&(lat, lon)| graph.nearest_node(lat, lon))
            .collect();

        let reach: HashSet<usize> = target_snaps.iter().flatten().map(|&(n, _)| n).collect();
        let mut matrix = Vec::with_capacity(sources.len());
        for &(slat, slon) in sources {
            let src_snap = graph.nearest_node(slat, slon);
            let dijkstra = src_snap
                .filter(|&(_, d)| d <= 2_500.0)
                .map(|(nid, _)| Self::run_dijkstra_from(&graph, nid, false, None, Some(&reach)));

            let mut row = Vec::with_capacity(targets.len());
            for (t_idx, &(tlat, tlon)) in targets.iter().enumerate() {
                let direct_m = haversine_m(slat, slon, tlat, tlon);
                let cell = match (&dijkstra, src_snap, target_snaps[t_idx]) {
                    (Some(dists), Some((_, sd)), Some((tnid, td)))
                        if td <= 2_500.0 && dists[tnid].0.is_finite() =>
                    {
                        let extra_m = sd + td;
                        let total_m = dists[tnid].1 + extra_m;
                        let total_s = dists[tnid].0 + extra_m / fallback_speed_mps;
                        MatrixCell {
                            duration_s: Some(total_s),
                            distance_km: Some(total_m / 1000.0),
                        }
                    }
                    _ => {
                        let est_m = direct_m * 1.28;
                        MatrixCell {
                            duration_s: Some(est_m / fallback_speed_mps),
                            distance_km: Some(est_m / 1000.0),
                        }
                    }
                };
                row.push(cell);
            }
            matrix.push(row);
        }

        Ok(matrix)
    }

    async fn isochrone_with_direction(
        &self,
        lat: f64,
        lon: f64,
        minutes: f64,
        vehicle: VehicleProfile,
        reverse: bool,
    ) -> Result<Value, EngineError> {
        let clamped_min = minutes.max(1.0);
        let budget_s = clamped_min * 60.0;
        let speed_mps = vehicle_fallback_speed_mps(vehicle);
        let est_radius_m = (speed_mps * budget_s * 0.72).max(300.0);
        let pad_deg = ((est_radius_m * 1.2) / 111_320.0).clamp(0.015, 0.15);

        let graph = self
            .load_graph_for_points(&[(lat, lon)], vehicle, pad_deg)
            .await?;

        let mut sector_max_m = [0.0_f64; ISOCHRONE_SECTORS];
        if let Some((start_idx, snap_d)) = graph.nearest_node(lat, lon)
            && snap_d <= 2_500.0
        {
            let best = Self::run_dijkstra_from(&graph, start_idx, reverse, Some(budget_s), None);
            for (idx, &(t_s, _)) in best.iter().enumerate() {
                if !t_s.is_finite() || t_s > budget_s {
                    continue;
                }
                let node = &graph.nodes[idx];
                let d_m = haversine_m(lat, lon, node.lat, node.lon);
                let brg = bearing_deg(lat, lon, node.lat, node.lon);
                let sector = ((brg / 360.0) * ISOCHRONE_SECTORS as f64).floor() as usize
                    % ISOCHRONE_SECTORS;
                if d_m > sector_max_m[sector] {
                    sector_max_m[sector] = d_m;
                }
            }
        }

        let has_graph_reach = sector_max_m.iter().any(|&d| d > 50.0);
        let meters_per_deg_lat = 111_320.0;
        let meters_per_deg_lon = 111_320.0 * lat.to_radians().cos().abs().max(0.2);

        let mut ring: Vec<[f64; 2]> = Vec::with_capacity(ISOCHRONE_SECTORS + 1);
        for s in 0..ISOCHRONE_SECTORS {
            let radius_m = if has_graph_reach {
                let prev = sector_max_m[(s + ISOCHRONE_SECTORS - 1) % ISOCHRONE_SECTORS];
                let curr = sector_max_m[s];
                let next = sector_max_m[(s + 1) % ISOCHRONE_SECTORS];
                let raw = if curr > 50.0 {
                    curr
                } else {
                    (prev + next) * 0.5
                };
                raw.max(est_radius_m * 0.18)
            } else {
                let angle = (s as f64 / ISOCHRONE_SECTORS as f64) * std::f64::consts::TAU;
                est_radius_m * (0.9 + 0.1 * (angle * 3.0).sin())
            };

            let brg_rad = ((s as f64 + 0.5) / ISOCHRONE_SECTORS as f64) * std::f64::consts::TAU;
            let p_lat = lat + (radius_m * brg_rad.cos()) / meters_per_deg_lat;
            let p_lon = lon + (radius_m * brg_rad.sin()) / meters_per_deg_lon;
            ring.push([p_lon, p_lat]);
        }
        if let Some(&first) = ring.first() {
            ring.push(first);
        }

        Ok(json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": {
                        "contour": clamped_min,
                        "metric": "time",
                        "engine": "embedded_rust",
                        "reverse": reverse
                    },
                    "geometry": {
                        "type": "Polygon",
                        "coordinates": [ring]
                    }
                }
            ]
        }))
    }
}

fn heuristic_cost(
    lat1: f64,
    lon1: f64,
    lat2: f64,
    lon2: f64,
    shortest: bool,
    max_speed_mps: f64,
) -> f64 {
    let d_m = haversine_m(lat1, lon1, lat2, lon2);
    if shortest {
        d_m
    } else {
        d_m / max_speed_mps.max(1.0)
    }
}

fn edge_weight(
    (edge, road): (&GraphEdge, &GraphRoad),
    (excluded, penalty): (bool, f64),
    prev_bearing: Option<f64>,
    vehicle: VehicleProfile,
    prefs: &[RoutePreference],
    after_sunset: bool,
) -> f64 {
    let shortest = prefs.contains(&RoutePreference::Shortest);
    let mut cost = if shortest {
        edge.length_m
    } else {
        edge.length_m / road.speed_mps.max(0.5)
    };

    cost *= penalty;
    if road.is_connector {
        cost *= CONNECTOR_PENALTY_FACTOR;
    }
    if excluded {
        cost *= 50.0;
    }

    let hw: &str = &road.highway_class;
    let is_narrow = matches!(hw, "living_street" | "service" | "track" | "alley");
    let is_major = matches!(hw, "motorway" | "trunk" | "primary" | "secondary");
    let is_highway = matches!(hw, "motorway" | "motorway_link" | "trunk" | "trunk_link");
    let is_ped = matches!(vehicle, VehicleProfile::Walk | VehicleProfile::Run);

    for pref in prefs {
        match pref {
            RoutePreference::MainRoads | RoutePreference::NoAlleys => {
                if is_narrow {
                    cost *= 3.5;
                } else if is_major && !is_ped {
                    cost *= 0.85;
                }
            }
            RoutePreference::NoHighways => {
                if is_highway {
                    cost *= 5.0;
                }
            }
            RoutePreference::NoUnpaved => {
                if road.surface_unpaved {
                    cost *= 6.0;
                }
            }
            RoutePreference::NoFlyovers => {
                if road.bridge {
                    cost *= 8.0;
                }
            }
            RoutePreference::WellLit => {
                if road.lit == Some(false) {
                    cost *= 3.0;
                } else if road.lit == Some(true) {
                    cost *= 0.88;
                } else if is_narrow {
                    cost *= 2.0;
                }
            }
            RoutePreference::Scenic => {
                if is_ped && is_major {
                    cost *= 2.2;
                } else if is_highway {
                    cost *= 1.8;
                }
            }
            RoutePreference::FewerTurns => {
                if let Some(prev_b) = prev_bearing {
                    let delta = signed_turn_delta_deg(prev_b, edge.bearing_deg).abs();
                    if delta > 32.0 {
                        cost += if shortest { 120.0 } else { 25.0 };
                    }
                }
            }
            RoutePreference::NoTolls
            | RoutePreference::NoFerries
            | RoutePreference::Shortest
            | RoutePreference::RoundTrip => {}
        }
    }

    if after_sunset && road.lit == Some(false) && is_ped {
        cost *= 1.6;
    }

    cost.max(0.01)
}

fn build_maneuvers(
    steps: &[EdgeStep],
    points: &[(f64, f64)],
    graph: &RoadGraph,
    vehicle: VehicleProfile,
) -> (Vec<String>, Vec<RouteManeuver>) {
    if steps.is_empty() || points.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let max_idx = points.len().saturating_sub(1);
    let mut rich: Vec<RouteManeuver> = Vec::new();
    let mut text_list: Vec<String> = Vec::new();

    let mut cur_street = steps[0].street_name.clone();
    let mut cur_dir = TurnDirection::Depart;
    let mut cur_len_m = 0.0;
    let mut cur_time_s = 0.0;
    let mut cur_begin_idx = 0usize;
    let mut prev_bearing = steps[0].bearing_deg;

    let find_shape_idx = |node_id: usize, min_idx: usize| -> usize {
        let target = (graph.nodes[node_id].lat, graph.nodes[node_id].lon);
        let mut best_i = min_idx.min(max_idx);
        let mut best_d = f64::INFINITY;
        for (i, &(lat, lon)) in points.iter().enumerate().skip(min_idx.min(max_idx)) {
            let d = haversine_m(lat, lon, target.0, target.1);
            if d < best_d {
                best_d = d;
                best_i = i;
                if d < 1.5 {
                    break;
                }
            }
        }
        best_i
    };

    let push_maneuver = |rich: &mut Vec<RouteManeuver>,
                         text_list: &mut Vec<String>,
                         dir: TurnDirection,
                         street: &str,
                         begin_i: usize,
                         end_i: usize,
                         len_m: f64,
                         time_s: f64| {
        let (lat, lon) = points[begin_i.min(max_idx)];
        let instruction = format_instruction(dir, street);
        let dist_label = if len_m >= 1000.0 {
            format!("{instruction} ({:.1} km)", len_m / 1000.0)
        } else if len_m > 0.0 {
            format!("{instruction} ({len_m:.0} m)")
        } else {
            instruction.clone()
        };
        text_list.push(dist_label);
        rich.push(RouteManeuver {
            index: rich.len(),
            direction: dir,
            instruction,
            street_name: (!street.is_empty() && street != "Connector").then(|| street.to_string()),
            lat,
            lon,
            begin_shape_index: begin_i.min(max_idx),
            end_shape_index: end_i.min(max_idx),
            length_m: len_m,
            time_s,
            recommended_turn_speed_kph: dir.safe_turn_speed_kph(vehicle),
        });
    };

    for step in steps {
        let delta = signed_turn_delta_deg(prev_bearing, step.bearing_deg);
        let same_street = !step.is_connector && step.street_name == cur_street;
        let is_significant_turn = delta.abs() >= 32.0;

        if cur_len_m > 0.0 && (!same_street || is_significant_turn) && !step.is_connector {
            let split_idx = find_shape_idx(step.from, cur_begin_idx);
            push_maneuver(
                &mut rich,
                &mut text_list,
                cur_dir,
                &cur_street,
                cur_begin_idx,
                split_idx,
                cur_len_m,
                cur_time_s,
            );
            cur_dir = turn_direction_from_delta(delta);
            cur_street = step.street_name.clone();
            cur_begin_idx = split_idx;
            cur_len_m = 0.0;
            cur_time_s = 0.0;
        }

        cur_len_m += step.length_m;
        cur_time_s += step.duration_s;
        prev_bearing = step.bearing_deg;
    }

    if let Some(last_step) = steps.last() {
        let end_idx = find_shape_idx(last_step.to, cur_begin_idx);
        push_maneuver(
            &mut rich,
            &mut text_list,
            cur_dir,
            &cur_street,
            cur_begin_idx,
            end_idx,
            cur_len_m,
            cur_time_s,
        );
    }

    let (arr_lat, arr_lon) = points[max_idx];
    text_list.push("Arrive at destination".to_string());
    rich.push(RouteManeuver {
        index: rich.len(),
        direction: TurnDirection::Arrive,
        instruction: "Arrive at destination".to_string(),
        street_name: None,
        lat: arr_lat,
        lon: arr_lon,
        begin_shape_index: max_idx,
        end_shape_index: max_idx,
        length_m: 0.0,
        time_s: 0.0,
        recommended_turn_speed_kph: TurnDirection::Arrive.safe_turn_speed_kph(vehicle),
    });

    (text_list, rich)
}

fn format_instruction(dir: TurnDirection, street: &str) -> String {
    let clean = street.trim();
    let has_name = !clean.is_empty() && clean != "Connector";
    match dir {
        TurnDirection::Depart => {
            if has_name {
                format!("Head out on {clean}")
            } else {
                "Head out".to_string()
            }
        }
        TurnDirection::Arrive => "Arrive at destination".to_string(),
        _ => {
            let verb = match dir {
                TurnDirection::Straight => "Continue straight",
                TurnDirection::SlightLeft => "Keep left",
                TurnDirection::Left => "Turn left",
                TurnDirection::SharpLeft => "Make a sharp left",
                TurnDirection::SlightRight => "Keep right",
                TurnDirection::Right => "Turn right",
                TurnDirection::SharpRight => "Make a sharp right",
                TurnDirection::UTurnLeft | TurnDirection::UTurnRight => "Make a U-turn",
                TurnDirection::Roundabout => "Enter roundabout",
                TurnDirection::Merge => "Merge",
                TurnDirection::RampLeft => "Take the left exit",
                TurnDirection::RampRight => "Take the right exit",
                TurnDirection::Depart | TurnDirection::Arrive => "Continue",
            };
            if has_name {
                format!("{verb} onto {clean}")
            } else {
                verb.to_string()
            }
        }
    }
}

fn signed_turn_delta_deg(prev_bearing: f64, next_bearing: f64) -> f64 {
    let mut delta = next_bearing - prev_bearing;
    while delta > 180.0 {
        delta -= 360.0;
    }
    while delta < -180.0 {
        delta += 360.0;
    }
    delta
}

fn turn_direction_from_delta(delta: f64) -> TurnDirection {
    if delta >= 145.0 {
        TurnDirection::UTurnRight
    } else if delta <= -145.0 {
        TurnDirection::UTurnLeft
    } else if delta >= 110.0 {
        TurnDirection::SharpRight
    } else if delta <= -110.0 {
        TurnDirection::SharpLeft
    } else if delta >= 45.0 {
        TurnDirection::Right
    } else if delta <= -45.0 {
        TurnDirection::Left
    } else if delta >= 22.0 {
        TurnDirection::SlightRight
    } else if delta <= -22.0 {
        TurnDirection::SlightLeft
    } else {
        TurnDirection::Straight
    }
}

fn class_speed_mps(highway_class: &str, vehicle: VehicleProfile) -> f64 {
    let kph = match vehicle {
        VehicleProfile::Walk => 5.0,
        VehicleProfile::Run => 10.5,
        VehicleProfile::Car => match highway_class {
            "motorway" => 80.0,
            "trunk" | "motorway_link" => 65.0,
            "primary" | "trunk_link" => 50.0,
            "secondary" | "primary_link" => 40.0,
            "tertiary" | "secondary_link" => 32.0,
            "residential" | "unclassified" => 24.0,
            "living_street" | "service" => 15.0,
            "track" => 12.0,
            _ => 28.0,
        },
        VehicleProfile::TwoWheeler => match highway_class {
            "motorway" => 65.0,
            "trunk" | "motorway_link" => 55.0,
            "primary" | "trunk_link" => 44.0,
            "secondary" | "primary_link" => 38.0,
            "tertiary" | "secondary_link" => 32.0,
            "residential" | "unclassified" => 26.0,
            "living_street" | "service" => 18.0,
            "track" => 15.0,
            _ => 30.0,
        },
    };
    kph / 3.6
}

fn max_heuristic_speed_mps(vehicle: VehicleProfile) -> f64 {
    match vehicle {
        VehicleProfile::Walk => 5.5 / 3.6,
        VehicleProfile::Run => 11.5 / 3.6,
        VehicleProfile::Car => 85.0 / 3.6,
        VehicleProfile::TwoWheeler => 70.0 / 3.6,
    }
}

fn vehicle_fallback_speed_mps(vehicle: VehicleProfile) -> f64 {
    match vehicle {
        VehicleProfile::Walk => 4.8 / 3.6,
        VehicleProfile::Run => 10.0 / 3.6,
        VehicleProfile::Car => 26.0 / 3.6,
        VehicleProfile::TwoWheeler => 29.0 / 3.6,
    }
}

fn is_unpaved_surface(surface: Option<&str>, highway_class: &str) -> bool {
    if highway_class == "track" {
        return true;
    }
    matches!(
        surface.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("unpaved" | "gravel" | "dirt" | "earth" | "ground" | "sand" | "mud" | "grass")
    )
}

fn is_excluded_point(
    lat: f64,
    lon: f64,
    exclude_locations: &[(f64, f64)],
    exclude_polygons: &[Vec<[f64; 2]>],
) -> bool {
    if exclude_locations
        .iter()
        .any(|&(ex_lat, ex_lon)| haversine_m(lat, lon, ex_lat, ex_lon) <= EXCLUDE_POINT_RADIUS_M)
    {
        return true;
    }
    exclude_polygons
        .iter()
        .any(|ring| point_in_lon_lat_ring(lat, lon, ring))
}

fn point_in_lon_lat_ring(lat: f64, lon: f64, ring: &[[f64; 2]]) -> bool {
    if ring.len() < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = ring.len() - 1;
    for i in 0..ring.len() {
        let xi = ring[i][0];
        let yi = ring[i][1];
        let xj = ring[j][0];
        let yj = ring[j][1];
        let intersects = (yi > lat) != (yj > lat)
            && lon < ((xj - xi) * (lat - yi)) / (yj - yi + 1e-12) + xi;
        if intersects {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn parse_numeric_way_id(raw: &str) -> Option<i64> {
    raw.rsplit(':').next()?.parse::<i64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(bbox: [f64; 4], roads_version: u64, truncated: bool) -> CachedGraph {
        let vehicle = VehicleProfile::Car;
        CachedGraph { vehicle, bbox, roads_version, truncated, graph: Arc::new(RoadGraph::new()) }
    }

    #[test]
    fn a_cached_graph_is_reused_only_when_it_covers_the_same_roads() {
        let (wide, inside) = ([0.0, 2.0, 0.0, 2.0], [0.5, 1.0, 0.5, 1.0]);
        let mut cache = GraphCache::default();
        cache.insert(entry(wide, 1, false));
        assert!(cache.find(VehicleProfile::Car, inside, 1).is_some());
        assert!(cache.find(VehicleProfile::Walk, inside, 1).is_none());
        assert!(cache.find(VehicleProfile::Car, [0.5, 3.0, 0.5, 1.0], 1).is_none());
        assert!(cache.find(VehicleProfile::Car, inside, 2).is_none(), "roads changed");

        cache.insert(entry(wide, 2, true));
        assert!(cache.find(VehicleProfile::Car, inside, 2).is_none(), "roads were left out");
        assert!(cache.find(VehicleProfile::Car, wide, 2).is_some());
    }
}
