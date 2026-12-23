// Stores feedback from the agent.location page in a Cloudflare D1 database.
// Entries are only written here; read them in the Cloudflare dashboard (D1 → feedback).

const MAX_MESSAGE = 2000;
const MAX_CONTACT = 200;
const PER_VISITOR_PER_DAY = 5;

/** A daily visitor id that cannot be turned back into an address without the SALT secret. */
async function visitorId(ip, day, salt) {
  const bytes = new TextEncoder().encode(`${salt}|${day}|${ip}`);
  const hash = await crypto.subtle.digest('SHA-256', bytes);
  return Array.from(new Uint8Array(hash).slice(0, 12), (b) => b.toString(16).padStart(2, '0')).join('');
}

export default {
  async fetch(request, env) {
    const origin = request.headers.get('Origin') ?? '';
    const allowed = env.ALLOWED_ORIGINS.split(',').map((o) => o.trim());
    const headers = { 'Content-Type': 'application/json', Vary: 'Origin' };
    const reply = (status, body) => new Response(JSON.stringify(body), { status, headers });

    if (!allowed.includes(origin)) return reply(403, { ok: false, error: 'This site may not send feedback here.' });
    headers['Access-Control-Allow-Origin'] = origin;
    if (request.method === 'OPTIONS') {
      headers['Access-Control-Allow-Methods'] = 'POST';
      headers['Access-Control-Allow-Headers'] = 'Content-Type';
      headers['Access-Control-Max-Age'] = '86400';
      return new Response(null, { status: 204, headers });
    }
    if (request.method !== 'POST') return reply(405, { ok: false, error: 'Use POST.' });
    if (!env.SALT) return reply(500, { ok: false, error: 'Feedback is not set up yet.' });

    const body = await request.json().catch(() => null);
    const message = typeof body?.message === 'string' ? body.message.trim() : '';
    const contact = typeof body?.contact === 'string' ? body.contact.trim() : '';
    const rating = body?.rating ?? null;
    if (!message || message.length > MAX_MESSAGE || contact.length > MAX_CONTACT) {
      return reply(400, { ok: false, error: `Please write 1 to ${MAX_MESSAGE} characters.` });
    }
    if (rating !== null && !(Number.isInteger(rating) && rating >= 1 && rating <= 5)) {
      return reply(400, { ok: false, error: 'The rating must be 1 to 5.' });
    }

    const now = new Date().toISOString();
    const visitor = await visitorId(request.headers.get('CF-Connecting-IP') ?? '', now.slice(0, 10), env.SALT);
    // One statement, so two quick requests cannot both slip under the limit.
    const saved = await env.DB.prepare(
      `INSERT INTO feedback (created_at, rating, message, contact, visitor)
       SELECT ?1, ?2, ?3, ?4, ?5
       WHERE (SELECT COUNT(*) FROM feedback WHERE visitor = ?5) < ?6`,
    )
      .bind(now, rating, message, contact || null, visitor, PER_VISITOR_PER_DAY)
      .run();
    if (!saved.meta.changes) return reply(429, { ok: false, error: 'Thanks! You have reached today’s feedback limit.' });
    return reply(200, { ok: true });
  },
};
