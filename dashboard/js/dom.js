// Small DOM and formatting helpers. No framework: an operator tool that has to
// run on an air-gapped box should not need a build step to render a table.

/** Create an element. `attrs.class`, `attrs.html`, `attrs.text`, `on*` handlers. */
export function el(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v === null || v === undefined || v === false) continue;
    if (k === 'class') node.className = v;
    else if (k === 'text') node.textContent = v;
    else if (k === 'html') node.innerHTML = v;
    else if (k === 'dataset') Object.assign(node.dataset, v);
    else if (k.startsWith('on') && typeof v === 'function') node.addEventListener(k.slice(2), v);
    else if (v === true) node.setAttribute(k, '');
    else node.setAttribute(k, v);
  }
  for (const child of [].concat(children)) {
    if (child === null || child === undefined || child === false) continue;
    node.append(child.nodeType ? child : document.createTextNode(String(child)));
  }
  return node;
}

export const $ = (sel, root = document) => root.querySelector(sel);
export const $$ = (sel, root = document) => [...root.querySelectorAll(sel)];

export function clear(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
  return node;
}

/** A labelled panel with a body, and optional controls in the header. */
export function panel(title, body, controls = []) {
  const head = el('div', { class: 'panel-head' }, [el('span', { text: title })]);
  if (controls.length) {
    head.append(el('span', { class: 'spacer' }));
    for (const c of controls) head.append(c);
  }
  return el('section', { class: 'panel' }, [head, el('div', { class: 'panel-body' }, body)]);
}

export function stat(label, value, { sub, tone } = {}) {
  return el('div', { class: 'stat' + (tone ? ' ' + tone : '') }, [
    el('span', { class: 'k', text: label }),
    el('div', { class: 'v', text: value }),
    sub ? el('div', { class: 'sub', text: sub }) : null,
  ]);
}

export function field(label, control) {
  return el('div', { class: 'field' }, [el('label', { text: label }), control]);
}

export function table(headers, rows) {
  const thead = el('thead', {}, [
    el('tr', {}, headers.map((h) => {
      const label = typeof h === 'string' ? h : h.label;
      const num = typeof h === 'object' && h.num;
      return el('th', { class: num ? 'num' : null, text: label });
    })),
  ]);
  const tbody = el('tbody', {}, rows);
  return el('div', { class: 'scroll' }, [el('table', {}, [thead, tbody])]);
}

export function empty(message) {
  return el('div', { class: 'empty', text: message });
}

/**
 * Render an API failure. The engine's envelope is shown verbatim — type,
 * message and the raw body — because a dashboard that paraphrases an error is
 * worse than no dashboard.
 */
export function errorBox(err) {
  const box = el('div', { class: 'error-box' });
  if (err && err.envelope) {
    box.append(
      el('div', { class: 'etype', text: `${err.status} ${err.envelope.type}` }),
      el('div', { class: 'emsg', text: err.envelope.message }),
    );
    box.append(el('pre', { class: 'mono', text: err.rawBody }));
  } else if (err && err.rawBody !== undefined) {
    box.append(
      el('div', { class: 'etype', text: `${err.status || 'error'} ${err.name || ''}`.trim() }),
      el('div', { class: 'emsg', text: err.message }),
    );
    if (err.rawBody) box.append(el('pre', { class: 'mono', text: err.rawBody }));
  } else {
    box.append(
      el('div', { class: 'etype', text: (err && err.name) || 'error' }),
      el('div', { class: 'emsg', text: (err && err.message) || String(err) }),
    );
  }
  return box;
}

export function okBox(message) {
  return el('div', { class: 'ok-box', text: message });
}

/** Horizontal bar chart, inline SVG-free: CSS boxes, no chart library. */
export function bars(entries, { format = fmtInt } = {}) {
  const max = entries.reduce((m, e) => Math.max(m, Math.abs(e.value)), 0) || 1;
  return el('div', { class: 'bars' }, entries.map((e) => el('div', { class: 'bar-row' }, [
    el('span', { class: 'label', text: e.label, title: e.label }),
    el('div', { class: 'track' }, [
      el('div', { class: 'fill', style: `width:${Math.max(1, (Math.abs(e.value) / max) * 100)}%` }),
    ]),
    el('span', { class: 'count', text: format(e.value) }),
  ])));
}

const SVGNS = 'http://www.w3.org/2000/svg';
const svgEl = (tag, attrs = {}) => {
  const node = document.createElementNS(SVGNS, tag);
  for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, String(v));
  return node;
};

/**
 * A horizontal bar chart as inline SVG. No chart library: the axis is a line,
 * a bar is a rect, and the value sits at its end.
 */
export function svgBars(entries, { format = fmtInt, rowHeight = 20, width = 640 } = {}) {
  const max = entries.reduce((m, e) => Math.max(m, Math.abs(e.value)), 0) || 1;
  const longest = entries.reduce((m, e) => Math.max(m, truncate(e.label, 22).length), 0);
  const labelWidth = Math.min(160, Math.max(36, longest * 6.6 + 10));
  const height = Math.max(rowHeight, entries.length * rowHeight) + 8;
  const barArea = Math.max(80, width - labelWidth - 70);
  const svg = svgEl('svg', {
    viewBox: `0 0 ${width} ${height}`,
    width: '100%',
    height,
    role: 'img',
    'aria-label': `bar chart of ${entries.length} buckets`,
    style: 'display:block;font-family:var(--mono);font-size:11px',
  });
  svg.append(svgEl('line', {
    x1: labelWidth, y1: 2, x2: labelWidth, y2: height - 6,
    stroke: 'var(--border)', 'stroke-width': 1,
  }));
  entries.forEach((entry, i) => {
    const y = i * rowHeight + 2;
    const w = Math.max(1, (Math.abs(entry.value) / max) * barArea);
    const label = svgEl('text', {
      x: labelWidth - 6, y: y + rowHeight * 0.68, 'text-anchor': 'end', fill: 'var(--text)',
    });
    label.textContent = truncate(entry.label, 22);
    const title = svgEl('title');
    title.textContent = `${entry.label}: ${format(entry.value)}`;
    label.append(title);
    const rect = svgEl('rect', {
      x: labelWidth + 1, y: y + 3, width: w, height: rowHeight - 8,
      fill: entry.color || 'var(--accent)', rx: 2,
    });
    rect.append(title.cloneNode(true));
    const value = svgEl('text', {
      x: labelWidth + w + 6, y: y + rowHeight * 0.68, fill: 'var(--dim)',
    });
    value.textContent = format(entry.value);
    svg.append(label, rect, value);
  });
  return svg;
}

/** A sparkline-ish SVG column chart, drawn by hand. */
export function svgColumns(values, { width = 160, height = 34, color = 'var(--accent)' } = {}) {
  const max = values.reduce((m, v) => Math.max(m, v), 0) || 1;
  const n = values.length || 1;
  const bw = width / n;
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', `0 0 ${width} ${height}`);
  svg.setAttribute('width', '100%');
  svg.setAttribute('height', String(height));
  svg.setAttribute('class', 'spark');
  svg.setAttribute('role', 'img');
  values.forEach((v, i) => {
    const h = Math.max(1, (v / max) * (height - 2));
    const rect = document.createElementNS('http://www.w3.org/2000/svg', 'rect');
    rect.setAttribute('x', String(i * bw + 0.5));
    rect.setAttribute('y', String(height - h));
    rect.setAttribute('width', String(Math.max(1, bw - 1)));
    rect.setAttribute('height', String(h));
    rect.setAttribute('fill', color);
    rect.setAttribute('rx', '1');
    svg.append(rect);
  });
  return svg;
}

// ------------------------------------------------------------- formatting --

export function fmtInt(n) {
  if (n === null || n === undefined || Number.isNaN(n)) return '—';
  return Number(n).toLocaleString('en-US', { maximumFractionDigits: 0 });
}

export function fmtNum(n, digits = 4) {
  if (n === null || n === undefined) return '—';
  if (typeof n !== 'number') return String(n);
  if (!Number.isFinite(n)) return String(n);
  if (n !== 0 && (Math.abs(n) < 1e-4 || Math.abs(n) >= 1e15)) return n.toExponential(3);
  if (Math.abs(n) >= 1e6) return n.toLocaleString('en-US', { maximumFractionDigits: 0 });
  return Number(n.toFixed(digits)).toString();
}

export function fmtMs(ms) {
  if (ms === null || ms === undefined) return '—';
  if (ms < 1) return `${(ms * 1000).toFixed(0)}µs`;
  if (ms < 1000) return `${Math.round(ms)}ms`;
  return `${(ms / 1000).toFixed(2)}s`;
}

/** Epoch milliseconds, if the number plausibly is one. */
export function maybeDate(v) {
  if (typeof v !== 'number') return null;
  if (v < 1e12 || v > 4e12) return null;
  return new Date(v).toISOString().replace('T', ' ').replace('.000Z', 'Z');
}

export function truncate(text, max = 110) {
  const s = String(text);
  return s.length > max ? s.slice(0, max - 1) + '…' : s;
}

export function pretty(value) {
  return JSON.stringify(value, null, 2);
}

/** A <pre> of pretty JSON, syntax-highlighted with the editor's tokeniser. */
export function jsonBlock(value) {
  const text = typeof value === 'string' ? value : pretty(value);
  const node = el('pre', { class: 'json mono' });
  node.innerHTML = highlightJSON(text);
  return node;
}

export function escapeHtml(raw) {
  return String(raw)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;');
}

/**
 * JSON highlighter. Hand-rolled, one pass, no dependency: scan for strings
 * first (so punctuation inside them is never mistaken for structure), then
 * numbers, literals and punctuation.
 */
export function highlightJSON(src) {
  const pattern = /("(?:\\.|[^"\\])*"\s*:)|("(?:\\.|[^"\\])*")|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)|(\btrue\b|\bfalse\b|\bnull\b)|([{}\[\],:])/g;
  let out = '';
  let last = 0;
  let m;
  while ((m = pattern.exec(src)) !== null) {
    out += escapeHtml(src.slice(last, m.index));
    const [whole, key, str, num, lit, punct] = m;
    if (key) out += `<span class="tok-key">${escapeHtml(whole)}</span>`;
    else if (str) out += `<span class="tok-str">${escapeHtml(whole)}</span>`;
    else if (num) out += `<span class="tok-num">${escapeHtml(whole)}</span>`;
    else if (lit) out += `<span class="tok-lit">${escapeHtml(whole)}</span>`;
    else if (punct) out += `<span class="tok-punct">${escapeHtml(whole)}</span>`;
    last = m.index + whole.length;
  }
  out += escapeHtml(src.slice(last));
  return out;
}

/**
 * Highlighter for `wagon-expr` source: the accessors and rank features of
 * SPEC.md get the function colour, everything else falls out of the grammar.
 */
export function highlightExpr(src) {
  const pattern = /("(?:\\.|[^"\\])*")|(\b[a-zA-Z_][a-zA-Z0-9_]*\b)(\s*\()?|(-?\b\d+(?:\.\d+)?(?:[eE][+-]?\d+)?\b)|([+\-*/%<>=!&|?:]+)|([(){}\[\],])/g;
  let out = '';
  let last = 0;
  let m;
  while ((m = pattern.exec(src)) !== null) {
    out += escapeHtml(src.slice(last, m.index));
    const [whole, str, ident, call, num, op, punct] = m;
    if (str) out += `<span class="tok-str">${escapeHtml(whole)}</span>`;
    else if (ident && call) out += `<span class="tok-fn">${escapeHtml(ident)}</span><span class="tok-punct">${escapeHtml(call)}</span>`;
    else if (ident) {
      const cls = /^(true|false|null)$/.test(ident) ? 'tok-lit' : 'tok-key';
      out += `<span class="${cls}">${escapeHtml(ident)}</span>`;
    } else if (num) out += `<span class="tok-num">${escapeHtml(whole)}</span>`;
    else if (op) out += `<span class="tok-op">${escapeHtml(whole)}</span>`;
    else if (punct) out += `<span class="tok-punct">${escapeHtml(whole)}</span>`;
    last = m.index + whole.length;
  }
  out += escapeHtml(src.slice(last));
  return out;
}

/** Copy text, reporting whether it worked; no silent failure. */
export async function copy(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}
