// Documents: the doc store, which is a map and therefore immediately
// consistent — a read never waits for a commit, and the version it returns is
// what compare-and-set is for.

import {
  el, panel, table, clear, fmtInt, fmtMs, errorBox, okBox, empty, jsonBlock, pretty, truncate,
} from '../dom.js';
import { api } from '../api.js';
import { perIndex } from '../session.js';
import { Editor, editorFoot } from '../editor.js';

const sessions = perIndex();   // {doc}

export default {
  id: 'documents',
  title: 'Documents',

  async mount(root, ctx) {
    const index = ctx.state.index;
    if (!index) { root.append(empty('No index selected.')); return; }

    let info;
    try { info = await ctx.schema(); } catch (err) { root.append(errorBox(err)); return; }
    const idField = info.schema.id_field || 'id';
    const session = sessions(index);

    const getOut = el('div');
    const mgetOut = el('div');
    const writeOut = el('div');

    const idInput = el('input', { type: 'text', placeholder: 'document id', 'aria-label': 'document id' });
    const idsInput = el('input', { type: 'text', placeholder: 'p1, p2, p3', style: 'flex:1', 'aria-label': 'document ids' });

    const starter = session.doc || pretty(skeleton(info.schema));
    const docEditor = new Editor({ language: 'json', rows: 14, value: starter, onRun: () => indexDoc(), onChange: (v) => { session.doc = v; } });
    const updateEditor = new Editor({
      language: 'json', rows: 8,
      value: pretty({ id: '', ops: [{ kind: 'set', field: 'title', value: 'hello again' }] }),
      onRun: () => updateDoc(),
    });

    const refreshSelect = () => el('select', { 'aria-label': 'refresh' }, [
      el('option', { value: 'true', text: 'refresh=true (commit now)' }),
      el('option', { value: 'wait_for', text: 'refresh=wait_for' }),
      el('option', { value: '', text: 'no refresh' }),
    ]);
    const writeRefresh = refreshSelect();
    const updateRefresh = refreshSelect();
    const ifVersion = el('input', { type: 'text', placeholder: 'if_version', style: 'width:110px', 'aria-label': 'if_version precondition' });

    root.append(el('div', { class: 'stack' }, [
      el('div', { class: 'split-wide grid' }, [
        panel('Get by id', [
          el('p', { class: 'panel-note tiny', html: `<code>GET /v1/indices/${index}/_doc/{id}</code> — served from the doc store, so it does not wait for a commit.` }),
          el('div', { class: 'row' }, [
            idInput,
            el('button', { class: 'primary', text: 'Get', onclick: () => getDoc() }),
            el('button', { class: 'chip', text: 'pick one', onclick: () => pick() }),
            el('button', { class: 'danger', text: 'Delete', onclick: () => deleteDoc() }),
          ]),
          getOut,
        ]),
        panel('mget', [
          el('p', { class: 'panel-note tiny', html: 'A missing id comes back as <code>found: false</code>, not an error.' }),
          el('div', { class: 'row' }, [idsInput, el('button', { class: 'primary', text: 'mget', onclick: () => mget() })]),
          mgetOut,
        ]),
      ]),
      el('div', { class: 'split-wide grid' }, [
        panel('Index a document', [
          el('p', { class: 'panel-note tiny', html: `The body is the document: <code>${idField}</code> plus its fields at the top level. <code>if_version=0</code> is create-if-absent; any other value is compare-and-set.` }),
          el('div', { class: 'row', style: 'margin-bottom:8px' }, [writeRefresh, ifVersion]),
          docEditor.node,
          editorFoot([
            el('button', { class: 'primary', text: 'Index document', onclick: () => indexDoc() }),
            el('button', { class: 'chip', text: 'format', onclick: () => { const err = docEditor.format(); if (err) { clear(writeOut); writeOut.append(errorBox(err)); } } }),
            el('button', { class: 'chip', text: 'skeleton', onclick: () => docEditor.set(pretty(skeleton(info.schema))) }),
          ]),
        ]),
        panel('Field-level update', [
          el('p', { class: 'panel-note tiny', html: 'Ops: <code>set</code>, <code>set_if_absent</code>, <code>unset</code>, <code>incr</code>, <code>append_unique</code>, <code>remove_values</code>, <code>trim</code>. Add <code>upsert</code> to create when the id is absent.' }),
          el('div', { class: 'row', style: 'margin-bottom:8px' }, [updateRefresh]),
          updateEditor.node,
          editorFoot([el('button', { class: 'primary', text: 'Update', onclick: () => updateDoc() })]),
        ]),
      ]),
      panel('Result', writeOut),
    ]));

    getOut.append(empty('No document loaded.'));
    mgetOut.append(empty('No ids requested.'));
    writeOut.append(empty('No write yet.'));

    /** A stored document as the body that would write it again. */
    function asDocument({ id, source }) {
      const doc = { [idField]: id, ...source };
      // The stored body carries `id` whatever the schema calls it. Shown here it
      // would read as a field the index does not have.
      if (idField !== 'id') delete doc.id;
      return pretty(doc);
    }

    async function pick() {
      clear(getOut);
      try {
        const { data } = await api.search(index, { query: { type: 'match_all' }, size: 1, source: [idField] });
        if (!data.hits.length) { getOut.append(empty('The index is empty.')); return; }
        idInput.value = data.hits[0].id;
        await getDoc();
      } catch (err) { getOut.append(errorBox(err)); }
    }

    async function getDoc() {
      const id = idInput.value.trim();
      clear(getOut);
      if (!id) { getOut.append(errorBox({ name: 'bad_request', message: 'give a document id' })); return; }
      try {
        const { data, ms } = await api.getDoc(index, id);
        getOut.append(
          el('div', { class: 'row tight', style: 'margin-bottom:6px' }, [
            el('span', { class: 'pill pill-ok', html: '<span class="dot"></span>found' }),
            el('span', { class: 'pill', html: `<span class="dot"></span>version ${fmtInt(data.version)}` }),
            el('span', { class: 'pill', html: `<span class="dot"></span>${fmtMs(ms)}` }),
          ]),
          el('div', { class: 'row tight', style: 'margin-bottom:6px' }, [
            el('button', { class: 'chip', text: 'load into the editor', onclick: () => docEditor.set(asDocument(data)) }),
            el('button', { class: 'chip', text: 'compare-and-set on this version', onclick: () => { ifVersion.value = String(data.version); docEditor.set(asDocument(data)); } }),
          ]),
          jsonBlock(data.source),
        );
      } catch (err) { getOut.append(errorBox(err)); }
    }

    async function deleteDoc() {
      const id = idInput.value.trim();
      clear(getOut);
      if (!id) { getOut.append(errorBox({ name: 'bad_request', message: 'give a document id' })); return; }
      if (!window.confirm(`Delete ${id} from ${index}? The document is removed from all three stores.`)) {
        getOut.append(empty('Cancelled.'));
        return;
      }
      try {
        const { data } = await api.deleteDoc(index, id, { refresh: 'true' });
        getOut.append(okBox(`${data.result} at offset ${data.offset}`));
        ctx.invalidate(index);
      } catch (err) { getOut.append(errorBox(err)); }
    }

    async function mget() {
      clear(mgetOut);
      const ids = idsInput.value.split(/[,\s]+/).map((s) => s.trim()).filter(Boolean);
      if (!ids.length) { mgetOut.append(errorBox({ name: 'bad_request', message: 'give at least one id' })); return; }
      try {
        const { data } = await api.mget(index, ids);
        const rows = data.docs.map((d) => el('tr', {}, [
          el('td', { class: 'mono', text: d.id }),
          el('td', {}, [d.found
            ? el('span', { class: 'tag ok', text: 'found' })
            : el('span', { class: 'tag', text: 'missing' })]),
          el('td', { class: 'num mono', text: d.version === undefined ? '—' : fmtInt(d.version) }),
          el('td', { class: 'mono tiny', text: d.source ? truncate(JSON.stringify(d.source), 90) : '—' }),
        ]));
        mgetOut.append(table(['id', '', { label: 'version', num: true }, 'source'], rows));
        mgetOut.append(el('details', { class: 'src' }, [el('summary', { text: 'raw response' }), jsonBlock(data)]));
      } catch (err) { mgetOut.append(errorBox(err)); }
    }

    async function indexDoc() {
      clear(writeOut);
      let doc;
      try { doc = docEditor.json(); } catch (err) { writeOut.append(errorBox(err)); return; }
      const params = { refresh: writeRefresh.value || undefined };
      if (ifVersion.value.trim() !== '') params.if_version = ifVersion.value.trim();
      try {
        const { data, status, ms } = await api.indexDoc(index, doc, params);
        writeOut.append(okBox(`${status} ${data.result} · id ${data.id} · offset ${data.offset}${data.version !== undefined ? ` · version ${data.version}` : ''} · ${fmtMs(ms)}`));
        writeOut.append(jsonBlock(data));
        ctx.invalidate(index);
        if (data.id) { idInput.value = data.id; await getDoc(); }
      } catch (err) { writeOut.append(errorBox(err)); }
    }

    async function updateDoc() {
      clear(writeOut);
      let body;
      try { body = updateEditor.json(); } catch (err) { writeOut.append(errorBox(err)); return; }
      try {
        const { data, status, ms } = await api.updateDoc(index, body, { refresh: updateRefresh.value || undefined });
        writeOut.append(okBox(`${status} ${data.result} · offset ${data.offset}${data.version !== undefined ? ` · version ${data.version}` : ''} · ${fmtMs(ms)}`));
        writeOut.append(jsonBlock(data));
        ctx.invalidate(index);
        if (body.id) { idInput.value = body.id; await getDoc(); }
      } catch (err) { writeOut.append(errorBox(err)); }
    }
  },
};

/** A document shaped like the schema, so the editor starts somewhere useful. */
function skeleton(schema) {
  const doc = {};
  const idField = schema.id_field || 'id';
  doc[idField] = 'doc-1';
  for (const f of schema.fields || []) {
    if (f.name === idField) continue;
    doc[f.name] = sample(f);
  }
  return doc;
}

function sample(f) {
  switch (f.type) {
    case 'text': return f.multi ? ['some text'] : 'some text';
    case 'keyword': return f.multi ? ['a', 'b'] : 'a';
    case 'bool': return true;
    case 'date': return Date.now();
    case 'f64': return 1.5;
    case 'json': return {};
    default: return 1;
  }
}
