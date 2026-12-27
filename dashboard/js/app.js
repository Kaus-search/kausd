// The shell: theme, the index picker, hash routing and the status bar.

import { $, el, clear, errorBox, fmtMs } from './dom.js';
import { api, onRequest } from './api.js';

import overview from './views/overview.js';
import indices from './views/indices.js';
import search from './views/search.js';
import ranking from './views/ranking.js';
import counters from './views/counters.js';
import aggs from './views/aggs.js';
import analyzer from './views/analyzer.js';
import documents from './views/documents.js';
import snapshots from './views/snapshots.js';

const VIEWS = { overview, indices, search, ranking, counters, aggs, analyzer, documents, snapshots };
const DEFAULT_VIEW = 'overview';

const LS = {
  theme: 'wagon.theme',
  index: 'wagon.index',
};

// Saved under the project's former name up to 1.7. Moved once, so an upgrade
// does not forget the theme.
for (const key of Object.values(LS)) {
  const old = key.replace('wagon.', 'kaus.');
  const saved = localStorage.getItem(old);
  if (saved === null) continue;
  if (localStorage.getItem(key) === null) localStorage.setItem(key, saved);
  localStorage.removeItem(old);
}

// ------------------------------------------------------------------ state --

const state = {
  index: localStorage.getItem(LS.index) || null,
  indices: [],
  schemas: new Map(),   // index -> {schema, stats}
  view: DEFAULT_VIEW,
};

const ctx = {
  state,
  /** The current index's schema and stats, cached until invalidated. */
  async schema(index = state.index, { fresh = false } = {}) {
    if (!index) return null;
    if (!fresh && state.schemas.has(index)) return state.schemas.get(index);
    const { data } = await api.getIndex(index);
    state.schemas.set(index, data);
    return data;
  },
  invalidate(index) {
    if (index) state.schemas.delete(index);
    else state.schemas.clear();
  },
  async reloadIndices() {
    await loadIndices();
  },
  setIndex(name) {
    selectIndex(name);
  },
  /** Switch index without re-mounting the view, so its output survives. */
  setIndexQuietly(name) {
    state.index = name || null;
    if (name) localStorage.setItem(LS.index, name);
    const picker = $('#index-picker');
    if (picker && [...picker.options].some((o) => o.value === name)) picker.value = name;
    drawTopology();
  },
  navigate(view) {
    location.hash = `#/${view}`;
  },
  /** Re-run the current view, e.g. after a write that changes what it shows. */
  rerender() {
    renderView(state.view);
  },
};

// ------------------------------------------------------------------ theme --

function applyTheme(mode) {
  const root = document.documentElement;
  if (mode === 'auto') root.style.removeProperty('color-scheme');
  else root.style.setProperty('color-scheme', mode);
  const label = $('#theme-label');
  if (label) label.textContent = mode;
}

function initTheme() {
  const saved = localStorage.getItem(LS.theme) || 'auto';
  applyTheme(saved);
  $('#theme-toggle').addEventListener('click', () => {
    const order = ['auto', 'light', 'dark'];
    const current = localStorage.getItem(LS.theme) || 'auto';
    const next = order[(order.indexOf(current) + 1) % order.length];
    localStorage.setItem(LS.theme, next);
    applyTheme(next);
  });
}

// -------------------------------------------------------------- readiness --

async function pollReady() {
  const pill = $('#state-ready');
  const text = pill.querySelector('.pill-text');
  try {
    const ready = await api.ready();
    if (ready.ready) {
      pill.className = 'pill pill-ok';
      text.textContent = `ready · ${ready.indices} ${ready.indices === 1 ? 'index' : 'indices'}`;
      pill.title = 'GET /readyz 200 — snapshot restored and the log tail replayed';
    } else {
      pill.className = 'pill pill-warn';
      text.textContent = 'restoring';
      pill.title = 'GET /readyz 503 — restoring the snapshot and replaying the log. Not ready for traffic.';
    }
  } catch (err) {
    pill.className = 'pill pill-err';
    text.textContent = 'unreachable';
    pill.title = err.message;
  }
}

// ------------------------------------------------------------------ index --

function selectIndex(name) {
  state.index = name || null;
  if (name) localStorage.setItem(LS.index, name);
  else localStorage.removeItem(LS.index);
  const picker = $('#index-picker');
  if (picker.value !== (name || '')) picker.value = name || '';
  drawTopology();
  renderView(state.view);
}

async function loadIndices() {
  const picker = $('#index-picker');
  try {
    const { data } = await api.listIndices();
    state.indices = data.indices || [];
  } catch {
    state.indices = [];
  }
  clear(picker);
  if (!state.indices.length) {
    picker.append(el('option', { value: '', text: 'no indices' }));
    state.index = null;
  } else {
    for (const name of state.indices) picker.append(el('option', { value: name, text: name }));
    if (!state.index || !state.indices.includes(state.index)) {
      state.index = state.indices[0];
      localStorage.setItem(LS.index, state.index);
    }
    picker.value = state.index;
  }
  drawTopology();
}

/**
 * Where the current index lives, from its declared placement. Said about the
 * index rather than the deployment because that is what is known: placement is
 * per index, and one node can hold an unplaced index beside a replicated one.
 */
async function drawTopology() {
  const node = $('#status-topology');
  const index = state.index;
  let text = '';
  if (index) {
    try {
      const { schema } = await ctx.schema(index);
      text = `${index} · ${describePlacement(schema)}`;
    } catch { /* the view reports a schema that cannot be read; the footer stays blank */ }
  }
  if (index === state.index) node.textContent = text;
}

function describePlacement(schema) {
  const count = (n, one, many) => `${n} ${n === 1 ? one : many}`;
  const shards = count(schema.shards || 1, 'shard', 'shards');
  if (!schema.shard_nodes) return `${shards} · not placed on named nodes`;
  // One node per shard, or a list of copies per shard.
  const placed = schema.shard_nodes.map((nodes) => [].concat(nodes));
  const nodes = new Set(placed.flat()).size;
  const copies = Math.max(...placed.map((p) => p.length));
  return `${shards} · ${count(copies, 'copy', 'copies')} · ${count(nodes, 'node', 'nodes')}`;
}

// ----------------------------------------------------------------- router --

function currentView() {
  const raw = (location.hash || '').replace(/^#\/?/, '').split('?')[0];
  return VIEWS[raw] ? raw : DEFAULT_VIEW;
}

let renderToken = 0;

async function renderView(name) {
  const view = VIEWS[name];
  const root = $('#main');
  state.view = name;
  for (const link of document.querySelectorAll('.tabs a')) {
    link.classList.toggle('active', link.dataset.view === name);
  }
  const token = ++renderToken;
  clear(root);
  // Each mount gets a node of its own. A view still waiting for its schema when
  // the tab changes goes on to append its panels, and it must be appending them
  // to something no longer on the page. It is also what a view checks to know
  // it has been left: `#main` itself is always connected.
  const own = el('div');
  root.append(own);
  try {
    await view.mount(own, ctx);
  } catch (err) {
    if (token !== renderToken) return;
    clear(own);
    own.append(errorBox(err));
  }
}

function onHashChange() {
  const name = currentView();
  renderView(name);
}

// ------------------------------------------------------------- status bar --

function initStatusBar() {
  const node = $('#status-request');
  onRequest(({ method, path, status, ms, error }) => {
    clear(node);
    const cls = error ? 's-err' : 's-ok';
    const code = status === 0 ? 'ERR' : String(status);
    node.append(
      el('span', { class: cls, text: code }),
      document.createTextNode(` ${method} ${path} · ${fmtMs(ms)}`),
    );
    node.title = error ? error.message : `${method} ${path}`;
  });
}

// ------------------------------------------------------------------- boot --

async function boot() {
  initTheme();
  initStatusBar();

  $('#index-picker').addEventListener('change', (ev) => selectIndex(ev.target.value));
  window.addEventListener('hashchange', onHashChange);

  await loadIndices();
  await pollReady();
  setInterval(pollReady, 10000);

  if (!location.hash) location.hash = `#/${DEFAULT_VIEW}`;
  await renderView(currentView());
}

boot();
