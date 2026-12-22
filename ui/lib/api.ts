// `fetch` for the locationd API: sends the access token, and asks for it once when the server
// answers 401. The token is kept in this browser's localStorage.
const KEY = 'locationd.token';
let declined = false;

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
    if (token) headers.set('Authorization', `Bearer ${token}`);
    return fetch(path, { ...init, headers });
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
