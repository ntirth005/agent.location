import test from 'node:test';
import assert from 'node:assert/strict';
import {
  allowsPersistentWrites,
  computeBrakingEnvelope,
  parseCallContext,
} from './ts_locationd';
import { SaiyUdsHost } from './uds_host';

test('parseCallContext enforces tightening-only authorization rules', () => {
  const ownerPre = parseCallContext({
    caller: 'owner_typed',
    authorization: 'preapproved',
    tainted: false,
  });
  assert.equal(ownerPre.authorization, 'preapproved');
  assert.equal(allowsPersistentWrites(ownerPre), true);

  const ownerReview = parseCallContext({
    caller: 'owner_typed',
    authorization: 'review',
    tainted: false,
  });
  assert.equal(allowsPersistentWrites(ownerReview), false);

  const guestClaimingPreapproved = parseCallContext({
    caller: 'guest',
    authorization: 'preapproved',
    tainted: false,
  });
  assert.equal(guestClaimingPreapproved.authorization, 'review');
  assert.equal(allowsPersistentWrites(guestClaimingPreapproved), false);

  const taintedAdmin = parseCallContext({
    caller: 'admin',
    authorization: 'preapproved',
    tainted: true,
  });
  assert.equal(taintedAdmin.authorization, 'review');
  assert.equal(allowsPersistentWrites(taintedAdmin), false);

  const missingCtx = parseCallContext(undefined);
  assert.equal(missingCtx.caller, 'unauthorized');
  assert.equal(allowsPersistentWrites(missingCtx), false);
});

test('computeBrakingEnvelope increases braking distance on wet roads', () => {
  const dry = computeBrakingEnvelope(15, 20, 80, false, 'two_wheeler');
  const wet = computeBrakingEnvelope(15, 20, 80, true, 'two_wheeler');
  assert.equal(dry.should_slow_down, true);
  assert.equal(wet.should_slow_down, true);
  assert.ok(wet.braking_distance_m > dry.braking_distance_m);
  assert.ok(wet.slow_down_lead_m > dry.slow_down_lead_m);
});

test('SaiyUdsHost boots embedded locationd over real UDS and serves tools', async () => {
  const host = new SaiyUdsHost();
  try {
    await host.start();
    assert.equal(host.agentOfferReceived, true);
    assert.ok(host.agentCard && Array.isArray(host.agentCard.tools));
    assert.equal((host.agentCard.tools as unknown[]).length, 8);

    // Forbidden write under review authorization
    const denied = await host.callTool(
      'memory',
      { op: 'add_avoid_rule', target: 'Andheri Subway', tags: ['waterlogged_rain'], note: 'Floods' },
      { caller: 'owner_typed', authorization: 'review', tainted: false },
    );
    assert.equal(denied.ok, false);
    assert.equal(denied.error_code, 'forbidden');

    // Allowed write under preapproved owner authorization
    const saved = await host.callTool(
      'memory',
      { op: 'add_avoid_rule', target: 'Andheri Subway', tags: ['waterlogged_rain'], note: 'Floods' },
      { caller: 'owner_typed', authorization: 'preapproved', tainted: false },
    );
    assert.equal(saved.ok, true);

    const memWatch = await host.getMemoryAndWatches();
    assert.equal(memWatch.entries.length, 1);

    // Register & list passive watch
    const watchSet = await host.callTool('watch', {
      op: 'set',
      watch_id: 'w1',
      owner_module: 'test',
      categories: ['pharmacy', 'supermarket'],
      max_detour_m: 400,
    });
    assert.equal(watchSet.ok, true);
    const afterWatch = await host.getMemoryAndWatches();
    assert.equal(afterWatch.watches.length, 1);

    // Compute a route to seeded Mumbai destination
    const routeReply = await host.callTool('execute', {
      action: 'route',
      vehicle: 'two_wheeler',
      destination: 'Bandra West',
      start_guidance: true,
    });
    assert.equal(routeReply.ok, true);
    const result = routeReply.result as Record<string, unknown>;
    assert.equal(typeof result.encoded_polyline6, 'string');
    assert.ok((result.encoded_polyline6 as string).length > 10);

    // Verify snapshot & boardState updated
    const snap = await host.getSnapshot();
    assert.equal(snap.destination_label, 'Bandra West');
    assert.equal(typeof host.boardState.motion_state, 'string');
  } finally {
    await host.stop();
  }
});
