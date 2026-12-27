// Ranking playground: edit the expression, run it, watch the order change.
//
// Scoring in Wagon is configuration, not a plugin — an expression compiled once
// and evaluated per document over fast fields, counters and request params. So
// the useful thing a dashboard can do is show the *difference* an edit makes:
// the previous run is kept as the baseline and every hit is shown with where it
// was, where it is now, and how far it moved.

import {
  el, panel, table, clear, fmtInt, fmtNum, fmtMs, errorBox, empty, jsonBlock, pretty,
} from '../dom.js';
import { api } from '../api.js';
import { perIndex } from '../session.js';
import { Editor, editorFoot } from '../editor.js';
import { RANK_FEATURES, EXPR_SNIPPETS, roles, homeFeedRequest } from '../examples.js';

/**
 * Per index, because a before/after across two indices compares nothing.
 * `inputs` is what the editors held; `baseline` is the last run, kept so the
 * next one can be compared against it.
 */
const sessions = perIndex();   // {inputs: {expr, params, base, size, mode}, baseline: {inputs, hits, ...}}

export default {
  id: 'ranking',
  title: 'Ranking',

  async mount(root, ctx) {
    const index = ctx.state.index;
    if (!index) { root.append(empty('No index selected.')); return; }

    let info;
    try { info = await ctx.schema(); } catch (err) { root.append(errorBox(err)); return; }
    const r = roles(info.schema);
    const counter = (r.counter || { name: 'likes' }).name;
    const defaults = {
      expr: `score() * (1.0 + saturation(counter("${counter}"), 50.0))`,
      base: pretty({ type: 'match_all' }),
      params: pretty({}),
      size: 10,
      mode: 'replace',
    };
    const session = sessions(index);
    const start = session.inputs || defaults;

    const output = el('div');
    const snippets = el('div', { class: 'stack' });

    const exprEditor = new Editor({
      language: 'expr', rows: 6, value: start.expr, label: 'Ranking expression',
      onRun: () => run(),
    });
    const baseEditor = new Editor({ language: 'json', rows: 5, value: start.base, onRun: () => run() });
    const paramsEditor = new Editor({ language: 'json', rows: 4, value: start.params, onRun: () => run() });

    const modeSelect = el('select', { 'aria-label': 'score mode' },
      ['replace', 'multiply', 'sum', 'min', 'max'].map((m) =>
        el('option', { value: m, text: m, selected: m === start.mode })));
    const sizeInput = el('input', { type: 'number', value: String(start.size), min: '1', max: '200', style: 'width:72px', 'aria-label': 'size' });
    const runButton = el('button', { class: 'primary', text: 'Run ranking', onclick: () => run() });

    root.append(el('div', { class: 'split grid' }, [
      el('div', { class: 'stack' }, [
        panel('Expression', [
          el('p', { class: 'panel-note tiny', html: 'Compiled once, evaluated per document. Reads <code>field()</code> (fast fields only), <code>counter()</code>, <code>param()</code>, <code>score()</code> and <code>now()</code>.' }),
          exprEditor.node,
          editorFoot([
            runButton,
            el('button', {
              class: 'chip', text: 'home feed expression', title: 'examples/home-feed-query.json',
              onclick: () => { exprEditor.set(homeFeedRequest(info.schema).query.expr); },
            }),
            el('button', {
              class: 'chip', text: 'clear baseline',
              onclick: () => { session.baseline = null; clear(output); output.append(empty('Baseline cleared. The next run becomes the new before.')); },
            }),
          ]),
          el('div', { class: 'row', style: 'margin-top:10px' }, [
            el('div', { class: 'field', style: 'flex:0 0 auto' }, [el('label', { text: 'mode' }), modeSelect]),
            el('div', { class: 'field', style: 'flex:0 0 auto' }, [el('label', { text: 'size' }), sizeInput]),
          ]),
        ]),
        panel('Base query', [
          el('p', { class: 'panel-note tiny', html: 'The inner query the expression scores. <code>score()</code> is this query\'s BM25 score.' }),
          baseEditor.node,
        ]),
        panel('Request params', [
          el('p', { class: 'panel-note tiny', html: 'Visible to the expression as <code>param("name")</code>. Personalisation lives here, not in the index.' }),
          paramsEditor.node,
        ]),
        panel('Snippets', snippets),
      ]),
      el('div', { class: 'stack' }, [output]),
    ]));

    drawSnippets(snippets, exprEditor, info.schema);
    output.append(empty('Run the expression. Run it again after an edit and the before/after appears here.'));

    async function run() {
      let base, params;
      try { base = baseEditor.json(); } catch (err) { show(errorBox(err)); return; }
      try { params = paramsEditor.json(); } catch (err) { show(errorBox(err)); return; }
      const expr = exprEditor.get().trim();
      if (!expr) { show(errorBox({ name: 'expr', message: 'the expression is empty' })); return; }

      const size = Math.max(1, Math.min(200, Number(sizeInput.value) || 10));
      session.inputs = { expr, base: baseEditor.get(), params: paramsEditor.get(), size, mode: modeSelect.value };

      const body = {
        query: { type: 'script_score', query: base, expr, mode: modeSelect.value },
        size,
        params,
        track_total_hits: true,
      };

      runButton.disabled = true;
      show(el('div', { class: 'empty', text: 'scoring…' }));
      const started = performance.now();
      try {
        const { data } = await api.search(index, body);
        const clientMs = performance.now() - started;
        const current = {
          expr,
          mode: body.query.mode,
          // Re-encoded, so reindenting an editor is not a change.
          base: JSON.stringify(base),
          params: JSON.stringify(params),
          hits: data.hits.map((h) => ({ id: h.id, score: h.score, source: h.source })),
          took_ms: data.took_ms,
          total: data.total,
          timed_out: data.timed_out,
          clientMs,
        };
        show(renderRun(current, session.baseline, body));
        session.baseline = current;
      } catch (err) {
        show(errorBox(err));
      } finally {
        runButton.disabled = false;
      }
    }

    function show(node) { clear(output); output.append(node); }
  },
};

function drawSnippets(node, editor, schema) {
  clear(node);
  const r = roles(schema);

  node.append(el('div', {}, [
    el('h3', { class: 'tiny muted', style: 'margin:0 0 5px', text: 'RANK FEATURES' }),
    el('div', { class: 'stack' }, RANK_FEATURES.map((f) => el('div', { class: 'row tight' }, [
      el('button', { class: 'chip', text: f.name, title: f.note, onclick: () => editor.insert(f.call) }),
      el('span', { class: 'formula', text: f.formula }),
    ]))),
  ]));

  node.append(el('div', {}, [
    el('h3', { class: 'tiny muted', style: 'margin:10px 0 5px', text: 'ACCESSORS AND HELPERS' }),
    el('div', { class: 'snippet-btns' }, EXPR_SNIPPETS.map((s) =>
      el('button', { class: 'chip', text: s.name, title: s.note, onclick: () => editor.insert(s.call) }))),
  ]));

  const fastFields = r.fields.filter((f) => f.fast);
  node.append(el('div', {}, [
    el('h3', { class: 'tiny muted', style: 'margin:10px 0 5px', text: 'THIS INDEX' }),
    el('div', { class: 'snippet-btns' }, [
      ...fastFields.map((f) => el('button', {
        class: 'chip', text: `field("${f.name}")`, title: `${f.type}, fast`,
        onclick: () => editor.insert(`field("${f.name}")`),
      })),
      ...r.counters.map((c) => el('button', {
        class: 'chip', text: `counter("${c.name}")`, title: `${c.type}${c.default !== null && c.default !== undefined ? `, default ${c.default}` : ''}`,
        onclick: () => editor.insert(`counter("${c.name}")`),
      })),
    ]),
    fastFields.length
      ? null
      : el('p', { class: 'panel-note tiny', text: 'No fast fields on this index: field() has nothing to read.' }),
  ]));
}

/** Everything a score depends on that the request decides. */
const SCORING_INPUTS = { expr: 'expression', mode: 'mode', base: 'base query', params: 'params' };

function renderRun(current, before, request) {
  const differs = before
    ? Object.keys(SCORING_INPUTS).filter((key) => before[key] !== current[key])
    : [];
  const changed = differs.length > 0;
  const wrap = el('div', { class: 'stack' });

  wrap.append(panel('Scores', [
    el('div', { class: 'row tight', style: 'margin-bottom:8px' }, [
      el('span', { class: 'pill', html: `<span class="dot"></span>${fmtInt(current.total)} matched` }),
      el('span', { class: 'pill', html: `<span class="dot"></span>took_ms ${current.took_ms}` }),
      el('span', { class: 'pill', html: `<span class="dot"></span>round trip ${fmtMs(current.clientMs)}` }),
      el('span', { class: 'pill', html: `<span class="dot"></span>mode ${current.mode}` }),
      current.timed_out ? el('span', { class: 'pill pill-warn', html: '<span class="dot"></span>timed_out' }) : null,
      changed
        ? el('span', { class: 'pill pill-ok', html: `<span class="dot"></span>${differs.map((key) => SCORING_INPUTS[key]).join(', ')} changed — comparing` })
        : null,
      before && !changed
        ? el('span', { class: 'pill', html: '<span class="dot"></span>same inputs as the last run' })
        : null,
    ]),
    changed ? comparison(before, current) : single(current),
    el('details', { class: 'src' }, [el('summary', { text: 'request sent' }), jsonBlock(request)]),
  ]));

  if (differs.includes('expr')) {
    wrap.append(panel('Expression before / after', [
      el('div', { class: 'grid cols-2' }, [
        el('div', {}, [
          el('h3', { class: 'tiny muted', style: 'margin:0 0 4px', text: 'BEFORE' }),
          el('pre', { class: 'json mono wrap', text: before.expr }),
        ]),
        el('div', {}, [
          el('h3', { class: 'tiny muted', style: 'margin:0 0 4px', text: 'AFTER' }),
          el('pre', { class: 'json mono wrap', text: current.expr }),
        ]),
      ]),
    ]));
  }

  return wrap;
}

function single(current) {
  const max = current.hits.reduce((m, h) => Math.max(m, h.score), 0) || 1;
  const rows = current.hits.map((hit, i) => el('tr', {}, [
    el('td', { class: 'num mono', text: String(i + 1) }),
    el('td', { class: 'mono', text: hit.id }),
    el('td', { class: 'num mono', text: fmtNum(hit.score, 5) }),
    el('td', {}, [el('div', { class: 'track', style: 'background:var(--panel-2);border-radius:3px;height:12px;overflow:hidden' }, [
      el('div', { style: `height:100%;background:var(--accent);width:${Math.max(1, (hit.score / max) * 100)}%` }),
    ])]),
  ]));
  return el('div', {}, [
    el('p', { class: 'panel-note tiny', text: 'Change the expression, mode, base query or params and run again to get a before/after.' }),
    current.hits.length ? table([{ label: '#', num: true }, 'id', { label: 'score', num: true }, 'relative'], rows) : empty('No hits.'),
  ]);
}

/** Side by side: where each document was, where it is, and how far it moved. */
function comparison(before, current) {
  const beforeRank = new Map(before.hits.map((h, i) => [h.id, { rank: i + 1, score: h.score }]));
  const afterRank = new Map(current.hits.map((h, i) => [h.id, { rank: i + 1, score: h.score }]));

  const rows = current.hits.map((hit, i) => {
    const was = beforeRank.get(hit.id);
    const rankNow = i + 1;
    const move = was ? was.rank - rankNow : null;
    const scoreDelta = was ? hit.score - was.score : null;
    return el('tr', {}, [
      el('td', { class: 'num mono', text: was ? String(was.rank) : '—' }),
      el('td', { class: 'num mono', text: String(rankNow) }),
      el('td', { class: 'mono', text: hit.id }),
      el('td', { class: 'num mono', text: was ? fmtNum(was.score, 5) : '—' }),
      el('td', { class: 'num mono', text: fmtNum(hit.score, 5) }),
      el('td', { class: 'num mono' }, [deltaSpan(scoreDelta)]),
      el('td', {}, [moveSpan(move, !was)]),
    ]);
  });

  const dropped = before.hits
    .filter((h) => !afterRank.has(h.id))
    .map((h, i) => el('tr', { class: 'sub-row' }, [
      el('td', { class: 'num mono', text: String(beforeRank.get(h.id).rank) }),
      el('td', { class: 'num mono', text: '—' }),
      el('td', { class: 'mono', text: h.id }),
      el('td', { class: 'num mono', text: fmtNum(h.score, 5) }),
      el('td', { class: 'num mono', text: '—' }),
      el('td', { class: 'num mono', text: '—' }),
      el('td', {}, [el('span', { class: 'rank-move delta-down', text: 'left the page' })]),
    ]));

  const moved = rows.length ? current.hits.filter((h) => {
    const was = beforeRank.get(h.id);
    return was && was.rank !== afterRank.get(h.id).rank;
  }).length : 0;

  return el('div', {}, [
    el('p', { class: 'panel-note tiny', text: `${moved} of ${current.hits.length} documents changed position; ${dropped.length} left the page.` }),
    table(
      [{ label: 'was', num: true }, { label: 'now', num: true }, 'id',
        { label: 'score before', num: true }, { label: 'score after', num: true },
        { label: 'Δ score', num: true }, 'move'],
      [...rows, ...dropped],
    ),
  ]);
}

function deltaSpan(delta) {
  if (delta === null) return el('span', { class: 'delta-same', text: 'new' });
  const cls = delta > 1e-9 ? 'delta-up' : delta < -1e-9 ? 'delta-down' : 'delta-same';
  const sign = delta > 0 ? '+' : '';
  return el('span', { class: cls, text: `${sign}${fmtNum(delta, 5)}` });
}

function moveSpan(move, isNew) {
  if (isNew) return el('span', { class: 'rank-move delta-up', text: 'new on the page' });
  if (move === 0) return el('span', { class: 'rank-move delta-same', text: 'held' });
  const up = move > 0;
  return el('span', {
    class: `rank-move ${up ? 'delta-up' : 'delta-down'}`,
    text: `${up ? '▲' : '▼'} ${Math.abs(move)}`,
  });
}
