// Search explorer: a query editor, the example library, and the hits.
//
// The examples are generated from the live schema and from real term values in
// the index, so clicking one returns rows rather than an empty table.

import {
  el, panel, table, clear, fmtInt, fmtMs, fmtNum, errorBox, empty, jsonBlock,
  truncate, maybeDate, pretty,
} from '../dom.js';
import { api } from '../api.js';
import { perIndex } from '../session.js';
import { Editor, editorFoot } from '../editor.js';
import { buildExamples, sampleValues } from '../examples.js';

const STARTING_QUERY = {
  query: { type: 'match_all' },
  size: 10,
  track_total_hits: true,
};

const sessions = perIndex();   // {query}

export default {
  id: 'search',
  title: 'Search',

  async mount(root, ctx) {
    const index = ctx.state.index;
    if (!index) {
      root.append(empty('No index selected. Create one on the Indices view.'));
      return;
    }

    const session = sessions(index);
    const results = el('div');
    const library = el('div');
    const editor = new Editor({
      language: 'json',
      rows: 18,
      value: session.query || pretty(STARTING_QUERY),
      onRun: () => run(),
      onChange: (src) => { session.query = src; },
    });

    const runButton = el('button', { class: 'primary', text: 'Run search', onclick: () => run() });

    root.append(el('div', { class: 'split grid' }, [
      el('div', { class: 'stack' }, [
        panel('Query', [
          el('p', { class: 'panel-note tiny', html: `<code>POST /v1/indices/${index}/_search</code> — a <code>SearchRequest</code>. <code>index</code> is taken from the path.` }),
          editor.node,
          editorFoot([
            runButton,
            el('button', { class: 'chip', text: 'format', onclick: () => { const err = editor.format(); if (err) { clear(results); results.append(errorBox(err)); } } }),
            el('button', { class: 'chip', text: 'count only', title: 'POST _count with the same query', onclick: () => count() }),
            el('button', { class: 'chip', text: 'reset', onclick: () => editor.set(pretty(STARTING_QUERY)) }),
          ]),
        ]),
        panel('Example queries', library, [
          el('span', { class: 'tiny muted', text: 'built from this index' }),
        ]),
      ]),
      el('div', { class: 'stack' }, [results]),
    ]));

    results.append(empty('Run a query, or pick an example.'));
    drawLibrary(library, ctx, editor, run, el('span'));

    async function run() {
      let body;
      try {
        body = editor.json();
      } catch (err) {
        clear(results);
        results.append(errorBox(err));
        return;
      }
      runButton.disabled = true;
      clear(results);
      results.append(el('div', { class: 'empty', text: 'searching…' }));
      const started = performance.now();
      try {
        const { data } = await api.search(index, body);
        const clientMs = performance.now() - started;
        clear(results);
        results.append(renderResponse(data, { clientMs, index, editor, run }));
      } catch (err) {
        clear(results);
        results.append(errorBox(err));
      } finally {
        runButton.disabled = false;
      }
    }

    async function count() {
      let body;
      try { body = editor.json(); } catch (err) { clear(results); results.append(errorBox(err)); return; }
      clear(results);
      try {
        const { data } = await api.count(index, { query: body.query });
        results.append(panel('Count', [
          el('p', { class: 'mono', text: `${fmtInt(data.count)} documents match in ${data.index}` }),
          el('p', { class: 'panel-note tiny', html: '<code>POST _count</code> takes only the query — no size, sort, collapse or aggregations.' }),
        ]));
      } catch (err) {
        results.append(errorBox(err));
      }
    }
  },
};

async function drawLibrary(node, ctx, editor, run) {
  clear(node);
  node.append(el('div', { class: 'empty', text: 'sampling the index…' }));
  let info = null;
  try {
    info = await ctx.schema();
  } catch (err) {
    clear(node);
    node.append(errorBox(err));
    return;
  }
  const samples = await sampleValues(ctx.state.index, info.schema);
  const groups = buildExamples(info.schema, samples);

  clear(node);
  node.append(el('p', { class: 'panel-note tiny', html: 'Every entry is the real AST from <code>wagon_core::query::Query</code>, aimed at this index\'s fields.' }));
  for (const group of groups) {
    const buttons = group.items.map((item) => el('button', {
      class: 'chip',
      text: item.name,
      title: item.note,
      onclick: () => {
        editor.set(pretty(item.request));
        run();
      },
    }));
    node.append(el('div', { class: 'example-group' }, [
      el('h3', { text: group.title }),
      el('div', { class: 'snippet-btns' }, buttons),
    ]));
  }
}

export function renderResponse(data, { clientMs, index, editor, run } = {}) {
  const wrap = el('div', { class: 'stack' });

  const timing = el('div', { class: 'row tight' }, [
    el('span', { class: 'pill', html: `<span class="dot"></span>${fmtInt(data.total)} total` }),
    el('span', { class: 'pill', html: `<span class="dot"></span>${fmtInt(data.hits.length)} hits returned` }),
    el('span', { class: 'pill', html: `<span class="dot"></span>took_ms ${data.took_ms}` }),
    clientMs !== undefined ? el('span', { class: 'pill', html: `<span class="dot"></span>round trip ${fmtMs(clientMs)}` }) : null,
    data.timed_out
      ? el('span', { class: 'pill pill-warn', html: '<span class="dot"></span>timed_out — hits are partial' })
      : el('span', { class: 'pill pill-ok', html: '<span class="dot"></span>complete' }),
  ]);

  const rows = [];
  for (const hit of data.hits) {
    rows.push(hitRow(hit, false));
    for (const inner of hit.inner_hits || []) rows.push(hitRow(inner, true));
  }

  const body = [
    timing,
    data.hits.length
      ? table(
        ['', 'id', { label: 'score', num: true }, 'sort values', 'source'],
        rows,
      )
      : empty('No hits.'),
  ];

  if (data.cursor) {
    body.push(el('div', { class: 'row', style: 'margin-top:8px' }, [
      el('span', { class: 'tiny muted', text: 'cursor:' }),
      el('code', { class: 'tiny', text: truncate(data.cursor, 48) }),
      editor && run
        ? el('button', {
          class: 'chip',
          text: 'next page',
          onclick: () => {
            try {
              const current = editor.json();
              current.cursor = data.cursor;
              editor.set(pretty(current));
              run();
            } catch { /* the editor already shows why it will not parse */ }
          },
        })
        : null,
    ]));
  }

  if (data.aggs && Object.keys(data.aggs).length) {
    body.push(el('details', { class: 'src', open: true }, [
      el('summary', { text: `aggregations (${Object.keys(data.aggs).join(', ')})` }),
      jsonBlock(data.aggs),
    ]));
  }

  body.push(el('details', { class: 'src' }, [
    el('summary', { text: 'raw response' }),
    jsonBlock(data),
  ]));

  wrap.append(panel(`Results — ${index || ''}`, body));
  return wrap;
}

function hitRow(hit, inner) {
  const source = hit.source || {};
  const summary = Object.entries(source)
    .filter(([, v]) => v !== null && v !== undefined)
    .slice(0, 6)
    .map(([k, v]) => `${k}=${formatValue(v)}`)
    .join('  ');

  const cell = el('td', { class: inner ? 'indent' : null }, [
    el('div', { class: 'mono tiny clamp-2', text: truncate(summary, 220) }),
    Object.keys(source).length
      ? el('details', { class: 'src' }, [el('summary', { text: '_source' }), jsonBlock(source)])
      : null,
  ]);

  return el('tr', { class: inner ? 'sub-row' : null }, [
    el('td', { class: 'tiny muted', text: inner ? 'inner' : '' }),
    el('td', { class: 'mono', text: hit.id }),
    el('td', { class: 'num mono', text: fmtNum(hit.score, 5) }),
    el('td', { class: 'mono tiny', text: (hit.sort_values || []).map((v) => formatValue(v)).join(', ') || '—' }),
    cell,
  ]);
}

function formatValue(v) {
  if (v === null) return 'null';
  if (Array.isArray(v)) return `[${v.map(formatValue).join(', ')}]`;
  if (typeof v === 'number') {
    const asDate = maybeDate(v);
    return asDate ? `${v} (${asDate})` : fmtNum(v, 4);
  }
  if (typeof v === 'object') return JSON.stringify(v);
  return String(v);
}

export { formatValue };
