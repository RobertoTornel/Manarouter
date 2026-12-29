export class ApiError extends Error {
  constructor(status, code, message, details) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
    this.details = Array.isArray(details) ? details : details != null ? [details] : [];
  }
}

function envelope(status, payload) {
  const e = payload && typeof payload === 'object' && payload.error ? payload.error : {};
  const code = typeof e.code === 'string' ? e.code : `http-${status}`;
  const message = typeof e.message === 'string' && e.message
    ? e.message
    : `Request failed (${status}).`;
  return new ApiError(status, code, message, e.details);
}

async function safeJson(res) {
  try { return await res.json(); } catch { return undefined; }
}

let unauthorizedHandler = null;

export function onUnauthorized(fn) {
  unauthorizedHandler = typeof fn === 'function' ? fn : null;
}

export async function request(method, path, { body, contentType = 'application/json', rawText = false, skipAuthRedirect = false, signal } = {}) {
  let res;
  try {
    res = await fetch(path, {
      method,
      signal,
      credentials: 'same-origin',
      cache: 'no-store',
      headers: body !== undefined ? { 'content-type': contentType } : undefined,
      body: typeof body === 'string' || body === undefined ? body : JSON.stringify(body),
    });
  } catch {
    signal?.throwIfAborted();
    throw new ApiError(0, 'network', `Cannot reach the control plane (${path}). Is manarouter running?`, []);
  }

  signal?.throwIfAborted();
  if (res.status === 401 && !skipAuthRedirect && unauthorizedHandler) {
    unauthorizedHandler();
  }

  if (rawText) {
    const text = await res.text();
    if (!res.ok) throw envelope(res.status, safeJsonSync(text));
    return text;
  }

  const payload = await safeJson(res);
  signal?.throwIfAborted();
  if (!res.ok) throw envelope(res.status, payload);
  return payload;
}

function safeJsonSync(text) {
  try { return JSON.parse(text); } catch { return undefined; }
}

export const api = {
  request,
  get: (p, opts) => request('GET', p, opts),
  getRaw: (p) => request('GET', p, { rawText: true }),
  post: (p, body = {}, opts) => request('POST', p, { body, ...opts }),
  put: (p, body = {}) => request('PUT', p, { body }),
  putRaw: (p, text) => request('PUT', p, { body: String(text) }),
  del: (p, opts) => request('DELETE', p, opts),
};
