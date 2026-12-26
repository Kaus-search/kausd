// Aggregations: build them, run them, and read them as tables and bars.
//
// `cardinality` is labelled exact everywhere it appears, because it is:
// every distinct value is counted, never estimated.

import {
  el, panel, table, clear, fmtInt, fmtNum, errorBox, empty, jsonBlock, pretty, svgBars, maybeDate,
} from '../dom.js';
import { api } from '../api.js';
import { perIndex } from '../session.js';
import { Editor, editorFoot } from '../editor.js';
import { buildAggExamples } from '../examples.js';

const sessions = perIndex();   // {aggs, query}

export default {
  id: 'aggs',
  title: 'Aggregations',

  async mount(root, ctx) {
    const index = ctx.state.index;
    if (!index) { root.append(empty('No index selected.')); return; }

    let info;
    try { info = await ctx.schema(); } catch (err) { root.append(errorBox(err)); return; }

    const session = sessions(index);
    const presets = buildAggExamples(info.schema);
    const out = el('div');
    const aggEditor = new Editor({
      language: 'json', rows: 14,
      value: session.aggs || pretty(presets[0].body),
      onRun: () => run(),
      onChange: (v) => { session.aggs = v; },
    });
    const queryEditor = new Editor({
      language: 'json', rows: 4,
      value: session.query || pretty({ type: 'match_all' }),
      onRun: () => run(),
      onChange: (v) => { session.query = v; },
    });

    const runButton = el('button', { class: 'primary', text: 'Run aggregations', onclick: () => run() });

    root.append(el('div', { class: 'split grid' }, [
      el('div', { class: 'stack' }, [
        panel('Aggregations', [
          el('p', { class: 'panel-note tiny', html: 'A map of name to aggregation. Every field an aggregation reads must be <code>fast</code>.' }),
          aggEditor.node,
          editorFoot([
            runButton,
            el('button', { class: 'chip', text: 'format', onclick: () => { const err = aggEditor.format(); if (err) { clear(out); out.append(errorBox(err)); } } }),
          ]),
        ]),
        panel('Scope query', [
          el('p', { class: 'panel-note tiny', text: 'Aggregations run over the documents this query matches.' }),
          queryEditor.node,
        ]),
        panel('Presets', [
          el('div', { class: 'snippet-btns' }, presets.map((p) => el('button', {
            class: 'chip', text: p.name,
            onclick: () => { aggEditor.set(pretty(p.body)); run(); },
          }))),
        ]),
      ]),
      el('div', { class: 'stack' }, [out]),
    ]));

    out.append(empty('Run an aggregation, or pick a preset.'));

    async function run() {
      let aggs, query;
      try { aggs = aggEditor.json(); } catch (err) { clear(out); out.append(errorBox(err)); return; }
      try { query = queryEditor.json(); } catch (err) { clear(out); out.append(errorBox(err)); return; }
      runButton.disabled = true;
      clear(out);
      out.append(el('div', { class: 'empty', text: 'aggregating…' }));
      try {
        const body = { query, size: 0, aggs, track_total_hits: true };
        const { data } = await api.search(index, body);
        clear(out);
        out.append(el('div', { class: 'row tight', style: 'margin-bottom:4px' }, [
          el('span', { class: 'pill', html: `<span class="dot"></span>${fmtInt(data.total)} documents in scope` }),
          el('span', { class: 'pill', html: `<span class="dot"></span>took_ms ${data.took_ms}` }),
          data.timed_out ? el('span', { class: 'pill pill-warn', html: '<span class="dot"></span>timed_out' }) : null,
        ]));
        const names = Object.keys(data.aggs || {});
        if (!names.length) { out.append(empty('The response carried no aggregations.')); }
        for (const name of names) {
          out.append(renderAgg(name, data.aggs[name], aggs[name]));
        }
        out.append(el('details', { class: 'src' }, [el('summary', { text: 'raw response' }), jsonBlock(data)]));
      } catch (err) {
        clear(out);
        out.append(errorBox(err));
      } finally {
        runButton.disabled = false;
      }
    }
  },
};

function renderAgg(name, result, spec) {
  const kind = (spec && spec.type) || inferKind(result);
  const body = [];

  if (kind === 'terms' && result.buckets) {
    const entries = result.buckets.map((b) => ({ label: String(b.key), value: b.doc_count }));
    const total = entries.reduce((sum, e) => sum + e.value, 0);
    body.push(
      svgBars(entries),
      table(['key', { label: 'doc_count', num: true }, { label: 'share', num: true }],
        result.buckets.map((b) => el('tr', {}, [
          el('td', { class: 'mono', text: String(b.key) }),
          el('td', { class: 'num mono', text: fmtInt(b.doc_count) }),
          el('td', { class: 'num mono', text: total ? `${((b.doc_count / total) * 100).toFixed(1)}%` : '—' }),
        ]))),
      el('p', { class: 'panel-note tiny', style: 'margin-top:8px', text: `${result.buckets.length} buckets returned; raise size for more.` }),
    );
  } else if (kind === 'range' && result.buckets) {
    const entries = result.buckets.map((b) => ({ label: String(b.key ?? `${b.from ?? '*'}–${b.to ?? '*'}`), value: b.doc_count }));
    body.push(
      svgBars(entries),
      table(['key', 'from', 'to', { label: 'doc_count', num: true }],
        result.buckets.map((b) => el('tr', {}, [
          el('td', { class: 'mono', text: String(b.key ?? '—') }),
          el('td', { class: 'mono tiny', text: boundary(b.from) }),
          el('td', { class: 'mono tiny', text: boundary(b.to) }),
          el('td', { class: 'num mono', text: fmtInt(b.doc_count) }),
        ]))),
    );
  } else if (kind === 'cardinality') {
    body.push(
      el('div', { class: 'row' }, [
        el('div', { class: 'stat' }, [
          el('span', { class: 'k', text: 'distinct values (exact)' }),
          el('div', { class: 'v', text: fmtInt(result.value) }),
          el('div', { class: 'sub', text: 'counted, not estimated' }),
        ]),
      ]),
    );
  } else if (kind === 'value_count') {
    body.push(el('div', { class: 'row' }, [
      el('div', { class: 'stat' }, [
        el('span', { class: 'k', text: 'values counted' }),
        el('div', { class: 'v', text: fmtInt(result.value) }),
        el('div', { class: 'sub', text: 'every value, so a multi-valued field counts more than once per document' }),
      ]),
    ]));
  } else if (kind === 'stats') {
    const keys = ['count', 'min', 'max', 'avg', 'sum'];
    body.push(
      el('div', { class: 'grid cols-3' }, keys.map((k) => {
        // A date field's min/max is far more readable as a date than as the
        // epoch, so the raw number moves to the sub-line rather than away.
        const asDate = k === 'sum' || k === 'count' ? null : maybeDate(result[k]);
        return el('div', { class: 'stat' }, [
          el('span', { class: 'k', text: k }),
          el('div', { class: 'v', style: asDate ? 'font-size:14px' : null, text: asDate || fmtNum(result[k], 3) }),
          el('div', { class: 'sub', text: asDate ? fmtNum(result[k], 0) : '' }),
        ]);
      })),
    );
  } else if (kind === 'filter') {
    body.push(el('p', { class: 'mono', text: `doc_count ${fmtInt(result.doc_count)}` }));
    for (const [inner, innerResult] of Object.entries(result)) {
      if (inner === 'doc_count') continue;
      body.push(renderAgg(inner, innerResult, spec && spec.aggs ? spec.aggs[inner] : null));
    }
  } else {
    body.push(jsonBlock(result));
  }

  body.push(el('details', { class: 'src' }, [el('summary', { text: 'raw' }), jsonBlock(result)]));
  return panel(`${name} — ${kind}${kind === 'cardinality' ? ' (exact)' : ''}`, body);
}

function inferKind(result) {
  if (result && result.buckets) return 'terms';
  if (result && result.avg !== undefined) return 'stats';
  if (result && result.value !== undefined) return 'cardinality';
  if (result && result.doc_count !== undefined) return 'filter';
  return 'unknown';
}

function boundary(v) {
  if (v === null || v === undefined) return '*';
  const asDate = maybeDate(v);
  return asDate ? `${v} (${asDate})` : fmtNum(v, 2);
}
