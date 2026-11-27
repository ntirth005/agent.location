import test from 'node:test';
import assert from 'node:assert/strict';
import {
  ADVANCED_SPATIAL_PROMPTS,
  bearingDegrees,
  decodePolyline6,
  encodePolyline6,
  haversineMeters,
  sampleAlongPolyline,
} from './polyline';

test('precision-6 polyline encode and decode roundtrip within 1e-5 degrees', () => {
  const input = [
    { lat: 19.076, lon: 72.8777 },
    { lat: 19.0812, lon: 72.879 },
    { lat: 19.0596, lon: 72.8295 },
  ];
  const encoded = encodePolyline6(input);
  const decoded = decodePolyline6(encoded);
  assert.equal(decoded.length, input.length);
  for (let i = 0; i < input.length; i++) {
    assert.ok(Math.abs(decoded[i].lat - input[i].lat) < 1e-5);
    assert.ok(Math.abs(decoded[i].lon - input[i].lon) < 1e-5);
  }
});

test('bearing and haversine calculate northward segment accurately', () => {
  const start = { lat: 19.07, lon: 72.87 };
  const end = { lat: 19.079, lon: 72.87 }; // ~1 km north
  const dist = haversineMeters(start, end);
  assert.ok(dist > 950 && dist < 1050, `expected ~1000m, got ${dist}`);
  const bearing = bearingDegrees(start, end);
  assert.ok(bearing < 1 || bearing > 359, `expected ~0 deg north, got ${bearing}`);
});

test('sampleAlongPolyline interpolates midpoint and clamps boundaries', () => {
  const line = [
    { lat: 19.07, lon: 72.87 },
    { lat: 19.08, lon: 72.87 },
  ];
  const total = haversineMeters(line[0], line[1]);
  const mid = sampleAlongPolyline(line, total / 2);
  assert.ok(mid);
  assert.ok(Math.abs(mid.lat - 19.075) < 1e-4);
  assert.ok(Math.abs(mid.progress - 0.5) < 1e-2);

  const clampedEnd = sampleAlongPolyline(line, total * 5);
  assert.ok(clampedEnd);
  assert.equal(clampedEnd.progress, 1);
  assert.ok(Math.abs(clampedEnd.lat - 19.08) < 1e-5);
});

test('advanced spatial prompts cover distinct non-Google-Maps capabilities', () => {
  assert.ok(ADVANCED_SPATIAL_PROMPTS.length >= 6);
  const ids = new Set(ADVANCED_SPATIAL_PROMPTS.map((p) => p.id));
  assert.equal(ids.size, ADVANCED_SPATIAL_PROMPTS.length);
});
