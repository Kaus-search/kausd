// Drive the dashboard in a real browser against a running wagond.
//
//   npm install --no-save playwright && npx playwright install chromium
//   ./target/debug/wagond --data-dir "$(mktemp -d)" --addr 127.0.0.1:8080 &
//   node scripts/dashboard-check.mjs http://127.0.0.1:8080
//
// The dashboard has no build step and no unit tests, and every bug this checks
// for was a page that rendered without an error and said something untrue.
// It creates two indices, `dash_a` and `dash_b`, and deletes them again.

import { createRequire } from 'node:module';
import assert from 'node:assert/strict';

// `require`, not `import`: it also finds a globally installed Playwright.
const { chromium } = createRequire(import.meta.url)('playwright');

const base = (process.argv[2] || 'http://127.0.0.1:8080').replace(/\/$/, '');

async function api(method, path, body) {
  const res = await fetch(base + path, {
    method,
    headers: { 'content-type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  assert.ok(res.ok, `${method} ${path}: ${res.status} ${text}`);
  return text ? JSON.parse(text) : null;
}

async function cleanUp() {
  for (const index of ['dash_a', 'dash_b']) {
    await fetch(`${base}/v1/indices/${index}`, { method: 'DELETE' });
  }
}

await cleanUp();
await api('PUT', '/v1/indices/dash_a', {
  name: 'dash_a', id_field: 'sku', shards: 2,
  fields: [{ name: 'sku', type: 'keyword' }, { name: 'title', type: 'text' }],
  counters: [{ name: 'likes', type: 'i64' }],
});
await api('PUT', '/v1/indices/dash_b', {
  name: 'dash_b', id_field: 'id',
  fields: [{ name: 'id', type: 'keyword' }, { name: 'colour', type: 'keyword', fast: true }],
});
await api('POST', '/v1/indices/dash_a/_doc?refresh=true', { sku: 's1', title: 'red shoe' });
await api('POST', '/v1/indices/dash_b/_doc?refresh=true', { id: 'b1', colour: 'red' });

const browser = await chromium.launch();
const checks = [];
const check = (name, run) => checks.push({ name, run });

/** A fresh browser context on one view, with `dash_a` selected. */
async function open(view, { width = 1280, before } = {}) {
  const context = await browser.newContext({ viewport: { width, height: 900 } });
  await context.addInitScript(() => {
    if (!localStorage.getItem('wagon.index')) localStorage.setItem('wagon.index', 'dash_a');
  });
  const page = await context.newPage();
  if (before) await before(page);
  await page.goto(`${base}/#/${view}`, { headers: { accept: 'text/html' } });
  await page.waitForSelector('#main .panel');
  return page;
}

const panels = (page) => page.locator('#main .panel-head > span:first-child').allTextContents();
const button = (page, name) => page.getByRole('button', { name, exact: true });

check('leaving a view that is still loading leaves nothing of it behind', async () => {
  const page = await open('analyzer');
  await page.route('**/v1/indices/dash_b', async (route) => {
    await new Promise((r) => setTimeout(r, 400));
    await route.continue();
  });
  await page.selectOption('#index-picker', 'dash_b');
  await page.click('.tabs a[data-view=counters]');
  await page.click('.tabs a[data-view=analyzer]');
  await page.waitForTimeout(1200);
  assert.deepEqual((await panels(page)).map((t) => t.split(' ')[0]), ['Text', 'Tokens', 'Offsets']);
});

check('Overview stops polling once it is left', async () => {
  const page = await open('overview');
  await page.waitForSelector('text=Searches');
  await page.click('.tabs a[data-view=analyzer]');
  await page.waitForSelector('text=Offsets');
  await page.waitForTimeout(500);
  const seen = [];
  page.on('request', (r) => seen.push(new URL(r.url()).pathname));
  await page.waitForTimeout(6000);
  assert.deepEqual(seen.filter((p) => p !== '/readyz'), []);
});

check('captions stay inside their cards', async () => {
  const page = await open('overview', { width: 1087 });
  await page.waitForSelector('text=wagon_http_requests_total');
  const over = await page.locator('.stat .sub').evaluateAll((nodes) =>
    nodes.filter((n) => n.scrollWidth > n.clientWidth).map((n) => n.textContent));
  assert.deepEqual(over, []);
});

check('the analyzer slices by byte, so Telugu lines up', async () => {
  const page = await open('analyzer');
  await button(page, 'Telugu').click();
  await page.waitForSelector('#main table tbody tr');
  const rows = await page.locator('#main table tbody tr').evaluateAll((trs) =>
    trs.map((tr) => [tr.cells[1].textContent, tr.cells[4].textContent]));
  assert.ok(rows.length >= 3, 'the sample has several words');
  for (const [token, slice] of rows) assert.equal(slice, token);
});

check('a loaded document keeps the id under the declared id field', async () => {
  const page = await open('documents');
  for (const how of ['load into the editor', 'compare-and-set on this version']) {
    await button(page, 'pick one').click();
    await button(page, how).click();
    const doc = JSON.parse(await page.locator('#main textarea').first().inputValue());
    assert.equal(doc.sku, 's1');
    assert.ok(!('id' in doc), `${how}: ${JSON.stringify(doc)}`);
  }
});

check('editors belong to the index they were written for', async () => {
  const page = await open('documents');
  const editor = page.locator('#main textarea').first();
  await editor.fill('{"sku":"draft"}');
  await page.selectOption('#index-picker', 'dash_b');
  await page.waitForFunction(() => document.querySelector('#main textarea')?.value.includes('colour'));
  await page.selectOption('#index-picker', 'dash_a');
  await page.waitForFunction(() => document.querySelector('#main textarea')?.value.includes('draft'));
  for (const view of ['search', 'aggs', 'ranking']) {
    await page.selectOption('#index-picker', 'dash_a');
    await page.click(`.tabs a[data-view=${view}]`);
    await page.waitForSelector(`#main textarea`);
    // Ranking keeps what was run, the others what was typed.
    await page.locator('#main textarea').first().fill(view === 'ranking' ? '1.0 + 41.0' : '{"mine":1}');
    if (view === 'ranking') {
      await button(page, 'Run ranking').click();
      await page.waitForSelector('text=1 matched');
    }
    await page.selectOption('#index-picker', 'dash_b');
    await page.waitForTimeout(300);
    const value = await page.locator('#main textarea').first().inputValue();
    assert.ok(!/mine|41/.test(value), `${view} kept ${value}`);
  }
});

check('ranking compares whenever a scoring input changed, and only then', async () => {
  const page = await open('ranking');
  const run = async () => {
    await button(page, 'Run ranking').click();
    await page.waitForSelector('text=1 matched');
    return page.locator('#main').innerText();
  };
  let text = await run();
  assert.doesNotMatch(text, /last run|comparing/);
  text = await run();
  assert.match(text, /same inputs as the last run/);
  await page.selectOption('[aria-label="score mode"]', 'sum');
  text = await run();
  assert.match(text, /mode changed — comparing/);
  assert.match(text, /SCORE BEFORE/i);
  await page.locator('#main textarea').nth(2).fill('{"boost": 2}');
  assert.match(await run(), /params changed — comparing/);
});

check('the footer describes the placement of the selected index', async () => {
  const page = await open('analyzer');
  await page.waitForFunction(() => /dash_a · 2 shards/.test(document.querySelector('#status-topology').textContent));
  await page.selectOption('#index-picker', 'dash_b');
  await page.waitForFunction(() => /dash_b · 1 shard ·/.test(document.querySelector('#status-topology').textContent));

  // Two copies of two shards over three nodes needs three nodes to exist, so
  // the schema is the one thing faked here.
  const placed = await open('analyzer', {
    before: (p) => p.route('**/v1/indices/dash_a', async (route) => {
      const res = await route.fetch();
      const body = await res.json();
      body.schema.shard_nodes = [['n1', 'n2'], ['n2', 'n3']];
      await route.fulfill({ response: res, json: body });
    }),
  });
  await placed.waitForFunction(() =>
    /2 shards · 2 copies · 3 nodes/.test(document.querySelector('#status-topology').textContent));
});

check('Snapshots shows no snapshot, then one, then what has been written since', async () => {
  const page = await open('snapshots');
  const before = (await api('GET', '/readyz')).checkpoint;
  if (before.taken_at === null) {
    await page.waitForSelector('text=Nothing has been snapshotted yet');
  }
  await button(page, 'Take a snapshot').click();
  const row = page.locator('tr', { hasText: 'dash_b' }).first();
  await row.waitFor();
  assert.equal(await row.locator('td').nth(2).textContent(), '0');
  await api('POST', '/v1/indices/dash_b/_doc?refresh=true', { id: 'b2', colour: 'blue' });
  await page.click('.tabs a[data-view=analyzer]');
  await page.click('.tabs a[data-view=snapshots]');
  await page.waitForFunction(() => [...document.querySelectorAll('#main tr')]
    .some((tr) => tr.cells[0].textContent.startsWith('dash_b') && tr.cells[2].textContent === '1'));
});

let failed = 0;
try {
  for (const { name, run } of checks) {
    try {
      await run();
      console.log(`ok    ${name}`);
    } catch (err) {
      failed += 1;
      console.log(`FAIL  ${name}\n      ${String(err.message).split('\n').join('\n      ')}`);
    }
    for (const context of browser.contexts()) await context.close();
  }
} finally {
  await browser.close();
  await cleanUp();
}
console.log(`${checks.length - failed} of ${checks.length} passed`);
process.exit(failed ? 1 : 0);
