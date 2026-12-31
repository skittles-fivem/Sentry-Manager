'use strict';

// The Encoder page's automatic-conversion poll stops while the page is put
// away (setVisible(false)) and, shown again, reads the status at once and
// polls again; a host that never calls setVisible keeps polling as before.
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const load = () => import(pathToFileURL(path.join(__dirname, '../src/renderer/scripts/features/footageConverter.js')).href);
// a page with none of the Encoder's elements: only the poll is looked at
const emptyRoot = { querySelector: () => null, querySelectorAll: () => [], getElementById: () => null };
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function fakeApi() {
  const calls = { auto: 0 };
  const api = new Proxy({
    getConverterAuto: async () => { calls.auto += 1; return { ok: true, value: {} }; },
  }, {
    get(target, key) {
      if (key in target) return target[key];
      if (key === 'then' || typeof key !== 'string' || key.startsWith('on')) return undefined;
      return async () => ({ ok: true, value: {} });
    },
  });
  return { api, calls };
}

test('the poll stops while put away and starts again when shown', async () => {
  const { createFootageConverterController } = await load();
  const { api, calls } = fakeApi();
  const c = createFootageConverterController({ api, root: emptyRoot, storage: null, autoPollMs: 20 });
  await c.init();
  try {
    await sleep(70);
    assert.ok(calls.auto >= 2, `polled while shown (${calls.auto})`);
    c.setVisible(false);
    const paused = calls.auto;
    await sleep(80);
    assert.equal(calls.auto, paused, 'no poll while put away');
    c.setVisible(true);
    assert.equal(calls.auto, paused + 1, 'shown again: read at once');
    await sleep(70);
    assert.ok(calls.auto >= paused + 3, `polling again (${calls.auto - paused})`);
    // shown twice in a row: no second timer, no extra read
    const before = calls.auto;
    c.setVisible(true);
    assert.equal(calls.auto, before);
  } finally {
    c.destroy();
  }
  const stopped = calls.auto;
  await sleep(60);
  assert.equal(calls.auto, stopped, 'destroyed: no poll');
});

test('put away before the start: no poll until shown', async () => {
  const { createFootageConverterController } = await load();
  const { api, calls } = fakeApi();
  const c = createFootageConverterController({ api, root: emptyRoot, storage: null, autoPollMs: 20 });
  c.setVisible(false);
  await c.init();
  try {
    const first = calls.auto;
    await sleep(70);
    assert.equal(calls.auto, first, 'hidden from the start: no poll');
    c.setVisible(true);
    await sleep(70);
    assert.ok(calls.auto >= first + 3);
  } finally {
    c.destroy();
  }
});

test('switching cars discards the prior schedule draft and cannot remove the new car', async () => {
  const { createFootageConverterController } = await load();
  const control = value => Object.assign(new EventTarget(), { value, hidden: true });
  const source = control('/car-a'), enabled = control(''), save = control('');
  const choose = control('');
  const fields = { '#converterSourcePath': source, '#converterAutoEnabled': enabled, '#converterAutoSave': save, '#converterChooseSource': choose };
  const state = { settings: { enabled: true, configs: [{ sourceRoot: '/car-a' }, { sourceRoot: '/car-b' }] } };
  const writes = [];
  const { api } = fakeApi();
  api.getConverterAuto = async () => state;
  api.setConverterAuto = async change => { writes.push(change); return state; };
  const root = { ...emptyRoot, querySelector: key => fields[key] };
  const c = createFootageConverterController({ api, root, storage: null, autoPollMs: 0 });
  try {
    await c.init();
    assert.equal(enabled.checked, true);
    enabled.checked = false;
    enabled.dispatchEvent(new Event('change'));
    source.dispatchEvent(new Event('input'));
    assert.equal(save.hidden, false, 'same car keeps its draft');
    source.value = '/car-b';
    source.dispatchEvent(new Event('change'));
    assert.equal(enabled.checked, true, 'the new car shows its saved schedule');
    assert.equal(save.hidden, true);
    save.dispatchEvent(new Event('click'));
    assert.deepEqual(writes, []);
    let finish;
    api.setConverterAuto = change => { writes.push(change); return new Promise(resolve => { finish = resolve; }); };
    enabled.checked = false;
    enabled.dispatchEvent(new Event('change'));
    save.dispatchEvent(new Event('click'));
    assert.equal(writes[0].removeSource, '/car-b');
    source.value = '/car-a';
    source.dispatchEvent(new Event('change'));
    enabled.checked = false;
    enabled.dispatchEvent(new Event('change'));
    finish(state);
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(save.hidden, false, 'finishing the old save preserves the newer draft');
    assert.equal(enabled.checked, false);
    api.chooseConverterFolder = async () => '/car-b';
    choose.dispatchEvent(new Event('click'));
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(source.value, '/car-b');
    assert.equal(save.hidden, true, 'the folder picker also discards the old draft');
    assert.equal(enabled.checked, true);
  } finally { c.destroy(); }
});

test('an HTTP error from the converter bridge shows its numeric status', async () => {
  const { createFootageConverterController } = await load();
  const { api } = fakeApi();
  api.getConverterCapabilities = async () => ({ ok: false, error: { code: 'HTTP_ERROR', status: 503 } });
  const notices = [];
  const c = createFootageConverterController({ api, root: emptyRoot, storage: null, autoPollMs: 0, notify: text => notices.push(text) });
  try {
    await c.init();
    assert.match(notices[0], /answered 503/);
  } finally { c.destroy(); }
});

// The automatic options of the classic Encoder, on an API whose answers a test sets
async function autoForm({ settings, controls = {}, confirm = () => true } = {}) {
  const { createFootageConverterController } = await load();
  const control = (over) => Object.assign(new EventTarget(), { hidden: true, disabled: false }, over);
  const at = {
    source: control({ value: '/car-a' }), enabled: control({ checked: false }), interval: control({ value: '60' }),
    window: control({ checked: false }), start: control({ value: '1' }), end: control({ value: '6' }),
    status: control({ textContent: '' }), save: control(), discard: control(), ...controls,
  };
  const ids = { source: 'SourcePath', enabled: 'AutoEnabled', interval: 'AutoInterval', window: 'AutoWindowEnabled', start: 'AutoStart', end: 'AutoEnd', status: 'AutoStatus', save: 'AutoSave', discard: 'AutoDiscard' };
  const fields = Object.fromEntries(Object.entries(ids).map(([k, id]) => [`#converter${id}`, at[k]]));
  const { api } = fakeApi();
  const server = { settings, down: false, writes: [] };
  const answer = () => (server.down ? { ok: false, error: { code: 'NETWORK_ERROR' } } : { ok: true, value: { settings: server.settings } });
  api.getConverterAuto = async () => answer();
  api.setConverterAuto = async (change) => { server.writes.push(change); return answer(); };
  let progress = () => {};
  const live = new Proxy(api, { get: (t, k) => (k === 'onConverterProgress' ? (fn) => { progress = fn; return () => {}; } : t[k]) });
  const notices = [];
  const asked = [];
  const c = createFootageConverterController({
    api: live, root: { ...emptyRoot, querySelector: (key) => fields[key] || null }, storage: null, autoPollMs: 0,
    notify: (text) => notices.push(text), confirm: (text) => { asked.push(text); return confirm(); },
  });
  await c.init();
  const press = async (el) => { el.dispatchEvent(new Event('click')); await sleep(5); };
  const change = (el, over) => { Object.assign(el, over); el.dispatchEvent(new Event('change')); };
  return { c, at, server, notices, asked, press, change, progress: (p) => progress(p) };
}
const nights = (...roots) => ({ enabled: roots.length > 0, intervalMinutes: 60, window: { startHour: 1, endHour: 6 }, configs: roots.map((sourceRoot) => ({ sourceRoot })) });

test('Discard with the connection down shows the saved schedule, not the edits', async () => {
  const { c, at, server, press, change } = await autoForm({ settings: nights('/car-a') });
  try {
    change(at.start, { value: '9' });
    change(at.window, { checked: false });
    assert.deepEqual([at.save.hidden, at.discard.hidden], [false, false]);
    assert.match(at.status.textContent, /Unsaved changes/);
    server.down = true;
    await press(at.discard);
    assert.deepEqual([at.start.value, at.window.checked, at.start.disabled], ['1', true, false]);
    assert.deepEqual([at.save.hidden, at.discard.hidden, server.writes.length], [true, true, 0]);
    assert.doesNotMatch(at.status.textContent, /Unsaved/);
    // back again: the schedule changed meanwhile elsewhere is read
    server.down = false;
    server.settings = { ...nights('/car-a'), intervalMinutes: 180 };
    change(at.start, { value: '9' });
    await press(at.discard);
    assert.deepEqual([at.start.value, at.interval.value], ['1', '180']);
  } finally { c.destroy(); }
});

test('Discard when the schedule was never read keeps the edits marked and says why', async () => {
  const { c, at, server, notices, press, change } = await autoForm({ settings: undefined });
  try {
    change(at.start, { value: '9' });
    server.down = true;
    await press(at.discard);
    assert.deepEqual([at.save.hidden, at.discard.hidden, at.start.value], [false, false, '9']);
    assert.match(at.status.textContent, /Unsaved changes/);
    assert.match(notices.at(-1), /Couldn't reach/);
    server.down = false;
    server.settings = nights('/car-a');
    await press(at.discard);
    assert.deepEqual([at.save.hidden, at.start.value, at.enabled.checked], [true, '1', true]);
  } finally { c.destroy(); }
});

test('a save that fails keeps the edits, and the unsaved note survives a job update', async () => {
  const { c, at, server, press, change, progress } = await autoForm({ settings: nights('/car-a') });
  try {
    change(at.start, { value: '9' });
    const job = { id: 'j', state: 'encoding', revision: 1, items: [], counters: {}, config: { sourceRoot: '/car-a' } };
    progress({ jobId: 'j', revision: 1, snapshot: job });
    assert.equal(c.snapshot?.id, 'j');
    assert.match(at.status.textContent, /Unsaved changes/);
    server.down = true;
    await press(at.save);
    assert.deepEqual([at.start.value, at.save.hidden, at.save.disabled, server.writes.length], ['9', false, false, 1]);
    assert.match(at.status.textContent, /Unsaved changes/);
  } finally { c.destroy(); }
});

test('converting around the clock is asked first, for whichever vehicle still converts', async () => {
  // the vehicle on screen is not automatic, another one is: the hours are its too
  const other = await autoForm({ settings: nights('/car-b'), confirm: () => false });
  try {
    assert.equal(other.at.enabled.checked, false);
    other.change(other.at.window, { checked: false });
    await other.press(other.at.save);
    assert.deepEqual([other.asked.length, other.server.writes.length, other.at.save.hidden], [1, 0, false]);
    assert.match(other.asked[0], /any hour of the day/);
  } finally { other.c.destroy(); }
  // the only one is turned off with it: nothing converts, nothing to ask
  const last = await autoForm({ settings: nights('/car-a') });
  try {
    last.change(last.at.enabled, { checked: false });
    last.change(last.at.window, { checked: false });
    await last.press(last.at.save);
    assert.deepEqual([last.asked.length, last.server.writes.length, last.server.writes[0]?.removeSource], [0, 1, '/car-a']);
  } finally { last.c.destroy(); }
  // the hours only moved: not asked
  const moved = await autoForm({ settings: nights('/car-a') });
  try {
    moved.change(moved.at.start, { value: '2' });
    await moved.press(moved.at.save);
    assert.deepEqual([moved.asked.length, moved.server.writes[0]?.window], [0, { startHour: 2, endHour: 6 }]);
  } finally { moved.c.destroy(); }
});

test('the Save button has the look of a main button on both pages', () => {
  const fs = require('node:fs');
  for (const page of ['encoder.html', 'index.html']) {
    const html = fs.readFileSync(path.join(__dirname, '../src/renderer', page), 'utf8');
    assert.match(html, /<button id="converterAutoSave" type="button" class="converter-button converter-button-primary" hidden/, page);
    assert.match(html, /<button id="converterAutoDiscard" type="button" class="converter-button" hidden/, page);
  }
});
