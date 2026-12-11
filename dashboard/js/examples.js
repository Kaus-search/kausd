// The example query library.
//
// Every entry is a `SearchRequest` built from the real query AST in
// `kaus_core::query::Query`, and every entry is built against the *live*
// schema: the field names and the term values come from the index you are
// looking at, so a one-click example returns hits instead of an empty table.
//
// `homeFeedRequest` is the ranked-feed template from `examples/home-feed-query.json`,
// and `postsSchema` is `examples/posts-schema.json`. Both are copied verbatim so
// the dashboard needs nothing but itself on an air-gapped machine.

import { api } from './api.js';

/** `examples/posts-schema.json`, for the "create an index" preset. */
export const postsSchema = {
  name: 'posts',
  id_field: 'id',
  commit_interval_ms: 1000,
  fields: [
    { name: 'id', type: 'keyword', stored: true, indexed: true, fast: true },
    { name: 'title', type: 'text', analyzer: 'standard', search_as_you_type: true, positions: true, stored: true, indexed: true },
    { name: 'body', type: 'text', analyzer: 'standard', positions: true, stored: true, indexed: true },
    { name: 'author_id', type: 'keyword', stored: true, indexed: true, fast: true },
    { name: 'author_name', type: 'text', analyzer: 'standard', search_as_you_type: true, stored: true, indexed: true },
    { name: 'tags', type: 'keyword', lowercase: true, stored: true, indexed: true, fast: true, multi: true },
    { name: 'language', type: 'keyword', stored: true, indexed: true, fast: true },
    { name: 'created_at', type: 'date', stored: true, indexed: true, fast: true },
    { name: 'published', type: 'bool', stored: true, indexed: true, fast: true },
  ],
  counters: [
    { name: 'likes', type: 'i64', default: 0 },
    { name: 'comments', type: 'i64', default: 0 },
    { name: 'views', type: 'i64', default: 0 },
    { name: 'shares', type: 'i64', default: 0 },
    { name: 'liked_by', type: 'i64_set' },
  ],
};

/** The ranking expression from `examples/home-feed-query.json`. */
export const HOME_FEED_EXPR =
  '(1.0 + saturation(counter("likes"), 50.0) * 2.0 + saturation(counter("comments"), 10.0) * 3.0 ' +
  '+ saturation(counter("shares"), 5.0) * 4.0) * exp(-0.0000000058 * (now() - field("created_at"))) ' +
  '* (contains(param("followed_author_ids"), field("author_id")) ? 1.6 : 1.0) ' +
  '* (contains(param("seen_ids"), field("id")) ? 0.25 : 1.0)';

/** The rank features of SPEC.md, as insertable snippets. */
export const RANK_FEATURES = [
  { name: 'saturation', call: 'saturation(counter("likes"), 50)', formula: 'x / (x + pivot)',
    note: 'Diminishing returns. Half the maximum at the pivot.' },
  { name: 'log_feature', call: 'log_feature(counter("views"), 2)', formula: 'ln(scaling + x)',
    note: 'Compresses a long tail without flattening it.' },
  { name: 'sigmoid', call: 'sigmoid(counter("likes"), 20, 1.5)', formula: 'x^exp / (x^exp + pivot^exp)',
    note: 'An S-curve: the exponent sets how sharp the knee is.' },
  { name: 'linear', call: 'linear(counter("likes"))', formula: 'x',
    note: 'The identity, for when you want the raw number.' },
];

/** Accessors and the rest of the function surface, also insertable. */
export const EXPR_SNIPPETS = [
  { name: 'score()', call: 'score()', note: 'The inner query\'s BM25 score.' },
  { name: 'field()', call: 'field("created_at")', note: 'A fast field on this document.' },
  { name: 'counter()', call: 'counter("likes")', note: 'A counter, read live. No reindex.' },
  { name: 'param()', call: 'param("boost")', note: 'A per-request parameter.' },
  { name: 'now()', call: 'now()', note: 'Epoch ms, fixed for the whole request.' },
  { name: 'decay', call: 'exp(-0.0000000058 * (now() - field("created_at")))', note: 'Recency decay, half-life about 33 hours.' },
  { name: 'contains()', call: 'contains(param("followed_ids"), field("author_id")) ? 1.5 : 1.0', note: 'Set membership, then a ternary.' },
  { name: 'coalesce()', call: 'coalesce(counter("likes"), 0)', note: 'First non-null. Null arithmetic yields null.' },
];

// --------------------------------------------------------------- schema ----

/** Sort a schema's fields into the roles the examples need. */
export function roles(schema) {
  const fields = (schema && schema.fields) || [];
  const byType = (...types) => fields.filter((f) => types.includes(f.type));
  const text = byType('text');
  const keyword = byType('keyword');
  const numeric = byType('i64', 'u64', 'f64', 'date');
  const idField = (schema && schema.id_field) || 'id';
  return {
    idField,
    fields,
    text: text[0] || null,
    textPositions: text.find((f) => f.positions) || text[0] || null,
    textSayt: text.find((f) => f.search_as_you_type) || text[0] || null,
    textAll: text,
    keyword: keyword.find((f) => f.name !== idField) || keyword[0] || null,
    keywordFast: keyword.find((f) => f.fast && f.name !== idField) || null,
    keywordMulti: keyword.find((f) => f.multi) || null,
    /** `case_insensitive` needs the folded subfield, which only `lowercase` declares. */
    keywordFolded: keyword.find((f) => f.lowercase) || null,
    /** A sort key has to be a declared fast field; `_id` is not one. */
    sortableId: fields.find((f) => f.name === idField && f.fast) || null,
    numericFast: numeric.find((f) => f.fast) || numeric[0] || null,
    date: byType('date')[0] || null,
    bool: byType('bool')[0] || null,
    counters: (schema && schema.counters) || [],
    counter: ((schema && schema.counters) || []).find((c) => c.type !== 'i64_set') || null,
  };
}

/**
 * Sample values from the live index, so the examples below hit something.
 * One search: a document for its text, plus a terms agg per keyword field.
 */
export async function sampleValues(index, schema) {
  const r = roles(schema);
  const aggs = {};
  for (const f of r.fields.filter((f) => f.type === 'keyword' && f.fast).slice(0, 4)) {
    aggs[`t_${f.name}`] = { type: 'terms', field: f.name, size: 5 };
  }
  const out = { terms: {}, word: null, doc: null, id: null };
  try {
    const { data } = await api.search(index, { query: { type: 'match_all' }, size: 1, aggs });
    const hit = data.hits && data.hits[0];
    if (hit) {
      out.doc = hit.source || null;
      out.id = hit.id;
      if (hit.source && r.text) {
        const raw = hit.source[r.text.name];
        if (typeof raw === 'string') {
          // First token of a real document, so `match` matches.
          const token = raw.split(/[\s,.;:!?()[\]{}"'“”]+/u).find((t) => t.length > 1);
          out.word = token || null;
        }
      }
    }
    for (const [key, agg] of Object.entries(data.aggs || {})) {
      if (!key.startsWith('t_') || !agg.buckets) continue;
      out.terms[key.slice(2)] = agg.buckets.map((b) => b.key);
    }
  } catch {
    // Examples still build without samples; they just use placeholders.
  }
  return out;
}

const quoteValue = (v) => (typeof v === 'string' ? v : v);

/**
 * Append a stable tie-breaker to a sort. `_id` is documented in openapi.yaml
 * as a sort key but the engine rejects it ("field \"_id\" is not declared"),
 * so the id field itself is used — and only when it is declared `fast`, since
 * a sort key has to be columnar.
 */
function tieBreak(keys, r) {
  const sort = [...keys];
  if (r.sortableId) sort.push({ field: r.sortableId.name });
  else if (!sort.length) sort.push({ field: '_score', desc: true });
  return sort;
}

/**
 * The library. Returns groups of `{name, note, request}`, each a complete
 * `SearchRequest` body for `POST /v1/indices/{index}/_search`.
 */
export function buildExamples(schema, samples = { terms: {}, word: null }) {
  const r = roles(schema);
  const text = (r.textPositions || r.text || { name: 'title' }).name;
  const sayt = (r.textSayt || r.text || { name: 'title' }).name;
  const second = (r.textAll[1] || r.textAll[0] || { name: 'body' }).name;
  const kw = (r.keywordFast || r.keyword || { name: 'language' }).name;
  const multi = (r.keywordMulti || r.keywordFast || r.keyword || { name: 'tags' }).name;
  const num = (r.numericFast || { name: 'created_at' }).name;
  const counter = (r.counter || { name: 'likes' }).name;
  const word = samples.word || 'search';
  const termValues = samples.terms[kw] || [];
  const termValue = termValues.length ? quoteValue(termValues[0]) : 'en';
  const multiValues = samples.terms[multi] || termValues;
  const twoTerms = multiValues.slice(0, 2);
  const prefixSeed = String(word).slice(0, Math.max(2, Math.min(4, word.length - 1)));

  const groups = [];

  groups.push({
    title: 'Text',
    items: [
      {
        name: 'match',
        note: 'Analysed full-text. Tokens are OR-ed unless `operator` says otherwise.',
        request: { query: { type: 'match', field: text, text: word }, size: 10 },
      },
      {
        name: 'match (and)',
        note: 'Every token must be present.',
        request: { query: { type: 'match', field: text, text: word, operator: 'and' }, size: 10 },
      },
      {
        name: 'multi_match',
        note: 'Across fields, each with its own boost; `tie_breaker` makes it dis-max.',
        request: {
          query: {
            type: 'multi_match',
            fields: [{ field: text, boost: 3 }, { field: second, boost: 1 }],
            text: word,
            tie_breaker: 0.3,
          },
          size: 10,
        },
      },
      {
        name: 'phrase',
        note: 'Positions required on the field. `slop` allows gaps.',
        request: { query: { type: 'phrase', field: text, text: word, slop: 1 }, size: 10 },
      },
      {
        name: 'phrase_prefix',
        note: 'Search-as-you-type: every token matches, the last one as a prefix.',
        request: { query: { type: 'phrase_prefix', field: sayt, text: prefixSeed }, size: 10 },
      },
      {
        name: 'fuzzy',
        note: 'Length-tiered edit distance: 0 under 5 chars, 1 under 10, 2 above.',
        request: {
          query: { type: 'fuzzy', field: text, value: word, fuzziness: { low: 5, high: 10 }, transpositions: true },
          size: 10,
        },
      },
    ],
  });

  // `case_insensitive` needs a field declared `lowercase: true`; asking for it
  // on any other keyword field is a 400, so the examples only ask where it works.
  const patternField = (r.keywordFolded || r.keywordFast || r.keyword || { name: 'tags' });
  const pf = patternField.name;
  const ci = !!patternField.lowercase;
  const patternValues = samples.terms[pf] || termValues;
  const patternValue = String(patternValues.length ? patternValues[0] : termValue);
  const head = patternValue.slice(0, Math.max(1, Math.min(2, patternValue.length - 1)));

  groups.push({
    title: 'Patterns',
    items: [
      {
        name: 'prefix',
        note: `On a keyword field.${ci ? ' `case_insensitive` uses the folded subfield.' : ' This field is not declared `lowercase`, so `case_insensitive` would be a 400.'}`,
        request: { query: { type: 'prefix', field: pf, value: head, case_insensitive: ci }, size: 10 },
      },
      {
        name: 'wildcard',
        note: '`*` and `?`, including a leading wildcard.',
        request: { query: { type: 'wildcard', field: pf, pattern: `*${patternValue.slice(-2)}`, case_insensitive: ci }, size: 10 },
      },
      {
        name: 'regexp',
        note: 'A full regular expression, anchored over the term dictionary.',
        request: { query: { type: 'regexp', field: pf, pattern: `${head}.*`, case_insensitive: ci }, size: 10 },
      },
    ],
  });

  groups.push({
    title: 'Structure',
    items: [
      {
        name: 'term',
        note: 'Exact value, no analysis.',
        request: { query: { type: 'term', field: kw, value: termValue }, size: 10 },
      },
      {
        name: 'terms',
        note: 'Any of the values. An empty list matches nothing.',
        request: { query: { type: 'terms', field: multi, values: twoTerms.length ? twoTerms : [termValue] }, size: 10 },
      },
      {
        name: 'range',
        note: 'Half-open by default; `gte`/`gt`/`lte`/`lt` are independent.',
        request: { query: { type: 'range', field: num, gte: 0 }, size: 10 },
      },
      {
        name: 'exists',
        note: 'The field has a value on this document.',
        request: { query: { type: 'exists', field: kw }, size: 10 },
      },
      {
        name: 'bool + minimum_should_match',
        note: 'At least one `should` must match. `filter` contributes no score; prefer it to `must` for filtering.',
        request: {
          query: {
            type: 'bool',
            must: [],
            should: [
              { type: 'match', field: text, text: word },
              { type: 'term', field: kw, value: termValue },
              { type: 'terms', field: multi, values: twoTerms.length ? twoTerms : [termValue] },
            ],
            filter: r.bool ? [{ type: 'term', field: r.bool.name, value: true }] : [],
            must_not: [],
            minimum_should_match: 1,
          },
          size: 10,
        },
      },
      {
        name: 'const_score',
        note: 'Flattens the inner score to a constant.',
        request: { query: { type: 'const_score', query: { type: 'term', field: kw, value: termValue }, boost: 1.0 }, size: 10 },
      },
    ],
  });

  groups.push({
    title: 'Expressions',
    items: [
      {
        name: 'script_score',
        note: 'The expression replaces the score. Counters are read live.',
        request: {
          query: {
            type: 'script_score',
            query: { type: 'match_all' },
            expr: `score() * (1.0 + saturation(counter("${counter}"), 50.0))`,
            mode: 'multiply',
          },
          size: 10,
        },
      },
      {
        name: 'script_filter',
        note: 'Keeps documents whose expression is truthy. Fast fields and counters only.',
        request: {
          query: { type: 'script_filter', query: { type: 'match_all' }, expr: `counter("${counter}") >= 0` },
          size: 10,
        },
      },
      {
        name: 'sort by _expr',
        note: 'A custom sort key. `sort_values` comes back with each hit.',
        request: {
          query: { type: 'match_all' },
          sort: tieBreak([{ field: '_expr', expr: `counter("${counter}")`, desc: true }], r),
          size: 10,
        },
      },
      {
        name: 'home feed',
        note: 'examples/home-feed-query.json — engagement, recency decay, personalisation, one post per author.',
        request: homeFeedRequest(schema),
      },
    ],
  });

  groups.push({
    title: 'Shaping',
    items: [
      {
        name: 'collapse + inner hits',
        note: 'One hit per group, with the next best few nested underneath.',
        request: {
          query: { type: 'match_all' },
          collapse: { field: r.keywordFast ? r.keywordFast.name : kw, inner_hits: 2 },
          size: 5,
        },
      },
      {
        name: 'source filtering',
        note: 'Return only these stored fields.',
        request: { query: { type: 'match_all' }, source: [r.idField, text].filter(Boolean), size: 10 },
      },
      {
        name: 'timeout',
        note: 'On expiry the response is still 200, with `timed_out: true` and partial hits.',
        request: { query: { type: 'match_all' }, size: 10, timeout_ms: 1, track_total_hits: true },
      },
      {
        name: 'cursor page',
        note: 'An empty `cursor` opens a point-in-time cursor; the response carries the token for the next page. The sort needs a total order, which is why the id is the tie-break.',
        request: { query: { type: 'match_all' }, size: 5, sort: tieBreak([], r), cursor: '' },
      },
    ],
  });

  return groups;
}

/** The request from `examples/home-feed-query.json`, retargeted at this schema. */
export function homeFeedRequest(schema) {
  const r = roles(schema);
  const date = (r.date || r.numericFast || { name: 'created_at' }).name;
  const author = (r.keywordFast || r.keyword || { name: 'author_id' }).name;
  const counters = r.counters.filter((c) => c.type !== 'i64_set').map((c) => c.name);
  const pick = (want, i) => (counters.includes(want) ? want : counters[i] || want);
  const likes = pick('likes', 0);
  const comments = pick('comments', 1);
  const shares = pick('shares', 2);
  const expr =
    `(1.0 + saturation(counter("${likes}"), 50.0) * 2.0 + saturation(counter("${comments}"), 10.0) * 3.0 ` +
    `+ saturation(counter("${shares}"), 5.0) * 4.0) * exp(-0.0000000058 * (now() - field("${date}"))) ` +
    `* (contains(param("followed_author_ids"), field("${author}")) ? 1.6 : 1.0) ` +
    `* (contains(param("seen_ids"), field("${r.idField}")) ? 0.25 : 1.0)`;
  const filter = [];
  if (r.bool) filter.push({ type: 'term', field: r.bool.name, value: true });
  filter.push({ type: 'range', field: date, gte: 0 });
  return {
    query: {
      type: 'script_score',
      mode: 'replace',
      min_score: 0.000001,
      query: { type: 'bool', filter, should: [] },
      expr,
    },
    collapse: { field: author, inner_hits: 2 },
    sort: [{ field: '_score', desc: true }, { field: date, desc: true }],
    params: { followed_author_ids: [], seen_ids: [] },
    size: 20,
    track_total_hits: false,
    timeout_ms: 2000,
  };
}

/** Aggregation presets for the aggregations view. */
export function buildAggExamples(schema) {
  const r = roles(schema);
  const kw = (r.keywordFast || r.keyword || { name: 'language' }).name;
  const multi = (r.keywordMulti || r.keywordFast || { name: 'tags' }).name;
  const num = (r.numericFast || { name: 'created_at' }).name;
  const now = Date.now();
  return [
    { name: 'terms', body: { [`by_${kw}`]: { type: 'terms', field: kw, size: 10 } } },
    { name: 'terms (multi-valued)', body: { [`by_${multi}`]: { type: 'terms', field: multi, size: 10 } } },
    {
      name: 'range',
      body: {
        [`${num}_ranges`]: {
          type: 'range',
          field: num,
          ranges: [
            { key: 'older', to: now - 7 * 86400000 },
            { key: 'last week', from: now - 7 * 86400000, to: now },
            { key: 'future', from: now },
          ],
        },
      },
    },
    { name: 'cardinality (exact)', body: { [`distinct_${kw}`]: { type: 'cardinality', field: kw } } },
    { name: 'value_count', body: { [`${multi}_values`]: { type: 'value_count', field: multi } } },
    { name: 'stats', body: { [`${num}_stats`]: { type: 'stats', field: num } } },
    {
      name: 'filter + nested',
      body: {
        filtered: {
          type: 'filter',
          query: { type: 'exists', field: kw },
          aggs: { inner: { type: 'terms', field: multi, size: 5 } },
        },
      },
    },
    {
      name: 'everything at once',
      body: {
        [`by_${kw}`]: { type: 'terms', field: kw, size: 10 },
        [`distinct_${kw}`]: { type: 'cardinality', field: kw },
        [`${num}_stats`]: { type: 'stats', field: num },
      },
    },
  ];
}

/** Multilingual samples for the analyzer. Indic tokenisation is the headline. */
export const ANALYZER_SAMPLES = [
  { label: 'Telugu', text: 'శోధన యంత్రం ఎలా పనిచేస్తుంది' },
  { label: 'Tamil', text: 'தேடுபொறி எவ்வாறு செயல்படுகிறது' },
  { label: 'Kannada', text: 'ಹುಡುಕಾಟ ಎಂಜಿನ್ ಹೇಗೆ ಕೆಲಸ ಮಾಡುತ್ತದೆ' },
  { label: 'Malayalam', text: 'തിരയൽ എഞ്ചിൻ എങ്ങനെ പ്രവർത്തിക്കുന്നു' },
  { label: 'Hindi', text: 'खोज इंजन कैसे काम करता है' },
  { label: 'English', text: 'How a search engine works' },
  { label: 'Mixed', text: 'Kaus సెర్చ్ engine v0.1 — tokenises UAX #29' },
  { label: 'Punctuation', text: "e-mail: ops@example.com, 1,000 docs (99.9%)" },
];
