// `fetch` for the locationd API: sends the access token and this browser's
// session id, and asks for it once when the server
// answers 401. The token is kept in this browser's localStorage.
// The backend's address when it is hosted apart from this page (set at build time), else this site.
const BACKEND = (import.meta.env.VITE_BACKEND_URL ?? '').trim().replace(/\/+$/, '');

const KEY = 'locationd.token';
const SESSION_KEY = 'locationd.session';
let declined = false;

// Identifies this browser so it gets its own pin, route and chat history. Not a secret.
// (`crypto.randomUUID` is missing on plain-HTTP LAN addresses; `getRandomValues` is not.)
function readSessionId(): string {
  const fresh = Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) =>
    b.toString(16).padStart(2, '0'),
  ).join('');
  try {
    const stored = localStorage.getItem(SESSION_KEY);
    if (stored) return stored;
    localStorage.setItem(SESSION_KEY, fresh);
  } catch {
    // Storage unavailable: the id lasts until the page is reloaded.
  }
  return fresh;
}

const sessionId = readSessionId();

function readToken(): string {
  try {
    return localStorage.getItem(KEY) ?? '';
  } catch {
    return '';
  }
}

export async function apiFetch(path: string, init: RequestInit = {}): Promise<Response> {
  const send = (token: string) => {
    const headers = new Headers(init.headers);
    headers.set('X-Session-Id', sessionId);
    if (token) headers.set('Authorization', `Bearer ${token}`);
    return fetch(BACKEND + path, { ...init, headers });
  };

  const used = readToken();
  const res = await send(used);
  if (res.status !== 401 || declined) return res;

  // Another request may have just collected a token; `prompt` blocks, so only one dialog shows.
  let token = readToken();
  if (token === used) {
    token = window.prompt('Access token for this server (LOCATION_BEARER_TOKEN):')?.trim() ?? '';
    if (!token) {
      declined = true;
      return res;
    }
    try {
      localStorage.setItem(KEY, token);
    } catch {
      // Storage unavailable: the token is used for this request only.
    }
  }
  return send(token);
}
