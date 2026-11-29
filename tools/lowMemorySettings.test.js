'use strict';

// Settings → Background work, the Low memory part (web/workLimitsSettings.js):
// not shown at all by a server without it (404), shows what gets slower from
// the counts and the memory in use now, a switch that saves at once and draws
// the answer, and a refused save that puts the switch back.
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

// the least of a DOM the module uses: markup is kept as text, and each element
// it looks up is a stub that keeps its handlers until the markup is replaced
function fakeEl() {
  let html = '';
  let found = new Map();
  const el = {
    hidden: false,
    classList: { add() {}, remove() {} },
    get innerHTML() { return html; },
    set innerHTML(v) { html = String(v); found = new Map(); },
    querySelector(sel) {
      if (!html) return null;
      if (sel === '.wl-work' || sel === '.wl-low') {
        if (!found.has(sel)) found.set(sel, Object.assign(fakeEl(), { hidden: html.includes(`<div class="${sel.slice(1)}" hidden>`) }));
        return found.get(sel);
      }
      const marks = { input: '<input class="wl-check"', '[data-refresh]': 'data-refresh', form: '<form', '[data-auto]': 'data-auto', '[data-in-use]': 'data-in-use' };
      if (!marks[sel] || !html.includes(marks[sel])) return null;
      if (!found.has(sel)) {
        const tag = sel === 'input' ? html.slice(html.indexOf(marks[sel]), html.indexOf('>', html.indexOf(marks[sel]))) : '';
        found.set(sel, { checked: / checked/.test(tag), disabled: false, matches: () => false, focus() {}, elements: {} });
      }
      return found.get(sel);
    },
  };
  return el;
}

const WORK = {
  tier: 'medium', resources: { memoryBytes: 8 * 1024 ** 3, memoryFrom: 'container', cpus: 4, cpusFrom: 'machine' },
  auto: { speedIndex: 4, codecChecks: 4, scrubPreviews: 3, telemetryReads: 4, thumbnails: 2 },
  limits: { speedIndex: 4, codecChecks: 4, scrubPreviews: 3, telemetryReads: 4, thumbnails: 2 },
  max: { speedIndex: 16, codecChecks: 16, scrubPreviews: 8, telemetryReads: 16, thumbnails: 8 }, override: {},
};
const low = (on) => ({
  on,
  counts: { scrubPreviews: { normal: 3, low: 1 }, thumbnails: { normal: 2, low: 1 }, conversions: { low: 1 } },
  memory: { appBytes: 123456789, childrenBytes: 2.5 * 1024 ** 3, children: 2, ffmpeg: 2 },
});
const json = (status, body) => ({ ok: status < 400, status, json: async () => body });

function setup(server) {
  const calls = [];
  globalThis.document = { getElementById: () => ({}), createElement: () => ({}), head: { appendChild() {} } };
  globalThis.fetch = async (url, opts = {}) => {
    calls.push({ url, method: opts.method || 'GET', body: opts.body && JSON.parse(opts.body), headers: opts.headers, credentials: opts.credentials });
    if (url === '/api/settings/work-limits') return json(200, WORK);
    if (url === '/api/settings/low-memory') return server(opts);
    return json(404, { error: 'Not found' });
  };
  return calls;
}
// the "In use now:" line as drawn last (set on its own when Low memory changes)
const inUse = (el) => {
  const work = el.querySelector('.wl-work');
  return work.querySelector('[data-in-use]').innerHTML ?? work.innerHTML.match(/data-in-use>([^<]*)</)[1];
};
const tick = () => new Promise((r) => setImmediate(r));
const settle = async () => { for (let i = 0; i < 5; i++) await tick(); };
const load = () => import(pathToFileURL(path.join(__dirname, '../web/workLimitsSettings.js')).href);

test('an older server (404): the Low memory part is not shown, the limits are as before', async () => {
  setup(() => json(404, { error: 'Not found' }));
  const { createWorkLimitsSettings } = await load();
  const el = fakeEl();
  createWorkLimitsSettings(el, {});
  await settle();
  const lowBox = el.querySelector('.wl-low');
  assert.equal(lowBox.hidden, true);
  assert.equal(lowBox.innerHTML, '');
  assert.match(inUse(el), /In use now: speed index 4, codec checks 4, scrub previews 3, car data reads 4, thumbnails 2\./);
});

test('shows what gets slower from the counts, and the memory in use now', async () => {
  setup(() => json(200, low(false)));
  const { createWorkLimitsSettings } = await load();
  const el = fakeEl();
  createWorkLimitsSettings(el, {});
  await settle();
  const lowBox = el.querySelector('.wl-low');
  const h = lowBox.innerHTML;
  assert.equal(lowBox.hidden, false);
  assert.equal(lowBox.querySelector('input').checked, false);
  assert.match(h, /<b id="[^"]+-name">Low memory<\/b>/);
  assert.match(h, /Viewer timeline previews made one at a time \(instead of 3\)/);
  assert.match(h, /Recording card pictures and Studio clip previews made one at a time \(instead of 2\)/);
  assert.match(h, /Conversions encode and verify one clip at a time, over every job/);
  assert.match(h, /decodes with one thread/);
  assert.match(h, /Memory in use now: the app <b>118 MB<\/b>, its ffmpeg and other helpers <b>2\.5 GB<\/b> \(2 running\)/);
  // off: the limits' own numbers
  assert.match(inUse(el), /scrub previews 3, car data reads 4, thumbnails 2\./);
});

test('the switch saves at once, draws the answer and says so; Refresh reads again', async () => {
  let state = false;
  const calls = setup((opts) => {
    if (opts.method === 'PUT') state = JSON.parse(opts.body).on;
    return json(200, low(state));
  });
  const { createWorkLimitsSettings } = await load();
  const el = fakeEl();
  const toasts = [];
  const w = createWorkLimitsSettings(el, { toast: (t) => toasts.push(t) });
  await settle();
  const lowBox = el.querySelector('.wl-low');
  const box = lowBox.querySelector('input');
  box.checked = true;
  box.onchange();
  await settle();
  const put = calls.find((c) => c.method === 'PUT');
  assert.deepEqual(put.body, { on: true });
  assert.equal(put.credentials, 'same-origin');
  assert.equal(put.headers['X-Requested-With'], 'sentry-six-manager');
  assert.deepEqual(toasts, ['Low memory turned on.']);
  assert.notEqual(lowBox.querySelector('input'), box, 'drawn again');
  assert.equal(lowBox.querySelector('input').checked, true);
  // on: scrub previews and thumbnails in use at one
  assert.match(inUse(el), /scrub previews 1, car data reads 4, thumbnails 1\./);
  // Refresh reads it again
  const before = calls.length;
  lowBox.querySelector('[data-refresh]').onclick();
  await settle();
  assert.equal(calls.length, before + 1);
  assert.equal(calls.at(-1).method, 'GET');
  assert.equal(calls.at(-1).url, '/api/settings/low-memory');
  // off again
  lowBox.querySelector('input').checked = false;
  lowBox.querySelector('input').onchange();
  await settle();
  assert.deepEqual(toasts, ['Low memory turned on.', 'Low memory turned off.']);
  assert.match(inUse(el), /scrub previews 3, car data reads 4, thumbnails 2\./);
  w.destroy();
  assert.equal(el.innerHTML, '');
});

test('a refused save shows why and puts the switch back', async () => {
  setup((opts) => (opts.method === 'PUT' ? json(400, { error: 'on must be true or false' }) : json(200, low(false))));
  const { createWorkLimitsSettings } = await load();
  const el = fakeEl();
  const toasts = [];
  createWorkLimitsSettings(el, { toast: (t) => toasts.push(t) });
  await settle();
  const lowBox = el.querySelector('.wl-low');
  const box = lowBox.querySelector('input');
  box.checked = true;
  box.onchange();
  await settle();
  assert.match(lowBox.innerHTML, /<p class="wl-err">on must be true or false<\/p>/);
  assert.equal(lowBox.querySelector('input').checked, false);
  assert.deepEqual(toasts, []);
  assert.match(inUse(el), /scrub previews 3, car data reads 4, thumbnails 2\./);
});

test('destroyed before the answers come: nothing is drawn', async () => {
  setup(() => json(200, low(true)));
  const { createWorkLimitsSettings } = await load();
  const el = fakeEl();
  const w = createWorkLimitsSettings(el, {});
  w.destroy();
  await settle();
  assert.equal(el.innerHTML, '');
});
