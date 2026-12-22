import { spawn, type ChildProcess } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { startValhallaBridge, type ValhallaBridgeHandle } from './valhalla_bridge';
import { EmbeddedLocationDaemon } from './ts_locationd';
import {
  DEFAULT_INDIA_POIS,
  ensureIndiaPlaceInLocationDb,
  hydrateIndiaQueryPois,
  listPoisFromLocationDb,
  syncLiveOsmAroundPoint,
  upsertPoisIntoLocationDb,
  type BuildingFootprint,
  type MapPoi,
  type OsmSyncResult,
} from './osm_sync';
import {
  hydrateNamedRoadsFromOsmV06,
  hydrateSpatialIntentEntities,
} from './osm_roads_sync';

export interface WireFrame {
  id: string;
  ts: number;
  channel: 'location.sock' | 'agent.sock' | 'board.sock' | 'telemetry_http';
  direction: 'outbound' | 'inbound';
  summary: string;
  payload: unknown;
}

export interface AgentInteractionRecord {
  interaction_id: string;
  alert_id: string;
  op: 'announce' | 'ask';
  kind: string;
  event: string;
  subject_id: string;
  title: string;
  summary: string;
  spoken_brief: string;
  options?: string[];
  status: 'pending' | 'withdrawn' | 'resolved';
  withdraw_reason?: string;
  resolution_outcome?: string;
  received_at: number;
  expires_at?: number;
  payload: Record<string, unknown>;
}

export interface CallContextWire {
  episode_id: string;
  turn_id: string;
  origin_ref: string;
  caller: 'admin' | 'owner_typed' | 'guest' | 'unauthorized' | 'unknown';
  voice_band: string;
  authorization: 'preapproved' | 'review';
  tainted: boolean;
}

export class SaiyUdsHost {
  readonly runtimeDir: string;
  readonly dbPath: string;
  readonly locationSockPath: string;
  readonly agentSockPath: string;
  readonly boardSockPath: string;
  readonly httpPort: number;
  readonly bearerToken: string;

  private valhalla: ValhallaBridgeHandle | null = null;
  private locationdProc: ChildProcess | null = null;
  private embeddedDaemon: EmbeddedLocationDaemon | null = null;
  private agentServer: net.Server | null = null;
  private boardServer: net.Server | null = null;

  public agentCard: Record<string, unknown> | null = null;
  public agentOfferReceived = false;
  public boardState: Record<string, unknown> = {};
  public interactions: AgentInteractionRecord[] = [];
  public wireLog: WireFrame[] = [];
  public activeRoute: Record<string, unknown> | null = null;
  public currentPin: { lat: number; lon: number; label: string } = {
    lat: 19.0178,
    lon: 72.8478,
    label: 'Dadar / South-Central Mumbai',
  };
  public mapPois: MapPoi[] = [];
  public mapBuildings: BuildingFootprint[] = [];
  public lastOsmNote = 'All-India OpenStreetMap (live OSM v0.6 + SQLite H3)';
  public simulatedRain = false;
  public lastTelemetryTsMs = Date.now();
  private lastAcceptedFix: { lat: number; lon: number } | null = null;

  private readonly persistedPinPath = path.join(os.tmpdir(), 'saiy_workbench_last_pin.json');

  constructor() {
    const suffix = `${process.pid}_${Date.now().toString(36)}`;
    this.runtimeDir = path.join(os.tmpdir(), `saiy_workbench_${suffix}`);
    this.dbPath = path.join(this.runtimeDir, 'location.db');
    this.locationSockPath = path.join(this.runtimeDir, 'location.sock');
    this.agentSockPath = path.join(this.runtimeDir, 'agent.sock');
    this.boardSockPath = path.join(this.runtimeDir, 'board.sock');
    this.httpPort = 18765 + (process.pid % 1000);
    this.bearerToken = process.env.LOCATION_BEARER_TOKEN || 'CHANGE_ME_STRONG_SECRET';
    try {
      if (fs.existsSync(this.persistedPinPath)) {
        const saved = JSON.parse(fs.readFileSync(this.persistedPinPath, 'utf8')) as {
          lat?: number;
          lon?: number;
          label?: string;
        };
        if (
          typeof saved.lat === 'number' &&
          typeof saved.lon === 'number' &&
          Number.isFinite(saved.lat) &&
          Number.isFinite(saved.lon)
        ) {
          this.currentPin = {
            lat: saved.lat,
            lon: saved.lon,
            label: saved.label?.trim() || `${saved.lat.toFixed(5)}, ${saved.lon.toFixed(5)}`,
          };
        }
      }
    } catch {
      // Keep default pin if persisted pin file is unreadable.
    }
  }

  private pushWire(
    channel: WireFrame['channel'],
    direction: WireFrame['direction'],
    summary: string,
    payload: unknown,
  ) {
    this.wireLog.unshift({
      id: crypto.randomUUID(),
      ts: Date.now(),
      channel,
      direction,
      summary,
      payload,
    });
    if (this.wireLog.length > 80) {
      this.wireLog.length = 80;
    }
  }

  async start(): Promise<void> {
    fs.mkdirSync(this.runtimeDir, { recursive: true, mode: 0o750 });

    // 1. Start local Valhalla -> OSRM bridge.
    this.valhalla = await startValhallaBridge();

    // 2. Start real Saiy agent.sock & board.sock Unix domain socket servers.
    await this.startAgentSockServer();
    await this.startBoardSockServer();

    // 3. Write standalone config.toml with [saiy] enabled = true for the real Rust locationd binary.
    const configPath = path.join(this.runtimeDir, 'config.toml');
    const configToml = `
[runtime]
worker_threads = 2
db_path = "${this.dbPath.replace(/\\/g, '\\\\')}"
valhalla_url = "${this.valhalla.url}"
valhalla_timeout_ms = 4500
default_vehicle = "two_wheeler"

[server]
bind_addr = "127.0.0.1:${this.httpPort}"
bearer_token = "${this.bearerToken}"

[radar]
max_gps_accuracy_m = 75.0
corridor_lookahead_m = 1500.0
corridor_width_m = 250.0
free_roam_cone_deg = 30.0
free_roam_lookahead_m = 1000.0
habit_confidence_threshold = 0.75
poi_cooldown_min = 45

[events]
ring_buffer_capacity = 100
webhook_url = ""

[feeds]
traffic_provider = "noop"
weather_aqi_enabled = false
rain_flood_threshold_mm_hr = 10.0

[enrichment]
provider = "noop"

[geocoding]
provider = "noop"

[saiy]
enabled = true
runtime_dir = "${this.runtimeDir.replace(/\\/g, '\\\\')}"
socket_name = "location.sock"
pid_file = "location.pid"
agent_socket = "agent.sock"
board_socket = "board.sock"
queue_capacity = 1000
`;
    fs.writeFileSync(configPath, configToml, 'utf8');

    // 4. Spawn the compiled Rust locationd binary when available; otherwise boot the
    //    embedded TypeScript locationd daemon over the same real Unix domain sockets.
    const candidateBins = [
      process.env.LOCATIOND_BIN?.trim(),
      path.resolve(process.cwd(), 'target/release/locationd'),
      path.resolve(process.cwd(), 'target/debug/locationd'),
    ].filter((p): p is string => Boolean(p));
    const binPath = candidateBins.find((p) => fs.existsSync(p));
    if (binPath) {
      this.locationdProc = spawn(binPath, ['--config', configPath], {
        env: { ...process.env, RUST_LOG: 'info' },
        stdio: ['ignore', 'pipe', 'pipe'],
      });

      this.locationdProc.stderr?.on('data', (chunk: Buffer) => {
        const msg = chunk.toString('utf8').trim();
        if (msg) console.error(`[locationd] ${msg}`);
      });
      this.locationdProc.stdout?.on('data', (chunk: Buffer) => {
        const msg = chunk.toString('utf8').trim();
        if (msg) console.log(`[locationd] ${msg}`);
      });

      // 5. Wait until location.sock is bound and healthy.
      await this.waitForSocket(this.locationSockPath, 10_000);
    } else {
      console.log(
        `[SaiyUdsHost] Rust binary not found (checked: ${candidateBins.join(', ')}); starting embedded TypeScript locationd over UDS`,
      );
      this.embeddedDaemon = new EmbeddedLocationDaemon({
        dbPath: this.dbPath,
        locationSockPath: this.locationSockPath,
        agentSockPath: this.agentSockPath,
        boardSockPath: this.boardSockPath,
        httpPort: this.httpPort,
        bearerToken: this.bearerToken,
        valhallaUrl: this.valhalla.url,
      });
      await this.embeddedDaemon.start();
    }

    // 6. Perform real Saiy agent.describe handshake over location.sock.
    const describeReply = await this.sendLocationSock({ op: 'agent.describe', v: 1 });
    if (describeReply.ok && describeReply.card && typeof describeReply.card === 'object') {
      this.agentCard = describeReply.card as Record<string, unknown>;
    }

    // 7. Seed all-India hub POIs into locationd's real SQLite DB and set initial drop-in fix.
    upsertPoisIntoLocationDb(this.dbPath, DEFAULT_INDIA_POIS);
    this.mapPois = listPoisFromLocationDb(this.dbPath, 160, this.currentPin);

    await this.sendTelemetry({
      lat: this.currentPin.lat,
      lon: this.currentPin.lon,
      speed_mps: 0,
      heading_deg: 0,
      accuracy_m: 6,
      vehicle_hint: 'two_wheeler',
    });

    // Kick off non-blocking live OSM v0.6 building, POI, and named-road fetch around initial pin.
    void syncLiveOsmAroundPoint(this.dbPath, this.currentPin.lat, this.currentPin.lon)
      .then((sync) => {
        this.mapPois = sync.pois;
        this.mapBuildings = sync.buildings;
        this.lastOsmNote = sync.note;
      })
      .catch(() => {
        // Keep seeded POIs if initial live sync fails.
      });
    void hydrateNamedRoadsFromOsmV06(this.dbPath, this.currentPin.lat, this.currentPin.lon, 0.004);

    console.log(
      `[SaiyUdsHost] locationd ready | location.sock=${this.locationSockPath} | http=127.0.0.1:${this.httpPort}`,
    );
  }

  private async waitForSocket(sockPath: string, timeoutMs: number): Promise<void> {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      if (fs.existsSync(sockPath)) {
        try {
          await new Promise<void>((resolve, reject) => {
            const client = net.createConnection(sockPath, () => {
              client.end();
              resolve();
            });
            client.on('error', reject);
          });
          return;
        } catch {
          // Keep polling until accepting connections.
        }
      }
      await new Promise((r) => setTimeout(r, 120));
    }
    throw new Error(`Timed out waiting for locationd socket at ${sockPath}`);
  }

  private async startAgentSockServer(): Promise<void> {
    if (fs.existsSync(this.agentSockPath)) fs.unlinkSync(this.agentSockPath);

    this.agentServer = net.createServer((socket) => {
      let buf = '';
      socket.on('data', (chunk) => {
        buf += chunk.toString('utf8');
        let idx = buf.indexOf('\n');
        while (idx !== -1) {
          const line = buf.slice(0, idx).trim();
          buf = buf.slice(idx + 1);
          idx = buf.indexOf('\n');
          if (!line) continue;

          try {
            const msg = JSON.parse(line) as Record<string, unknown>;
            this.handleAgentSockMessage(msg);
            socket.write(`${JSON.stringify({ ok: true, accepted: true })}\n`);
          } catch {
            socket.write(
              `${JSON.stringify({ ok: false, retryable: false, error: 'invalid JSON' })}\n`,
            );
          }
        }
      });
    });

    await new Promise<void>((resolve) =>
      this.agentServer!.listen(this.agentSockPath, () => resolve()),
    );
    fs.chmodSync(this.agentSockPath, 0o600);
  }

  private handleAgentSockMessage(msg: Record<string, unknown>) {
    const op = String(msg.op ?? 'unknown');
    if (op === 'agent_offer') {
      this.agentOfferReceived = true;
      this.pushWire('agent.sock', 'inbound', 'agent_offer (location)', msg);
      return;
    }

    if (op === 'withdraw_interaction') {
      const interactionId = String(msg.interaction_id ?? '');
      const reason = String(msg.reason ?? 'withdrawn');
      this.pushWire('agent.sock', 'inbound', `withdraw_interaction (${reason})`, msg);
      for (const item of this.interactions) {
        if (
          (item.interaction_id === interactionId || item.alert_id === interactionId) &&
          item.status === 'pending'
        ) {
          item.status = 'withdrawn';
          item.withdraw_reason = reason;
        }
      }
      return;
    }

    if (op === 'announce' || op === 'ask') {
      const interactionId = String(msg.interaction_id ?? crypto.randomUUID());
      const payload =
        msg.payload && typeof msg.payload === 'object'
          ? (msg.payload as Record<string, unknown>)
          : {};
      const alertId = String(payload.alert_id ?? interactionId);
      const event = String(msg.event ?? 'LOCATION_EVENT');
      this.pushWire('agent.sock', 'inbound', `${op} · ${event}`, msg);

      const exists = this.interactions.some((i) => i.interaction_id === interactionId);
      if (!exists) {
        this.interactions.unshift({
          interaction_id: interactionId,
          alert_id: alertId,
          op,
          kind: String(msg.kind ?? 'notice'),
          event,
          subject_id: String(msg.subject_id ?? ''),
          title: String(msg.title ?? event),
          summary: String(msg.summary ?? ''),
          spoken_brief: String(payload.spoken_brief ?? msg.summary ?? ''),
          options: Array.isArray(payload.options)
            ? payload.options.map((x) => String(x))
            : undefined,
          status: 'pending',
          received_at: Date.now(),
          expires_at: typeof payload.expires_at === 'number' ? payload.expires_at : undefined,
          payload,
        });
        if (this.interactions.length > 60) this.interactions.length = 60;
      }
    }
  }

  private async startBoardSockServer(): Promise<void> {
    if (fs.existsSync(this.boardSockPath)) fs.unlinkSync(this.boardSockPath);

    this.boardServer = net.createServer((socket) => {
      let buf = '';
      socket.on('data', (chunk) => {
        buf += chunk.toString('utf8');
        let idx = buf.indexOf('\n');
        while (idx !== -1) {
          const line = buf.slice(0, idx).trim();
          buf = buf.slice(idx + 1);
          idx = buf.indexOf('\n');
          if (!line) continue;

          try {
            const msg = JSON.parse(line) as Record<string, unknown>;
            if (msg.op === 'board.set_many' && msg.values && typeof msg.values === 'object') {
              this.boardState = {
                ...(msg.values as Record<string, unknown>),
                _namespace: msg.namespace ?? 'location',
                _received_at: Date.now(),
              };
              this.pushWire(
                'board.sock',
                'inbound',
                `board.set_many (${String((msg.values as Record<string, unknown>).motion_state ?? 'update')})`,
                msg,
              );
            }
            socket.write(`${JSON.stringify({ ok: true })}\n`);
          } catch {
            socket.write(`${JSON.stringify({ ok: false })}\n`);
          }
        }
      });
    });

    await new Promise<void>((resolve) =>
      this.boardServer!.listen(this.boardSockPath, () => resolve()),
    );
    fs.chmodSync(this.boardSockPath, 0o600);
  }

  async sendLocationSock(request: Record<string, unknown>): Promise<Record<string, unknown>> {
    const label =
      request.op === 'agent.call'
        ? `agent.call · ${String(request.tool ?? '')}`
        : String(request.op ?? 'req');
    this.pushWire('location.sock', 'outbound', label, request);

    const reply = await new Promise<Record<string, unknown>>((resolve, reject) => {
      const client = net.createConnection(this.locationSockPath);
      let buf = '';
      const timer = setTimeout(() => {
        client.destroy();
        reject(new Error('Timed out waiting for reply on location.sock'));
      }, 15_000);

      client.on('connect', () => {
        client.write(`${JSON.stringify(request)}\n`);
      });
      client.on('data', (chunk) => {
        buf += chunk.toString('utf8');
        const idx = buf.indexOf('\n');
        if (idx !== -1) {
          clearTimeout(timer);
          const line = buf.slice(0, idx).trim();
          client.end();
          try {
            resolve(JSON.parse(line) as Record<string, unknown>);
          } catch (err) {
            reject(err);
          }
        }
      });
      client.on('error', (err) => {
        clearTimeout(timer);
        reject(err);
      });
    });

    this.pushWire(
      'location.sock',
      'inbound',
      `${label} -> ${reply.ok ? 'ok' : String(reply.error_code ?? 'error')}`,
      reply,
    );
    return reply;
  }

  async callTool(
    tool: 'execute' | 'memory' | 'watch' | 'snapshot' | 'resolve_alert',
    args: Record<string, unknown>,
    ctx?: Partial<CallContextWire>,
    requestId?: string,
  ): Promise<Record<string, unknown>> {
    const reqId = requestId || `req_${crypto.randomUUID().slice(0, 12)}`;
    const context: CallContextWire = {
      episode_id: ctx?.episode_id ?? 'workbench',
      turn_id: ctx?.turn_id ?? `turn_${Date.now()}`,
      origin_ref: ctx?.origin_ref ?? 'ui/workbench',
      caller: ctx?.caller ?? 'owner_typed',
      voice_band: ctx?.voice_band ?? '',
      authorization: ctx?.authorization ?? 'preapproved',
      tainted: ctx?.tainted ?? false,
    };

    // Auto-resolve any Indian place names, via-roads, or regional 60-180 km POI queries into SQLite before execute.
    if (tool === 'execute') {
      if (
        typeof args.destination === 'string' &&
        args.destination.trim() &&
        !/^(round[\s_]?trip|loop|back here|here|origin|start|same|current location|my location|return)$/i.test(
          args.destination.trim(),
        )
      ) {
        await ensureIndiaPlaceInLocationDb(this.dbPath, args.destination, this.currentPin);
      }
      if (typeof args.origin === 'string' && args.origin.trim()) {
        await ensureIndiaPlaceInLocationDb(this.dbPath, args.origin, this.currentPin);
      }
      await hydrateSpatialIntentEntities(this.dbPath, args, this.currentPin);
      if (args.action === 'search_nearby' || args.action === 'search_corridor') {
        const q = typeof args.query === 'string' ? args.query : undefined;
        const cat = typeof args.category === 'string' ? args.category : undefined;
        if (q || cat) {
          const added = await hydrateIndiaQueryPois(
            this.dbPath,
            this.currentPin.lat,
            this.currentPin.lon,
            q,
            cat,
          );
          if (added > 0) {
            this.mapPois = listPoisFromLocationDb(this.dbPath, 160, this.currentPin);
          }
        }
      }
      if (Array.isArray(args.stops) && args.stops.length > 0) {
        const stopHydrations = args.stops
          .filter((s): s is Record<string, unknown> => Boolean(s && typeof s === 'object'))
          .slice(0, 5)
          .map(async (stop) => {
            const sq = typeof stop.query === 'string' ? stop.query.trim() : undefined;
            const sc = typeof stop.category === 'string' ? stop.category.trim() : undefined;
            if (!sq && !sc) return 0;
            const tasks: Array<Promise<number>> = [
              hydrateIndiaQueryPois(
                this.dbPath,
                this.currentPin.lat,
                this.currentPin.lon,
                sq,
                sc,
              ),
            ];
            // Also geocode named roads/localities/via-stops (e.g. "Ashok Nagar, Road Number 1") locally near current pin.
            if (sq) {
              tasks.push(
                ensureIndiaPlaceInLocationDb(this.dbPath, sq, this.currentPin).then((ok) =>
                  ok ? 1 : 0,
                ),
              );
            }
            const res = await Promise.all(tasks);
            return res.reduce((a, b) => a + b, 0);
          });
        const counts = await Promise.all(stopHydrations);
        if (counts.some((n) => n > 0)) {
          this.mapPois = listPoisFromLocationDb(this.dbPath, 160, this.currentPin);
        }
      }
    }

    const reply = await this.sendLocationSock({
      op: 'agent.call',
      v: 1,
      request_id: reqId,
      tool,
      args,
      context,
    });

    if (
      reply.ok &&
      tool === 'execute' &&
      reply.result &&
      typeof reply.result === 'object' &&
      (reply.result as Record<string, unknown>).encoded_polyline6
    ) {
      this.activeRoute = reply.result as Record<string, unknown>;
    }

    if (reply.ok && tool === 'resolve_alert') {
      const alertId = String(args.alert_id ?? '');
      const outcome = String(args.outcome ?? '');
      for (const item of this.interactions) {
        if (item.alert_id === alertId || item.interaction_id === alertId) {
          item.status = 'resolved';
          item.resolution_outcome = outcome;
        }
      }
      const resObj = reply.result as Record<string, unknown> | undefined;
      if (resObj?.updated_route && typeof resObj.updated_route === 'object') {
        this.activeRoute = resObj.updated_route as Record<string, unknown>;
      }
    }

    return reply;
  }

  async sendTelemetry(params: {
    lat: number;
    lon: number;
    speed_mps: number;
    heading_deg: number;
    accuracy_m?: number;
    vehicle_hint?: string;
    ts_unix_ms?: number;
  }): Promise<Record<string, unknown>> {
    const now = Date.now();
    let minGapMs = 1000;
    if (this.lastAcceptedFix) {
      const distM = haversineMeters(
        this.lastAcceptedFix.lat,
        this.lastAcceptedFix.lon,
        params.lat,
        params.lon,
      );
      const refSpeedMps = params.speed_mps > 1 ? Math.min(params.speed_mps, 35) : 20;
      minGapMs = Math.max(1000, Math.ceil((distM / refSpeedMps) * 1000));
    }
    const ts =
      params.ts_unix_ms && params.ts_unix_ms >= this.lastTelemetryTsMs + minGapMs
        ? params.ts_unix_ms
        : Math.max(now, this.lastTelemetryTsMs + minGapMs);
    this.lastTelemetryTsMs = ts;

    const fix = {
      device_id: 'workbench-phone',
      ts_unix_ms: ts,
      lat: params.lat,
      lon: params.lon,
      accuracy_m: params.accuracy_m ?? 6.0,
      speed_mps: params.speed_mps,
      heading_deg: params.heading_deg,
      vehicle_hint: params.vehicle_hint ?? 'two_wheeler',
    };

    this.pushWire(
      'telemetry_http',
      'outbound',
      `POST /v1/telemetry (${(params.speed_mps * 3.6).toFixed(0)} km/h)`,
      fix,
    );

    const res = await fetch(`http://127.0.0.1:${this.httpPort}/v1/telemetry`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Authorization: `Bearer ${this.bearerToken}`,
      },
      body: JSON.stringify(fix),
    });
    const data = (await res.json()) as Record<string, unknown>;
    if (data.ok && Number(data.accepted ?? 0) > 0) {
      this.lastAcceptedFix = { lat: params.lat, lon: params.lon };
    }
    return data;
  }

  async dropPin(lat: number, lon: number, label?: string, syncOsm = true): Promise<OsmSyncResult | null> {
    this.currentPin = {
      lat,
      lon,
      label: label?.trim() || `${lat.toFixed(5)}, ${lon.toFixed(5)}`,
    };
    try {
      fs.writeFileSync(this.persistedPinPath, JSON.stringify(this.currentPin), 'utf8');
    } catch {
      // Ignore temp pin persistence errors.
    }

    await this.sendTelemetry({
      lat,
      lon,
      speed_mps: 0,
      heading_deg: 0,
      accuracy_m: 5,
      vehicle_hint: 'two_wheeler',
    });

    if (!syncOsm) {
      return null;
    }

    const sync = await syncLiveOsmAroundPoint(this.dbPath, lat, lon);
    void hydrateNamedRoadsFromOsmV06(this.dbPath, lat, lon, 0.004);
    this.mapPois = sync.pois;
    this.mapBuildings = sync.buildings;
    this.lastOsmNote = sync.note;
    return sync;
  }

  async getSnapshot(): Promise<Record<string, unknown>> {
    const reply = await this.callTool('snapshot', {});
    return (reply.result as Record<string, unknown>) ?? {};
  }

  async getMemoryAndWatches(): Promise<{
    entries: unknown[];
    geofences: unknown[];
    watches: unknown[];
  }> {
    const [memReply, watchReply] = await Promise.all([
      this.callTool('memory', { op: 'list' }, { authorization: 'review' }),
      this.callTool('watch', { op: 'list' }),
    ]);
    const memRes = (memReply.result as Record<string, unknown>) ?? {};
    const watchRes = (watchReply.result as Record<string, unknown>) ?? {};
    return {
      entries: Array.isArray(memRes.entries) ? memRes.entries : [],
      geofences: Array.isArray(memRes.geofences) ? memRes.geofences : [],
      watches: Array.isArray(watchRes.watches) ? watchRes.watches : [],
    };
  }

  async stop(): Promise<void> {
    if (this.embeddedDaemon) {
      await this.embeddedDaemon.stop();
      this.embeddedDaemon = null;
    }
    if (this.locationdProc && !this.locationdProc.killed) {
      this.locationdProc.kill('SIGTERM');
      this.locationdProc = null;
    }
    if (this.agentServer) {
      this.agentServer.close();
      this.agentServer = null;
    }
    if (this.boardServer) {
      this.boardServer.close();
      this.boardServer = null;
    }
    if (this.valhalla) {
      await this.valhalla.close();
      this.valhalla = null;
    }
    try {
      fs.rmSync(this.runtimeDir, { recursive: true, force: true });
    } catch {
      // Ignore cleanup errors on exit.
    }
  }
}

function haversineMeters(lat1: number, lon1: number, lat2: number, lon2: number): number {
  const R = 6_371_000;
  const dLat = ((lat2 - lat1) * Math.PI) / 180;
  const dLon = ((lon2 - lon1) * Math.PI) / 180;
  const r1 = (lat1 * Math.PI) / 180;
  const r2 = (lat2 * Math.PI) / 180;
  const a =
    Math.sin(dLat / 2) * Math.sin(dLat / 2) +
    Math.cos(r1) * Math.cos(r2) * Math.sin(dLon / 2) * Math.sin(dLon / 2);
  return 2 * R * Math.atan2(Math.sqrt(a), Math.sqrt(Math.max(0, 1 - a)));
}

