// Counters: read them, change them, and watch a score move without a reindex.
//
// This is the engine's reason to exist — "a like must not cost a reindex" —
// so the view ends with a demonstration that runs the whole loop and shows the
// numbers that did and did not change.

import {
  el, panel, table, clear, fmtInt, fmtNum, fmtMs, errorBox, okBox, empty, jsonBlock,
} from '../dom.js';
import { api } from '../api.js';
import { perIndex } from '../session.js';
import { roles } from '../examples.js';

const KINDS = {
  incr: { fields: ['by'], note: 'Add to the current value. The like, the view, the share.' },
  set: { fields: ['value'], note: 'Overwrite the value.' },
  add_to_set: { fields: ['values'], note: 'Union into an i64_set counter.' },
  remove_from_set: { fields: ['values'], note: 'Remove members from an i64_set counter.' },
  trim_set: { fields: ['max'], note: 'Cap the set\'s size, so a hot document cannot grow without bound.' },
};

const sessions = perIndex();   // {id}

export default {
  id: 'counters',
  title: 'Counters',

  async mount(root, ctx) {
    const index = ctx.state.index;
    if (!index) { root.append(empty('No index selected.')); return; }

    let info;
    try { info = await ctx.schema(); } catch (err) { root.append(errorBox(err)); return; }
    const schema = info.schema;
    const counters = schema.counters || [];
    const session = sessions(index);

    const idInput = el('input', { type: 'text', value: session.id || '', placeholder: 'document id', 'aria-label': 'document id' });
    const current = el('div');
    const opsBox = el('div');
    const proof = el('div');

    idInput.addEventListener('change', () => { session.id = idInput.value.trim(); });

    root.append(el('div', { class: 'stack' }, [
      panel('Document', [
        el('p', { class: 'panel-note tiny', html: 'Counters live in their own store, keyed by document id, and are read live during scoring. <code>GET /v1/indices/{index}/_counters/{id}</code> reads them back directly; this panel still reads them with a <code>sort: _expr</code> search, which is what you had to do before that route existed — see the request below.' }),
        el('div', { class: 'row' }, [
          idInput,
          el('button', { class: 'primary', text: 'Load counters', onclick: () => loadCounters() }),
          el('button', { class: 'chip', text: 'pick a document', onclick: () => pickDocument() }),
        ]),
        current,
      ]),
      el('div', { class: 'split-wide grid' }, [
        panel('Apply counter ops', opsBox),
        panel('No reindex: the demonstration', proof),
      ]),
    ]));

    if (!counters.length) {
      current.append(empty('This index declares no counters, so counter writes are rejected.'));
    } else {
      current.append(empty('Load a document to see its counters.'));
    }

    drawOps(opsBox, index, counters, () => loadCounters());
    drawProof(proof, index, schema, idInput);

    async function pickDocument() {
      clear(current);
      try {
        const { data } = await api.search(index, { query: { type: 'match_all' }, size: 1, source: [schema.id_field || 'id'] });
        if (!data.hits.length) { current.append(empty('The index is empty.')); return; }
        idInput.value = data.hits[0].id;
        session.id = idInput.value;
        await loadCounters();
      } catch (err) { current.append(errorBox(err)); }
    }

    async function loadCounters() {
      const id = idInput.value.trim();
      session.id = id;
      clear(current);
      if (!id) { current.append(empty('Give a document id.')); return; }
      try {
        const { values, request } = await readCounters(index, schema, id);
        if (values === null) {
          current.append(empty(`No document matched id ${id} in the index. Counters are keyed by id; an uncommitted document is not searchable yet.`));
          return;
        }
        const rows = counters.map((c) => {
          const v = values[c.name];
          return el('tr', {}, [
            el('td', { class: 'mono', text: c.name }),
            el('td', { text: c.type }),
            el('td', { class: 'num mono', text: v === null || v === undefined ? '—' : fmtNum(v, 4) }),
            el('td', { class: 'tiny muted', text: c.type === 'i64_set' ? 'set size; the members are in GET _counters/{id}' : (c.default !== null && c.default !== undefined ? `default ${c.default}` : '') }),
          ]);
        });
        current.append(
          table(['counter', 'type', { label: 'value', num: true }, ''], rows),
          el('details', { class: 'src' }, [el('summary', { text: 'how the dashboard read this' }), jsonBlock(request)]),
        );
      } catch (err) { current.append(errorBox(err)); }
    }
  },
};

/**
 * Read a document's counters. The API has no counter read route, so each
 * counter becomes an `_expr` sort key and comes back in `sort_values`; a set
 * counter is read as `size()` because an array is not a sort value.
 */
export async function readCounters(index, schema, id) {
  const counters = schema.counters || [];
  const sort = counters.map((c) => ({
    field: '_expr',
    expr: c.type === 'i64_set' ? `size(counter("${c.name}"))` : `counter("${c.name}")`,
  }));
  const request = {
    query: { type: 'term', field: schema.id_field || 'id', value: id },
    size: 1,
    source: [],
    sort,
  };
  const { data } = await api.search(index, request);
  if (!data.hits.length) return { values: null, request };
  const sortValues = data.hits[0].sort_values || [];
  const values = {};
  counters.forEach((c, i) => { values[c.name] = sortValues[i]; });
  return { values, request, hit: data.hits[0] };
}

function drawOps(node, index, counters, afterApply) {
  const session = sessions(index);
  const result = el('div');
  const list = [];
  const listNode = el('div', { class: 'stack' });

  const kindSelect = el('select', { 'aria-label': 'op kind' },
    Object.keys(KINDS).map((k) => el('option', { value: k, text: k })));
  const nameSelect = el('select', { 'aria-label': 'counter name' },
    counters.map((c) => el('option', { value: c.name, text: `${c.name} (${c.type})` })));
  const valueInput = el('input', { type: 'text', value: '1', style: 'width:110px', 'aria-label': 'value' });
  const hint = el('span', { class: 'tiny muted' });
  const idInput = el('input', { type: 'text', value: session.id || '', placeholder: 'document id', 'aria-label': 'document id for the ops' });

  function refreshHint() {
    const kind = kindSelect.value;
    const spec = KINDS[kind];
    hint.textContent = `${spec.fields.join(', ')} — ${spec.note}`;
    valueInput.placeholder = spec.fields[0] === 'values' ? '4711, 4712' : spec.fields[0];
  }
  kindSelect.addEventListener('change', refreshHint);
  refreshHint();

  function addOp() {
    const kind = kindSelect.value;
    const spec = KINDS[kind];
    const op = { kind, name: nameSelect.value };
    const raw = valueInput.value.trim();
    const key = spec.fields[0];
    if (key === 'values') {
      op.values = raw.split(/[,\s]+/).filter(Boolean).map(Number);
    } else {
      op[key] = Number(raw);
    }
    list.push(op);
    renderList();
  }

  function renderList() {
    clear(listNode);
    if (!list.length) { listNode.append(empty('No ops staged.')); return; }
    listNode.append(jsonBlock(list));
    listNode.append(el('div', { class: 'row end' }, [
      el('button', { class: 'chip', text: 'clear', onclick: () => { list.length = 0; renderList(); } }),
    ]));
  }

  async function apply() {
    clear(result);
    const id = idInput.value.trim() || session.id;
    if (!id) { result.append(errorBox({ name: 'bad_request', message: 'give a document id' })); return; }
    if (!list.length) { result.append(errorBox({ name: 'bad_request', message: 'counters needs at least one op' })); return; }
    try {
      const { data, ms } = await api.counters(index, { id, ops: list });
      result.append(okBox(`${data.result} at log offset ${data.offset} in ${fmtMs(ms)} — no commit, no reindex`));
      session.id = id;
      list.length = 0;
      renderList();
      await afterApply();
    } catch (err) { result.append(errorBox(err)); }
  }

  node.append(
    el('p', { class: 'panel-note tiny', html: 'A counter write is an event on the ordered log like any other, but it mutates a column in place: no document is rewritten and no commit is needed.' }),
    counters.length ? el('div', { class: 'stack' }, [
      el('div', { class: 'row' }, [idInput]),
      el('div', { class: 'row' }, [kindSelect, nameSelect, valueInput,
        el('button', { class: 'chip', text: 'stage op', onclick: addOp })]),
      hint,
      listNode,
      el('div', { class: 'row end' }, [el('button', { class: 'primary', text: 'Apply ops', onclick: apply })]),
      result,
    ]) : empty('This index declares no counters.'),
  );
  renderList();
}

/**
 * The argument, run end to end: score the document, bump a counter, score it
 * again with the same query, and show what moved and what did not.
 */
function drawProof(node, index, schema, idInput) {
  const session = sessions(index);
  const r = roles(schema);
  const counter = (r.counter || { name: 'likes' }).name;
  const byInput = el('input', { type: 'number', value: '100', style: 'width:80px', 'aria-label': 'increment' });
  const counterSelect = el('select', { 'aria-label': 'counter' },
    (schema.counters || []).filter((c) => c.type !== 'i64_set')
      .map((c) => el('option', { value: c.name, text: c.name, selected: c.name === counter })));
  const out = el('div');

  async function demonstrate() {
    const id = idInput.value.trim() || session.id;
    clear(out);
    if (!id) { out.append(errorBox({ name: 'bad_request', message: 'load a document first' })); return; }
    const name = counterSelect.value;
    const by = Number(byInput.value) || 1;

    // Read the counter first, so the pivot can be put where the document
    // actually sits. `saturation` flattens out well past its pivot: with a
    // pivot of 50 and a counter of 4000, a like genuinely moves nothing, and a
    // demonstration that hides that would be a lie about the maths.
    let pivot = 50;
    try {
      const { values } = await readCounters(index, schema, id);
      if (values && Number.isFinite(values[name])) pivot = Math.max(1, Math.round(values[name] || 50));
    } catch { /* fall back to the default pivot */ }

    const expr = `score() * (1.0 + saturation(counter("${name}"), ${pivot}.0))`;
    const query = {
      query: {
        type: 'script_score',
        query: { type: 'term', field: schema.id_field || 'id', value: id },
        expr,
        mode: 'replace',
      },
      size: 1,
      source: [],
      sort: [{ field: '_expr', expr: `counter("${name}")` }],
    };
    // The same expression over the whole index, to see the document move.
    const feed = {
      query: { type: 'script_score', query: { type: 'match_all' }, expr, mode: 'replace' },
      size: 50,
      source: [],
    };
    const rankOf = (hits) => {
      const at = hits.findIndex((h) => h.id === id);
      return at < 0 ? null : at + 1;
    };

    const steps = el('div');
    out.append(panel('Cause and effect', [
      el('p', { class: 'panel-note tiny', html: `Scoring <code>${id}</code> with <code>${expr}</code>, bumping <code>${name}</code> by ${by}, and scoring again. The pivot is this document's current <code>${name}</code>, which is where <code>saturation</code> is most sensitive. No <code>?refresh</code>, no commit.` }),
      steps,
    ]));

    const add = (n, what, detail, done = true) => {
      steps.append(el('div', { class: `proof-step ${done ? 'done' : ''}` }, [
        el('div', { class: 'n', text: String(n) }),
        el('div', {}, [
          el('div', { class: 'what', text: what }),
          detail ? el('div', { class: 'detail', text: detail }) : null,
        ]),
      ]));
    };

    try {
      const beforeIndex = (await api.getIndex(index)).data.stats;
      const beforeDoc = await api.getDoc(index, id).then((r) => r.data).catch(() => null);
      const beforeSearch = await api.search(index, query);
      if (!beforeSearch.data.hits.length) {
        out.append(errorBox({ name: 'not_found', message: `${id} is not in the searchable index — index a document with that id first` }));
        return;
      }
      const scoreBefore = beforeSearch.data.hits[0].score;
      const counterBefore = (beforeSearch.data.hits[0].sort_values || [])[0];
      const rankBefore = rankOf((await api.search(index, feed)).data.hits);
      add(1, `Scored ${id}`, `score ${fmtNum(scoreBefore, 6)} · counter("${name}") = ${fmtNum(counterBefore, 0)} · ` +
        `rank ${rankBefore === null ? 'outside the top 50' : `#${rankBefore} of 50`} · doc store version ${beforeDoc ? beforeDoc.version : '—'}`);

      const bump = await api.counters(index, { id, ops: [{ kind: 'incr', name, by }] });
      add(2, `Bumped counter("${name}") by ${by}`, `POST _counters → ${bump.data.result} at offset ${bump.data.offset}, ${fmtMs(bump.ms)}. No refresh requested.`);

      const afterSearch = await api.search(index, query);
      const scoreAfter = afterSearch.data.hits[0].score;
      const counterAfter = (afterSearch.data.hits[0].sort_values || [])[0];
      const delta = scoreAfter - scoreBefore;
      const rankAfter = rankOf((await api.search(index, feed)).data.hits);
      const moved = rankBefore !== null && rankAfter !== null && rankBefore !== rankAfter;
      add(3, 'Scored it again with the same query',
        `score ${fmtNum(scoreAfter, 6)} (${delta >= 0 ? '+' : ''}${fmtNum(delta, 6)}) · counter("${name}") = ${fmtNum(counterAfter, 0)} · ` +
        `rank ${rankAfter === null ? 'outside the top 50' : `#${rankAfter}`}${moved ? ` (was #${rankBefore})` : ' (unchanged)'}`);

      const afterDoc = await api.getDoc(index, id).then((r) => r.data).catch(() => null);
      const afterIndex = (await api.getIndex(index)).data.stats;
      const sameVersion = beforeDoc && afterDoc && beforeDoc.version === afterDoc.version;
      const sameDocs = beforeIndex.num_docs === afterIndex.num_docs;
      add(4, 'Nothing was reindexed',
        `doc store version ${beforeDoc ? beforeDoc.version : '—'} → ${afterDoc ? afterDoc.version : '—'}${sameVersion ? ' (unchanged)' : ' (CHANGED)'} · ` +
        `indexed documents ${fmtInt(beforeIndex.num_docs)} → ${fmtInt(afterIndex.num_docs)}${sameDocs ? ' (unchanged)' : ' (CHANGED)'} · ` +
        `counter rows ${fmtInt(beforeIndex.num_counter_records)} → ${fmtInt(afterIndex.num_counter_records)}`,
        sameVersion && sameDocs);

      const verdict = Math.abs(delta) > 1e-9
        ? okBox(`The score changed by ${delta >= 0 ? '+' : ''}${fmtNum(delta, 6)}` +
          `${moved ? `, and ${id} moved from #${rankBefore} to #${rankAfter}` : ''}` +
          ', with the document untouched: the counter was read live during scoring.')
        : el('div', { class: 'error-box' }, [
          el('div', { class: 'etype', text: 'no change' }),
          el('div', { class: 'emsg', text: `The score did not move. saturation(x, ${pivot}) flattens out well past its pivot, so try a bigger increment.` }),
        ]);
      out.append(verdict);
      out.append(el('details', { class: 'src' }, [el('summary', { text: 'the query used both times' }), jsonBlock(query)]));
    } catch (err) {
      out.append(errorBox(err));
    }
  }

  node.append(
    el('p', { class: 'panel-note tiny', html: 'The claim: <em>a like, a view or a share mutates a column in place, and the next query sees it.</em> This runs that loop against the live engine.' }),
    el('div', { class: 'row' }, [
      el('span', { class: 'tiny muted', text: 'bump' }), counterSelect,
      el('span', { class: 'tiny muted', text: 'by' }), byInput,
      el('button', { class: 'primary', text: 'Run the demonstration', onclick: demonstrate }),
    ]),
    out,
  );
  out.append(empty('Load a document above, then run it.'));
}
