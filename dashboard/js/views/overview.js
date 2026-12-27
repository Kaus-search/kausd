// Overview: is this node serving, what is in it, and what is it doing.
//
// A restoring server is not a serving server, so readiness and the replay
// position come first; doc counts come after.

import { el, panel, stat, table, clear, fmtInt, fmtMs, errorBox, bars, empty, maybeDate } from '../dom.js';
import { api, parseMetrics, sumMetric } from '../api.js';

/** Previous metrics sample, so counters can be shown as a rate. */
let previous = null;

export default {
  id: 'overview',
  title: 'Overview',

  async mount(root, ctx) {
    const health = el('div', { class: 'grid cols-4' });
    const indicesBox = el('div');
    const metricsBox = el('div');
    const checkpointBox = el('div');

    root.append(
      el('div', { class: 'stack' }, [
        health,
        panel('Indices', indicesBox),
        el('div', { class: 'split-wide grid' }, [
          panel('Request path', metricsBox, [
            el('span', { class: 'tiny muted', text: 'scraped from /metrics' }),
          ]),
          panel('Log checkpoint', checkpointBox, [
            el('span', { class: 'tiny muted', text: 'the last snapshot, from /readyz' }),
          ]),
        ]),
      ]),
    );

    const draw = async () => {
      await Promise.all([
        drawHealth(health, checkpointBox),
        drawIndices(indicesBox, ctx),
        drawMetrics(metricsBox),
      ]);
    };

    // Each poll is scheduled by the one before it, so a slow server is never
    // asked again while it is still answering, and stops once the view is left.
    const poll = async () => {
      if (!root.isConnected) return;
      await draw();
      setTimeout(poll, 5000);
    };
    await poll();
  },
};

async function drawHealth(node, checkpointNode) {
  clear(node);
  let live = false;
  try {
    await api.health();
    live = true;
  } catch { live = false; }

  let ready = null;
  let readyErr = null;
  try {
    ready = await api.ready();
  } catch (err) { readyErr = err; }

  node.append(
    stat('Liveness', live ? 'up' : 'down', {
      sub: 'GET /healthz',
      tone: live ? 'ok' : 'err',
    }),
  );

  if (readyErr) {
    node.append(stat('Readiness', 'unreachable', { sub: readyErr.message, tone: 'err' }));
  } else {
    const isReady = !!ready.ready;
    node.append(
      stat('Readiness', isReady ? 'ready' : 'restoring', {
        sub: isReady
          ? `GET /readyz ${ready.httpStatus} · snapshot restored, log replayed`
          : `GET /readyz ${ready.httpStatus} · replaying — not taking traffic`,
        tone: isReady ? 'ok' : 'warn',
      }),
      stat('Indices', fmtInt(ready.indices), { sub: 'declared schemas' }),
    );
    const takenAt = ready.checkpoint && ready.checkpoint.taken_at;
    node.append(
      stat('Checkpoint', takenAt ? maybeDate(takenAt) || String(takenAt) : '—', {
        sub: takenAt ? 'oldest of the last snapshots' : 'no snapshot taken yet',
      }),
    );
    drawCheckpoint(checkpointNode, ready.checkpoint);
  }
}

function drawCheckpoint(node, checkpoint) {
  clear(node);
  const offsets = (checkpoint && checkpoint.offsets) || {};
  // Every shard is in `replay`; one missing from `offsets` has no snapshot.
  const replay = (checkpoint && checkpoint.replay) || {};
  const names = Object.keys(replay);
  if (!Object.keys(offsets).length) {
    node.append(
      el('p', { class: 'panel-note', text: 'No snapshot has been taken yet, so the checkpoint is empty. A restart would replay the whole log.' }),
    );
    return;
  }
  node.append(
    el('p', { class: 'panel-note', html: 'What the last snapshot of each shard covers. A restart restores it and replays the log from there.' }),
    table(['shard', { label: 'checkpoint offset', num: true }, { label: 'would replay', num: true }], names.map((name) => el('tr', {}, [
      el('td', { text: name }),
      el('td', { class: 'num', text: name in offsets ? fmtInt(offsets[name]) : 'no snapshot' }),
      el('td', { class: 'num', text: fmtInt(replay[name]) }),
    ]))),
  );
}

async function drawIndices(node, ctx) {
  clear(node);
  let names = [];
  try {
    const { data } = await api.listIndices();
    names = data.indices || [];
  } catch (err) {
    node.append(errorBox(err));
    return;
  }
  if (!names.length) {
    node.append(empty('No indices. Create one on the Indices view — Wagon has no dynamic mapping, so a schema is declared, never inferred.'));
    return;
  }

  const rows = [];
  for (const name of names) {
    try {
      const { data } = await api.getIndex(name);
      const s = data.stats;
      const lag = s.last_offset - s.committed_offset;
      rows.push(el('tr', {}, [
        el('td', {}, [
          el('a', {
            href: '#/indices',
            text: name,
            onclick: () => ctx.setIndex(name),
          }),
        ]),
        el('td', { class: 'num', text: fmtInt(s.num_docs) }),
        el('td', { class: 'num', text: fmtInt(s.num_doc_store_records) }),
        el('td', { class: 'num', text: fmtInt(s.num_counter_records) }),
        el('td', { class: 'num', text: fmtInt(s.committed_offset) }),
        el('td', { class: 'num', text: fmtInt(s.last_offset) }),
        el('td', {}, [
          lag === 0
            ? el('span', { class: 'pill pill-ok', html: '<span class="dot"></span>committed' })
            : el('span', { class: 'pill pill-warn', html: `<span class="dot"></span>${fmtInt(lag)} uncommitted` }),
        ]),
      ]));
    } catch (err) {
      rows.push(el('tr', {}, [el('td', { colspan: '7' }, [errorBox(err)])]));
    }
  }

  node.append(
    el('p', { class: 'panel-note', html: 'Three stores per index: the Tantivy index, the counter store and the doc store. <code>committed</code> is what readers see; <code>last</code> is what the writer has applied.' }),
    table(
      ['index', { label: 'indexed docs', num: true }, { label: 'doc store', num: true },
        { label: 'counter rows', num: true }, { label: 'committed offset', num: true },
        { label: 'last offset', num: true }, 'commit state'],
      rows,
    ),
  );
}

async function drawMetrics(node) {
  clear(node);
  let samples;
  try {
    const { data } = await api.metrics();
    samples = parseMetrics(data);
  } catch (err) {
    node.append(errorBox(err));
    return;
  }

  const now = performance.now();
  const totalRequests = sumMetric(samples, 'wagon_http_requests_total');
  const failed = sumMetric(samples, 'wagon_http_requests_total', (l) => Number(l.status) >= 400);
  const searches = sumMetric(samples, 'wagon_searches_total');
  const timeouts = sumMetric(samples, 'wagon_search_timeouts_total');
  const writes = sumMetric(samples, 'wagon_writes_total');

  let rate = null;
  if (previous && now > previous.at) {
    const seconds = (now - previous.at) / 1000;
    if (seconds > 0.5) rate = (totalRequests - previous.totalRequests) / seconds;
  }
  previous = { at: now, totalRequests };

  const latency = histogramQuantiles(samples, 'wagon_http_request_duration_seconds', [0.5, 0.9, 0.99]);
  const searchQuantiles = summaryQuantiles(samples, 'wagon_search_duration_seconds');

  node.append(el('div', { class: 'grid cols-3' }, [
    stat('Requests', fmtInt(totalRequests), {
      sub: rate === null ? 'wagon_http_requests_total' : `${rate.toFixed(2)}/s since last poll`,
    }),
    stat('4xx + 5xx', fmtInt(failed), {
      sub: totalRequests ? `${((failed / totalRequests) * 100).toFixed(1)}% of all requests` : '—',
      tone: failed > 0 ? 'warn' : undefined,
    }),
    stat('Searches', fmtInt(searches), {
      sub: `${fmtInt(timeouts)} timed out`,
      tone: timeouts > 0 ? 'warn' : undefined,
    }),
  ]));

  const latRows = [
    ['p50', latency[0.5]], ['p90', latency[0.9]], ['p99', latency[0.99]],
  ].map(([label, seconds]) => el('tr', {}, [
    el('td', { text: label }),
    el('td', { class: 'num', text: seconds === null ? '—' : fmtMs(seconds * 1000) }),
    el('td', { class: 'num', text: searchQuantiles[label === 'p50' ? '0.5' : label === 'p90' ? '0.9' : '0.99'] === undefined
      ? '—'
      : fmtMs(searchQuantiles[label === 'p50' ? '0.5' : label === 'p90' ? '0.9' : '0.99'] * 1000) }),
  ]));

  node.append(
    el('h3', { class: 'tiny muted', style: 'margin:12px 0 4px', text: 'LATENCY' }),
    table(['quantile', { label: 'http request', num: true }, { label: 'search', num: true }], latRows),
  );

  const writeOps = samples
    .filter((s) => s.name === 'wagon_writes_total')
    .map((s) => ({ label: `${s.labels.op} · ${s.labels.index}`, value: s.value }))
    .sort((a, b) => b.value - a.value);

  node.append(
    el('h3', { class: 'tiny muted', style: 'margin:12px 0 4px', text: `WRITES (${fmtInt(writes)} total)` }),
    writeOps.length ? bars(writeOps) : empty('No writes recorded by this process yet.'),
  );

  const byRoute = new Map();
  for (const s of samples.filter((x) => x.name === 'wagon_http_requests_total')) {
    const key = s.labels.route || 'unmatched';
    byRoute.set(key, (byRoute.get(key) || 0) + s.value);
  }
  const routes = [...byRoute.entries()].map(([label, value]) => ({ label, value }))
    .sort((a, b) => b.value - a.value).slice(0, 8);
  node.append(
    el('h3', { class: 'tiny muted', style: 'margin:12px 0 4px', text: 'BUSIEST ROUTES' }),
    routes.length ? bars(routes) : empty('No requests yet.'),
  );
}

/** Linear interpolation inside the bucket that crosses the quantile. */
function histogramQuantiles(samples, name, quantiles) {
  const buckets = new Map();
  let count = 0;
  for (const s of samples) {
    if (s.name === `${name}_bucket`) {
      const le = s.labels.le === '+Inf' ? Infinity : Number(s.labels.le);
      buckets.set(le, (buckets.get(le) || 0) + s.value);
    } else if (s.name === `${name}_count`) {
      count += s.value;
    }
  }
  const out = {};
  if (!count || !buckets.size) {
    for (const q of quantiles) out[q] = null;
    return out;
  }
  const ordered = [...buckets.entries()].sort((a, b) => a[0] - b[0]);
  for (const q of quantiles) {
    const target = q * count;
    let previousLe = 0;
    let previousCount = 0;
    let value = null;
    for (const [le, cumulative] of ordered) {
      if (cumulative >= target) {
        if (!Number.isFinite(le)) { value = previousLe; break; }
        const span = cumulative - previousCount;
        const within = span > 0 ? (target - previousCount) / span : 0;
        value = previousLe + (le - previousLe) * within;
        break;
      }
      previousLe = Number.isFinite(le) ? le : previousLe;
      previousCount = cumulative;
    }
    out[q] = value;
  }
  return out;
}

/** The quantiles a Prometheus summary already carries. */
function summaryQuantiles(samples, name) {
  const out = {};
  for (const s of samples) {
    if (s.name === name && s.labels.quantile !== undefined) out[s.labels.quantile] = s.value;
  }
  return out;
}
