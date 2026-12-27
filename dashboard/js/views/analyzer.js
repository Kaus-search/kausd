// Analyzer: what the tokeniser actually does to a string.
//
// The samples are multilingual on purpose. Correct UAX #29 word segmentation
// is a headline property of Wagon — Indic scripts have to tokenise at word
// boundaries rather than fracturing at vowel signs and viramas — so the first
// thing this view shows is Telugu, Tamil, Kannada, Malayalam and Hindi text
// with its offsets.

import {
  el, panel, table, clear, fmtInt, errorBox, empty, jsonBlock, escapeHtml,
} from '../dom.js';
import { api } from '../api.js';
import { ANALYZER_SAMPLES, roles } from '../examples.js';

let lastText = ANALYZER_SAMPLES[0].text;

export default {
  id: 'analyzer',
  title: 'Analyzer',

  async mount(root, ctx) {
    const index = ctx.state.index;
    if (!index) { root.append(empty('No index selected.')); return; }

    let info;
    try { info = await ctx.schema(); } catch (err) { root.append(errorBox(err)); return; }
    const r = roles(info.schema);
    const textFields = r.textAll;

    const textarea = el('textarea', {
      rows: '3', style: 'width:100%;font-size:15px;line-height:1.6', spellcheck: 'false',
      'aria-label': 'text to analyze',
    });
    textarea.value = lastText;

    // The registry's names, as the engine reports them when you ask for one it
    // does not have: `standard, keyword, keyword_lower, prefix, shingle_2, shingle_3`.
    const REGISTERED = ['standard', 'keyword', 'keyword_lower', 'prefix', 'shingle_2', 'shingle_3'];
    const fieldSelect = el('select', { 'aria-label': 'analyze as field' }, [
      ...textFields.map((f) => el('option', { value: `field:${f.name}`, text: `field: ${f.name} (${f.analyzer || 'default'})` })),
      ...REGISTERED.map((a) => el('option', { value: `analyzer:${a}`, text: `analyzer: ${a}` })),
    ]);

    const out = el('div');
    const runButton = el('button', { class: 'primary', text: 'Analyze', onclick: () => run() });

    textarea.addEventListener('keydown', (ev) => {
      if ((ev.metaKey || ev.ctrlKey) && ev.key === 'Enter') { ev.preventDefault(); run(); }
    });
    textarea.addEventListener('input', () => { lastText = textarea.value; });

    root.append(el('div', { class: 'stack' }, [
      panel('Text', [
        el('p', { class: 'panel-note tiny', html: `<code>POST /v1/indices/${index}/_analyze</code> — <code>field</code> analyses the text as that field would be and wins over <code>analyzer</code>.` }),
        el('div', { class: 'row', style: 'margin-bottom:8px' }, [fieldSelect, runButton]),
        textarea,
        el('div', { class: 'row tight', style: 'margin-top:8px' },
          ANALYZER_SAMPLES.map((s) => el('button', {
            class: 'chip', text: s.label, title: s.text,
            onclick: () => { textarea.value = s.text; lastText = s.text; run(); },
          }))),
      ]),
      out,
    ]));

    await run();

    async function run() {
      clear(out);
      const text = textarea.value;
      if (!text) { out.append(empty('Nothing to analyze.')); return; }
      const [kind, value] = fieldSelect.value.split(':');
      const body = kind === 'field' ? { text, field: value } : { text, analyzer: value };
      runButton.disabled = true;
      try {
        const { data } = await api.analyze(index, body);
        clear(out);
        out.append(renderTokens(text, data, body));
      } catch (err) {
        clear(out);
        out.append(errorBox(err));
      } finally {
        runButton.disabled = false;
      }
    }
  },
};

function renderTokens(text, data, request) {
  const tokens = data.tokens || [];
  const chips = el('div', { class: 'chips' }, tokens.map((t) => el('div', { class: 'chip-token' }, [
    el('div', { class: 't', text: t.token }),
    el('span', { class: 'm', text: `pos ${t.position} · ${t.start_offset}–${t.end_offset}` }),
  ])));

  const slice = byteSlicer(text);
  const rows = tokens.map((t) => el('tr', {}, [
    el('td', { class: 'num mono', text: String(t.position) }),
    el('td', { class: 'mono', text: t.token }),
    el('td', { class: 'num mono', text: String(t.start_offset) }),
    el('td', { class: 'num mono', text: String(t.end_offset) }),
    el('td', { class: 'mono tiny', text: slice(t.start_offset, t.end_offset) }),
    el('td', { class: 'num mono tiny', text: String([...t.token].length) }),
  ]));

  const bytes = new TextEncoder().encode(text).length;
  const chars = [...text].length;

  return el('div', { class: 'stack' }, [
    panel(`Tokens — analyzer ${data.analyzer}`, [
      el('div', { class: 'row tight', style: 'margin-bottom:8px' }, [
        el('span', { class: 'pill', html: `<span class="dot"></span>${fmtInt(tokens.length)} tokens` }),
        el('span', { class: 'pill', html: `<span class="dot"></span>${fmtInt(chars)} characters` }),
        el('span', { class: 'pill', html: `<span class="dot"></span>${fmtInt(bytes)} bytes UTF-8` }),
      ]),
      tokens.length ? chips : empty('The analyzer produced no tokens for this text.'),
      el('div', { style: 'margin-top:12px' }, [highlightOffsets(text, tokens)]),
    ]),
    panel('Offsets', [
      el('p', { class: 'panel-note tiny', text: 'Offsets are byte offsets into the original text. For Indic scripts a token spans several bytes per character, which is exactly why they are worth looking at.' }),
      tokens.length
        ? table([{ label: 'pos', num: true }, 'token', { label: 'start', num: true }, { label: 'end', num: true }, 'slice of the input', { label: 'chars', num: true }], rows)
        : empty('No tokens.'),
      el('details', { class: 'src' }, [el('summary', { text: 'request and response' }), jsonBlock({ request, response: data })]),
    ]),
  ]);
}

/** Slice by UTF-8 byte offset, which is what the engine reports. `String.slice` counts UTF-16 units. */
function byteSlicer(text) {
  const bytes = new TextEncoder().encode(text);
  const decoder = new TextDecoder();
  return (start, end) => decoder.decode(bytes.subarray(start, end));
}

/** The input with each token's span marked, so a dropped character is visible. */
function highlightOffsets(text, tokens) {
  const slice = byteSlicer(text);
  let html = '';
  let cursor = 0;
  const sorted = [...tokens].sort((a, b) => a.start_offset - b.start_offset);
  for (const t of sorted) {
    if (t.start_offset < cursor) continue;
    html += `<span class="muted">${escapeHtml(slice(cursor, t.start_offset))}</span>`;
    html += `<span style="background:var(--accent-bg);border-bottom:2px solid var(--accent)">${escapeHtml(slice(t.start_offset, t.end_offset))}</span>`;
    cursor = t.end_offset;
  }
  html += `<span class="muted">${escapeHtml(slice(cursor))}</span>`;
  return el('div', {
    class: 'mono',
    style: 'font-size:15px;line-height:2;word-break:break-word;background:var(--panel-2);padding:9px 11px;border-radius:6px',
    html,
  });
}
