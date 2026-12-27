// The Wagon HTTP API, as the dashboard uses it.
//
// Same origin: the dashboard is served by `wagond` itself, so there is no base
// URL to configure and no CORS. Every call reports to the status bar, and every
// failure carries the engine's `{"error":{"type","message"}}` body verbatim.

const listeners = new Set();

/** Subscribe to request results for the status bar. */
export function onRequest(fn) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

export class ApiError extends Error {
  constructor({ status, statusText, rawBody, envelope, method, path }) {
    super(envelope ? envelope.message : `${method} ${path} failed with ${status} ${statusText}`);
    this.name = 'ApiError';
    this.status = status;
    this.statusText = statusText;
    this.rawBody = rawBody;
    this.envelope = envelope;   // {type, message} when the engine answered
    this.method = method;
    this.path = path;
  }
}

/** A failure before the server answered at all — the server is down, say. */
export class TransportError extends Error {
  constructor(method, path, cause) {
    super(`${method} ${path}: ${cause && cause.message ? cause.message : cause}`);
    this.name = 'TransportError';
    this.method = method;
    this.path = path;
    this.rawBody = '';
  }
}

function announce(entry) {
  for (const fn of listeners) {
    try { fn(entry); } catch { /* a broken listener must not break a request */ }
  }
}

/**
 * One request. Returns `{data, status, ms, raw}`; throws `ApiError` on a
 * non-2xx and `TransportError` when the request never landed.
 */
export async function request(method, path, { body, contentType, text = false } = {}) {
  const started = performance.now();
  let res;
  const init = { method, headers: {} };
  if (body !== undefined) {
    init.body = typeof body === 'string' ? body : JSON.stringify(body);
    init.headers['Content-Type'] = contentType || 'application/json';
  }
  try {
    res = await fetch(path, init);
  } catch (cause) {
    const err = new TransportError(method, path, cause);
    announce({ method, path, status: 0, ms: performance.now() - started, error: err });
    throw err;
  }

  const ms = performance.now() - started;
  const raw = await res.text();
  const entry = { method, path, status: res.status, ms };

  if (!res.ok) {
    let envelope = null;
    try {
      const parsed = JSON.parse(raw);
      if (parsed && parsed.error && typeof parsed.error.type === 'string') envelope = parsed.error;
    } catch { /* not the envelope — keep the raw body, show it as it came */ }
    const err = new ApiError({
      status: res.status, statusText: res.statusText, rawBody: raw, envelope, method, path,
    });
    announce({ ...entry, error: err });
    throw err;
  }

  announce(entry);
  if (text) return { data: raw, status: res.status, ms, raw };
  let data = null;
  if (raw.length) {
    try {
      data = JSON.parse(raw);
    } catch (cause) {
      throw new ApiError({
        status: res.status, statusText: res.statusText, rawBody: raw,
        envelope: { type: 'bad_response', message: `response was not JSON: ${cause.message}` },
        method, path,
      });
    }
  }
  return { data, status: res.status, ms, raw };
}

const enc = encodeURIComponent;
const qs = (params) => {
  const parts = Object.entries(params || {})
    .filter(([, v]) => v !== undefined && v !== null && v !== '')
    .map(([k, v]) => `${enc(k)}=${enc(v)}`);
  return parts.length ? `?${parts.join('&')}` : '';
};

export const api = {
  // ---- ops
  health: () => request('GET', '/healthz'),
  /** `/readyz` answers 503 while restoring; that is a state, not a failure. */
  async ready() {
    try {
      const r = await request('GET', '/readyz');
      return { ...r.data, httpStatus: r.status };
    } catch (err) {
      if (err instanceof ApiError && err.status === 503) {
        try { return { ...JSON.parse(err.rawBody), httpStatus: 503 }; } catch { /* fall through */ }
      }
      throw err;
    }
  },
  metrics: () => request('GET', '/metrics', { text: true }),
  snapshot: () => request('POST', '/v1/_snapshot'),

  // ---- indices
  listIndices: () => request('GET', '/v1/indices'),
  getIndex: (index) => request('GET', `/v1/indices/${enc(index)}`),
  createIndex: (index, schema) => request('PUT', `/v1/indices/${enc(index)}`, { body: schema }),
  deleteIndex: (index) => request('DELETE', `/v1/indices/${enc(index)}`),
  refresh: (index) => request('POST', `/v1/indices/${enc(index)}/_refresh`),

  // ---- reads
  search: (index, body) => request('POST', `/v1/indices/${enc(index)}/_search`, { body }),
  count: (index, body) => request('POST', `/v1/indices/${enc(index)}/_count`, { body }),
  analyze: (index, body) => request('POST', `/v1/indices/${enc(index)}/_analyze`, { body }),
  explain: (index, body) => request('POST', `/v1/indices/${enc(index)}/_explain`, { body }),
  getDoc: (index, id) => request('GET', `/v1/indices/${enc(index)}/_doc/${enc(id)}`),
  mget: (index, ids) => request('POST', `/v1/indices/${enc(index)}/_mget`, { body: { ids } }),

  // ---- writes
  indexDoc: (index, doc, params) =>
    request('POST', `/v1/indices/${enc(index)}/_doc${qs(params)}`, { body: doc }),
  updateDoc: (index, body, params) =>
    request('POST', `/v1/indices/${enc(index)}/_update${qs(params)}`, { body }),
  counters: (index, body, params) =>
    request('POST', `/v1/indices/${enc(index)}/_counters${qs(params)}`, { body }),
  deleteDoc: (index, id, params) =>
    request('DELETE', `/v1/indices/${enc(index)}/_doc/${enc(id)}${qs(params)}`, {}),
  bulk: (index, ndjson, params) =>
    request('POST', `/v1/indices/${enc(index)}/_bulk${qs(params)}`, {
      body: ndjson, contentType: 'application/x-ndjson',
    }),

  // ---- named queries
  listQueries: () => request('GET', '/v1/q'),
};

/**
 * Prometheus text format into `{name, labels, value}` rows. Enough for the
 * handful of series the overview reads; not a general parser.
 */
export function parseMetrics(text) {
  const samples = [];
  for (const line of text.split('\n')) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const match = /^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{[^}]*\})?\s+(.+)$/.exec(trimmed);
    if (!match) continue;
    const [, name, rawLabels, rawValue] = match;
    const labels = {};
    if (rawLabels) {
      const inner = rawLabels.slice(1, -1);
      const labelPattern = /([a-zA-Z_][a-zA-Z0-9_]*)="((?:\\.|[^"\\])*)"/g;
      let lm;
      while ((lm = labelPattern.exec(inner)) !== null) labels[lm[1]] = lm[2].replace(/\\"/g, '"');
    }
    const value = Number(rawValue);
    samples.push({ name, labels, value: Number.isNaN(value) ? 0 : value });
  }
  return samples;
}

export function sumMetric(samples, name, match = () => true) {
  return samples
    .filter((s) => s.name === name && match(s.labels))
    .reduce((total, s) => total + s.value, 0);
}
