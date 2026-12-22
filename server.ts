import express from 'express';
import path from 'node:path';
import { createServer as createViteServer } from 'vite';
import { GeminiConversationAgent } from './server/gemini_agent';
import { SaiyUdsHost, type CallContextWire } from './server/uds_host';

const PORT = Number(process.env.PORT) || 3000;

async function main() {
  const app = express();
  app.use(express.json({ limit: '1mb' }));

  const host = new SaiyUdsHost();
  const agent = new GeminiConversationAgent();
  await host.start();

  const cleanup = async () => {
    await host.stop();
    process.exit(0);
  };
  process.on('SIGINT', cleanup);
  process.on('SIGTERM', cleanup);

  app.get('/api/state', async (_req, res) => {
    try {
      const [snapshot, memWatch] = await Promise.all([
        host.getSnapshot(),
        host.getMemoryAndWatches(),
      ]);
      res.json({
        ok: true,
        runtime: {
          locationSock: host.locationSockPath,
          agentSock: host.agentSockPath,
          boardSock: host.boardSockPath,
          httpPort: host.httpPort,
          agentOfferReceived: host.agentOfferReceived,
          geminiConfigured: Boolean(process.env.GEMINI_API_KEY?.trim()),
        },
        agentCard: host.agentCard,
        snapshot,
        boardState: host.boardState,
        interactions: host.interactions,
        activeRoute: host.activeRoute,
        memory: memWatch.entries,
        geofences: memWatch.geofences,
        watches: memWatch.watches,
        currentPin: host.currentPin,
        mapPois: host.mapPois,
        mapBuildings: host.mapBuildings,
        lastOsmNote: host.lastOsmNote,
        simulatedRain: host.simulatedRain,
        wireLog: host.wireLog.slice(0, 40),
      });
    } catch (err) {
      res.status(500).json({
        ok: false,
        error: err instanceof Error ? err.message : String(err),
      });
    }
  });

  app.post('/api/chat', async (req, res) => {
    const message = typeof req.body?.message === 'string' ? req.body.message.trim() : '';
    const callContext = req.body?.context as Partial<CallContextWire> | undefined;
    const requestedModel = typeof req.body?.model === 'string' ? req.body.model : undefined;
    if (!message) {
      res.status(400).json({ ok: false, error: 'Message is required.' });
      return;
    }
    try {
      const result = await agent.runTurn(message, host, callContext, requestedModel);
      res.json({ ok: true, ...result });
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      res.status(500).json({ ok: false, error: msg });
    }
  });

  app.post('/api/location/drop-pin', async (req, res) => {
    const lat = Number(req.body?.lat);
    const lon = Number(req.body?.lon);
    const label = typeof req.body?.label === 'string' ? req.body.label : undefined;
    const syncOsm = req.body?.syncOsm !== false;

    if (!Number.isFinite(lat) || !Number.isFinite(lon) || lat < -90 || lat > 90 || lon < -180 || lon > 180) {
      res.status(400).json({ ok: false, error: 'Valid latitude (-90..90) and longitude (-180..180) are required.' });
      return;
    }

    try {
      const syncResult = await host.dropPin(lat, lon, label, syncOsm);
      const snapshot = await host.getSnapshot();
      res.json({
        ok: true,
        currentPin: host.currentPin,
        sync: syncResult,
        snapshot,
      });
    } catch (err) {
      res.status(500).json({
        ok: false,
        error: err instanceof Error ? err.message : String(err),
      });
    }
  });

  app.post('/api/telemetry', async (req, res) => {
    const lat = Number(req.body?.lat);
    const lon = Number(req.body?.lon);
    const speed_mps = Number(req.body?.speed_mps ?? 0);
    const heading_deg = Number(req.body?.heading_deg ?? 0);
    const vehicle_hint = typeof req.body?.vehicle_hint === 'string' ? req.body.vehicle_hint : 'two_wheeler';

    if (!Number.isFinite(lat) || !Number.isFinite(lon)) {
      res.status(400).json({ ok: false, error: 'Valid lat/lon required for telemetry.' });
      return;
    }

    try {
      const ingest = await host.sendTelemetry({
        lat,
        lon,
        speed_mps: Number.isFinite(speed_mps) ? speed_mps : 0,
        heading_deg: Number.isFinite(heading_deg) ? heading_deg : 0,
        vehicle_hint,
      });
      // Give the Rust radar actor a brief tick to evaluate turns/corridors/board updates.
      await new Promise((r) => setTimeout(r, 80));
      const snapshot = await host.getSnapshot();
      res.json({
        ok: true,
        ingest,
        snapshot,
        interactions: host.interactions,
        boardState: host.boardState,
      });
    } catch (err) {
      res.status(500).json({
        ok: false,
        error: err instanceof Error ? err.message : String(err),
      });
    }
  });

  app.post('/api/tool', async (req, res) => {
    const tool = req.body?.tool;
    const args = req.body?.args && typeof req.body.args === 'object' ? req.body.args : {};
    const context = req.body?.context as Partial<CallContextWire> | undefined;
    if (!['execute', 'memory', 'watch', 'snapshot', 'resolve_alert'].includes(tool)) {
      res.status(400).json({ ok: false, error: 'Invalid tool name.' });
      return;
    }
    try {
      const reply = await host.callTool(tool, args, context);
      res.json(reply);
    } catch (err) {
      res.status(500).json({
        ok: false,
        error: err instanceof Error ? err.message : String(err),
      });
    }
  });

  app.post('/api/alerts/:alertId/resolve', async (req, res) => {
    const alertId = req.params.alertId;
    const outcome = req.body?.outcome;
    const user_text = typeof req.body?.user_text === 'string' ? req.body.user_text : undefined;
    if (!['approved', 'rejected', 'ignored', 'expired'].includes(outcome)) {
      res.status(400).json({ ok: false, error: 'Invalid outcome.' });
      return;
    }
    try {
      const reply = await host.callTool('resolve_alert', {
        alert_id: alertId,
        outcome,
        user_text,
      });
      res.json(reply);
    } catch (err) {
      res.status(500).json({
        ok: false,
        error: err instanceof Error ? err.message : String(err),
      });
    }
  });

  app.post('/api/reset', async (_req, res) => {
    agent.reset();
    host.activeRoute = null;
    host.interactions = [];
    host.wireLog = [];
    res.json({ ok: true });
  });

  if (process.env.NODE_ENV === 'production') {
    const distDir = path.resolve(process.cwd(), 'dist');
    app.use(express.static(distDir));
    app.get('*', (_req, res) => {
      res.sendFile(path.join(distDir, 'index.html'));
    });
  } else {
    const vite = await createViteServer({
      server: { middlewareMode: true, hmr: false },
      appType: 'spa',
    });
    app.use(vite.middlewares);
  }

  app.listen(PORT, '0.0.0.0', () => {
    console.log(`[workbench] TypeScript Saiy testbench listening on http://localhost:${PORT}`);
  });
}

main().catch((err) => {
  console.error('[workbench] fatal startup error:', err);
  process.exit(1);
});
