// Indices: the declared schema, the stats, and the two lifecycle operations.
//
// Wagon has no dynamic mapping — a field whose type depends on whichever
// document arrived first is an operational hazard — so creating an index means
// handing it a schema.

import {
  el, panel, stat, table, clear, fmtInt, errorBox, okBox, empty, jsonBlock,
} from '../dom.js';
import { api } from '../api.js';
import { Editor, editorFoot } from '../editor.js';
import { postsSchema } from '../examples.js';

export default {
  id: 'indices',
  title: 'Indices',

  async mount(root, ctx) {
    const list = el('div');
    const detail = el('div');
    const create = el('div');

    root.append(el('div', { class: 'stack' }, [
      el('div', { class: 'split grid' }, [
        panel('Indices', list, [
          el('button', { class: 'chip', text: 'reload', onclick: async () => {
            ctx.invalidate();
            await ctx.reloadIndices();
            await drawList(list, ctx, detail);
          } }),
        ]),
        el('div', { id: 'index-detail' }, [detail]),
      ]),
      panel('Create an index', create),
    ]));

    drawCreate(create, ctx, list, detail);
    await drawList(list, ctx, detail);
  },
};

async function drawList(node, ctx, detail) {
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
    node.append(empty('No indices yet.'));
    clear(detail);
    return;
  }

  const rows = names.map((name) => el('tr', {}, [
    el('td', {}, [
      el('a', {
        href: '#/indices',
        text: name,
        onclick: (ev) => { ev.preventDefault(); ctx.setIndex(name); },
      }),
    ]),
    el('td', {}, [name === ctx.state.index ? el('span', { class: 'tag on', text: 'selected' }) : '']),
  ]));
  node.append(table(['index', ''], rows));

  if (ctx.state.index) await drawDetail(detail, ctx);
}

async function drawDetail(node, ctx) {
  clear(node);
  const index = ctx.state.index;
  if (!index) { node.append(empty('No index selected.')); return; }

  let info;
  try {
    info = await ctx.schema(index, { fresh: true });
  } catch (err) {
    node.append(panel(index, [errorBox(err)]));
    return;
  }

  const { schema, stats } = info;
  const statsGrid = el('div', { class: 'grid cols-3' }, [
    stat('Indexed documents', fmtInt(stats.num_docs), { sub: 'Tantivy index' }),
    stat('Doc store records', fmtInt(stats.num_doc_store_records), { sub: 'versioned, read-your-writes' }),
    stat('Counter rows', fmtInt(stats.num_counter_records), { sub: 'mutated in place' }),
    stat('Committed offset', fmtInt(stats.committed_offset), { sub: 'what readers see' }),
    stat('Last offset', fmtInt(stats.last_offset), { sub: 'what the writer has applied' }),
    stat('Commit interval', `${fmtInt(schema.commit_interval_ms ?? 1000)}ms`, { sub: 'schema.commit_interval_ms' }),
  ]);

  const fieldRows = (schema.fields || []).map((f) => el('tr', {}, [
    el('td', {}, [
      el('span', { text: f.name }),
      f.name === schema.id_field ? el('span', { class: 'tag on', text: 'id', style: 'margin-left:5px' }) : null,
    ]),
    el('td', { text: f.type }),
    el('td', {}, [
      f.fast ? el('span', { class: 'tag ok', text: 'fast' }) : null,
      f.indexed === false ? el('span', { class: 'tag', text: 'not indexed' }) : null,
      f.stored === false ? el('span', { class: 'tag', text: 'not stored' }) : null,
      f.multi ? el('span', { class: 'tag', text: 'multi' }) : null,
      f.positions ? el('span', { class: 'tag', text: 'positions' }) : null,
      f.search_as_you_type ? el('span', { class: 'tag', text: 'sayt' }) : null,
      f.lowercase ? el('span', { class: 'tag', text: 'lowercase' }) : null,
    ]),
    el('td', { text: f.analyzer || '—' }),
  ]));

  const counterRows = (schema.counters || []).map((c) => el('tr', {}, [
    el('td', { text: c.name }),
    el('td', { text: c.type }),
    el('td', { class: 'num', text: c.default === null || c.default === undefined ? '—' : String(c.default) }),
  ]));

  const fastNote = (schema.fields || []).some((f) => f.fast)
    ? 'Fast fields are columnar. Sort, aggregations and ranking expressions can only read these.'
    : 'No fast fields: this index cannot sort, aggregate or rank by a field value.';

  node.append(panel(`${index} — schema and stats`, [
    statsGrid,
    el('h3', { class: 'tiny muted', style: 'margin:14px 0 4px', text: 'FIELDS' }),
    el('p', { class: 'panel-note tiny', text: fastNote }),
    table(['field', 'type', 'flags', 'analyzer'], fieldRows),
    el('h3', { class: 'tiny muted', style: 'margin:14px 0 4px', text: 'COUNTERS' }),
    counterRows.length
      ? table(['counter', 'type', { label: 'default', num: true }], counterRows)
      : empty('No counters declared. Counter updates would be rejected.'),
    el('details', { class: 'src' }, [
      el('summary', { text: 'raw schema JSON' }),
      jsonBlock(schema),
    ]),
    el('div', { class: 'row end', style: 'margin-top:12px' }, [
      el('button', {
        class: 'chip',
        text: 'refresh (commit now)',
        title: 'POST /v1/indices/{index}/_refresh — make every write so far searchable',
        onclick: async (ev) => {
          const btn = ev.currentTarget;
          btn.disabled = true;
          try {
            await api.refresh(index);
            await drawDetail(node, ctx);
          } catch (err) {
            node.prepend(errorBox(err));
          } finally { btn.disabled = false; }
        },
      }),
    ]),
    deleteBox(index, ctx),
  ]));
}

/** Delete needs the index name typed out. An index is three stores and a log. */
function deleteBox(index, ctx) {
  const input = el('input', { type: 'text', placeholder: index, 'aria-label': `type ${index} to confirm deletion` });
  const button = el('button', { class: 'danger', text: 'Delete index', disabled: true });
  const result = el('div');
  input.addEventListener('input', () => { button.disabled = input.value !== index; });
  button.addEventListener('click', async () => {
    button.disabled = true;
    clear(result);
    try {
      await api.deleteIndex(index);
      ctx.invalidate(index);
      await ctx.reloadIndices();
      ctx.rerender();
    } catch (err) {
      result.append(errorBox(err));
      button.disabled = false;
    }
  });
  return el('div', { style: 'margin-top:14px;border-top:1px solid var(--border-2);padding-top:10px' }, [
    el('p', { class: 'panel-note tiny', html: `Deleting removes the index, the counter store, the doc store and the log. Type <code>${index}</code> to confirm.` }),
    el('div', { class: 'row' }, [input, button]),
    result,
  ]);
}

function drawCreate(node, ctx, list, detail) {
  const name = el('input', { type: 'text', placeholder: 'index name', 'aria-label': 'new index name' });
  const result = el('div');
  const editor = new Editor({
    language: 'json',
    rows: 16,
    value: JSON.stringify(postsSchema, null, 2),
    onRun: () => submit(),
  });

  const file = el('input', { type: 'file', accept: '.json,application/json', 'aria-label': 'upload a schema JSON file' });
  file.addEventListener('change', async () => {
    const chosen = file.files && file.files[0];
    if (!chosen) return;
    const text = await chosen.text();
    editor.set(text);
    clear(result);
    try {
      const parsed = JSON.parse(text);
      if (parsed.name && !name.value) name.value = parsed.name;
      result.append(okBox(`loaded ${chosen.name} (${text.length} bytes)`));
    } catch (err) {
      result.append(errorBox({ name: 'SyntaxError', message: `${chosen.name} is not valid JSON: ${err.message}` }));
    }
  });

  async function submit() {
    clear(result);
    let schema;
    try {
      schema = editor.json();
    } catch (err) {
      result.append(errorBox(err));
      return;
    }
    const target = name.value.trim() || schema.name;
    if (!target) {
      result.append(errorBox({ name: 'bad_request', message: 'give the index a name, in the field or as `name` in the schema' }));
      return;
    }
    // The API rejects a schema whose `name` disagrees with the path, so the
    // name field wins: it is the one the operator just typed.
    const body = schema.name && schema.name !== target ? { ...schema, name: target } : schema;
    try {
      const { data, status } = await api.createIndex(target, body);
      result.append(okBox(
        status === 201
          ? `created ${data.index} — PUT /v1/indices/${data.index} 201`
          : `${data.index} already existed with an identical schema — 200, no change`,
      ));
      // Redraw the list and the detail in place rather than re-mounting the
      // view, so the message above survives long enough to be read.
      ctx.invalidate(target);
      await ctx.reloadIndices();
      ctx.setIndexQuietly(target);
      await drawList(list, ctx, detail);
    } catch (err) {
      result.append(errorBox(err));
    }
  }

  node.append(
    el('p', { class: 'panel-note', html: 'Paste or upload an <code>IndexSchema</code>. The name field wins over the schema\'s own <code>name</code>. Re-sending an identical schema is a no-op; a different one for an existing index is a 409.' }),
    el('div', { class: 'row', style: 'margin-bottom:8px' }, [
      name,
      file,
      el('button', { class: 'chip', text: 'posts preset', onclick: () => { editor.set(JSON.stringify(postsSchema, null, 2)); name.value = name.value || 'posts'; } }),
      el('button', { class: 'chip', text: 'format', onclick: () => { const err = editor.format(); clear(result); if (err) result.append(errorBox(err)); } }),
    ]),
    editor.node,
    editorFoot([el('button', { class: 'primary', text: 'Create index', onclick: submit })]),
    result,
  );
}
