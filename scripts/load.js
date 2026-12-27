// Query load for the three-way comparison.
//
// Written for k6 rather than the Python harness this replaces: that one used
// a thread pool, CPython serialises bytecode, and it flattened at about 5,500
// requests a second no matter how many threads or how fast the server was --
// so it was measuring itself. k6 runs its virtual users on a Go runtime with
// real parallelism, which keeps the bottleneck where it belongs.
import http from 'k6/http';
import { check } from 'k6';
import encoding from 'k6/encoding';

const WORDS = ['alpha','beta','gamma','delta','signal','vector','matrix','kernel',
  'buffer','stream','index','query','engine','record','column','segment',
  'cluster','region','author','title','common','frequent','ordinary',
  'unusual','scarce'];
const TENANTS = 16;

const BASE    = __ENV.BASE;
const ROUTED  = __ENV.ROUTED === '1';   // send ?routing= and drop the filter
const VUS     = parseInt(__ENV.VUS || '40', 10);
// Credentials, when the engine under test wants them. Both engines are
// asked the same way: HTTP basic over whatever transport the base URL
// names, so the cost measured is the cost the engine actually charges for
// checking them.
const USER    = __ENV.USER || '';
const PASS    = __ENV.PASS || '';

export const options = {
  vus: VUS,
  duration: __ENV.DURATION || '15s',
  // A comparison is only fair if every engine is asked the same way, so no
  // engine-specific tuning lives here.
  discardResponseBodies: false,
  summaryTrendStats: ['avg', 'p(50)', 'p(95)', 'p(99)'],
  // Both hardened engines serve HTTPS with a certificate they made
  // themselves. Verifying it would measure the test's trust store.
  insecureSkipTLSVerify: true,
};

export default function () {
  const r = Math.floor(Math.random() * 1000000);
  const a = WORDS[r % WORDS.length];
  const b = WORDS[(r * 5 + 3) % WORDS.length];
  const tenant = 't' + (r % TENANTS);

  const should = [
    { match: { body: a } },
    { match: { body: b } },
    { match: { title: a } },
  ];
  const bool = { should: should, minimum_should_match: 1 };
  // `SEARCH_PATH` lets the same load run against either surface, which is
  // how you tell an engine regression from a routing-layer one.
  let url = `${BASE}${__ENV.SEARCH_PATH || '/posts/_search'}`;
  if (ROUTED) {
    url += `?routing=${tenant}`;          // the shard is the filter
  } else {
    bool.filter = [{ term: { tenant: tenant } }];
  }

  const params = { headers: { 'Content-Type': 'application/json' } };
  if (USER) {
    params.headers['Authorization'] =
      'Basic ' + encoding.b64encode(`${USER}:${PASS}`);
  }
  const res = http.post(url, JSON.stringify({ size: 20, query: { bool: bool } }),
    params);
  check(res, { 'ok': (r) => r.status === 200 });
}

// k6 v1 changed --summary-export; emitting exactly the fields the harness
// reads is more robust than parsing whatever the default summary looks like.
export function handleSummary(data) {
  const m = data.metrics;
  const out = {
    qps: m.http_reqs ? m.http_reqs.values.rate : 0,
    p50: m.http_req_duration ? m.http_req_duration.values['p(50)'] : 0,
    p95: m.http_req_duration ? m.http_req_duration.values['p(95)'] : 0,
    failed_frac: m.http_req_failed ? m.http_req_failed.values.rate : 0,
    checks_failed: m.checks ? (1 - m.checks.values.rate) : 0,
  };
  return { stdout: 'WAGONJSON' + JSON.stringify(out) + 'WAGONJSON' };
}
