// Snapshots: take one, and see where the log would be replayed from.
//
// A snapshot captures all three stores plus the log offsets together, which is
// what lets a booting replica restore and replay from exactly the right place.
// It is also what retires WAL segments: an index that never snapshots never
// releases log.

import {
  el, panel, table, clear, fmtInt, fmtMs, errorBox, okBox, empty, jsonBlock, maybeDate,
} from '../dom.js';
import { api } from '../api.js';

/** Snapshots taken from this browser session. The API has no list route. */
const taken = [];

export default {
  id: 'snapshots',
  title: 'Snapshots',

  async mount(root) {
    const checkpoint = el('div');
    const history = el('div');
    const out = el('div');

    const button = el('button', {
      class: 'primary', text: 'Take a snapshot',
      onclick: async (ev) => {
        const btn = ev.currentTarget;
        btn.disabled = true;
        clear(out);
        try {
          const { data, ms } = await api.snapshot();
          taken.unshift({ id: data.snapshot, at: Date.now(), ms });
          out.append(okBox(`snapshot ${data.snapshot} in ${fmtMs(ms)}`));
          out.append(jsonBlock(data));
          await drawCheckpoint(checkpoint);
          drawHistory(history);
        } catch (err) {
          out.append(errorBox(err));
        } finally { btn.disabled = false; }
      },
    });

    root.append(el('div', { class: 'stack' }, [
      panel('Snapshot', [
        el('p', { class: 'panel-note', html: '<code>POST /v1/_snapshot</code> writes every store plus the log offsets together. The id that comes back names the snapshot on disk.' }),
        el('div', { class: 'row' }, [button]),
        out,
      ]),
      panel('Current checkpoint', checkpoint, [
        el('span', { class: 'tiny muted', text: 'from /readyz' }),
      ]),
      panel('Taken in this session', history),
    ]));

    out.append(empty('No snapshot taken from this tab yet.'));
    drawHistory(history);
    await drawCheckpoint(checkpoint);
  },
};

async function drawCheckpoint(node) {
  clear(node);
  let ready;
  try {
    ready = await api.ready();
  } catch (err) { node.append(errorBox(err)); return; }

  const checkpoint = ready.checkpoint || {};
  const offsets = checkpoint.offsets || {};
  // Every shard is in `replay`; one missing from `offsets` has no snapshot.
  const replay = checkpoint.replay || {};
  const names = Object.keys(replay);

  node.append(el('div', { class: 'row tight', style: 'margin-bottom:8px' }, [
    ready.ready
      ? el('span', { class: 'pill pill-ok', html: '<span class="dot"></span>ready' })
      : el('span', { class: 'pill pill-warn', html: '<span class="dot"></span>restoring' }),
    el('span', { class: 'pill', html: `<span class="dot"></span>taken_at ${checkpoint.taken_at ? (maybeDate(checkpoint.taken_at) || checkpoint.taken_at) : '—'}` }),
  ]));

  if (!Object.keys(offsets).length) {
    node.append(empty('Nothing has been snapshotted yet, so a restart would replay the whole log.'));
    return;
  }

  node.append(
    el('p', { class: 'panel-note tiny', text: 'Events after the checkpoint are what a restart would replay. With several shards, taken_at is the oldest of their last snapshots.' }),
    table(
      ['shard', { label: 'checkpoint offset', num: true }, { label: 'would replay', num: true }],
      names.map((name) => el('tr', {}, [
        el('td', { class: 'mono', text: name }),
        el('td', { class: 'num mono', text: name in offsets ? fmtInt(offsets[name]) : 'no snapshot' }),
        el('td', { class: 'num mono', text: fmtInt(replay[name]) }),
      ])),
    ),
  );
}

function drawHistory(node) {
  clear(node);
  if (!taken.length) {
    node.append(empty('None yet. The API has no list route, so this is only what this tab has done.'));
    return;
  }
  node.append(table(['snapshot id', 'taken at', { label: 'took', num: true }],
    taken.map((s) => el('tr', {}, [
      el('td', { class: 'mono', text: s.id }),
      el('td', { class: 'mono tiny', text: new Date(s.at).toISOString().replace('T', ' ').replace('.000Z', 'Z') }),
      el('td', { class: 'num mono', text: fmtMs(s.ms) }),
    ]))));
}
