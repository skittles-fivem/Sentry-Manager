'use strict';

// What a watch-only account is shown, and that an administrator is never taken for one: the role is
// asked until the server answers, again when the connection is back, and "not known" is neither.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const ROOT = path.join(__dirname, '..');
const read = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8').replace(/\r\n/g, '\n');
const load = (rel) => import(pathToFileURL(path.join(ROOT, rel)).href);
function between(src, from, to) {
  const a = src.indexOf(from);
  const b = src.indexOf(to, a + 1);
  assert.ok(a >= 0 && b > a, `${from} ... ${to}`);
  return src.slice(a, b);
}
const settle = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); };
const none = () => {};

/** A window and a document for as long as the test runs. */
function browser(t) {
  const win = new EventTarget();
  const doc = Object.assign(new EventTarget(), { hidden: false, activeElement: null, querySelector: () => null });
  const put = { addEventListener: win.addEventListener.bind(win), removeEventListener: win.removeEventListener.bind(win), document: doc };
  for (const [k, value] of Object.entries(put)) {
    const was = Object.getOwnPropertyDescriptor(globalThis, k);
    Object.defineProperty(globalThis, k, { value, configurable: true, writable: true });
    t.after(() => (was ? Object.defineProperty(globalThis, k, was) : delete globalThis[k]));
  }
  t.mock.timers.enable({ apis: ['setTimeout'] });
  return { win, doc };
}
/** A server whose answers are set by the test: 'admin', 'viewer', or an error. */
function server(answer) {
  const s = { answer, asked: 0 };
  s.ask = async () => {
    s.asked++;
    if (s.answer instanceof Error) throw s.answer;
    return { user: 'me', role: s.answer };
  };
  return s;
}

test('one failed question does not make an administrator watch-only: it is asked until it is answered', async (t) => {
  browser(t);
  const { watchRole } = await load('web/accountRole.js');
  const s = server(new Error('The server restarts.'));
  const told = [];
  const role = watchRole(s.ask, (admin) => told.push(admin));
  assert.equal(await role.asked, null, 'the start does not wait for more than one question');
  assert.deepEqual([role.admin, told], [null, []], 'neither an administrator nor watch-only');
  t.mock.timers.tick(2000);
  await settle();
  assert.deepEqual([s.asked, role.admin], [2, null]);
  s.answer = 'admin';
  t.mock.timers.tick(5000);
  await settle();
  assert.deepEqual([role.admin, told], [true, [true]]);
  t.mock.timers.tick(600000);
  await settle();
  assert.equal(s.asked, 3, 'answered: not asked any more');
});

test('the role is asked again when the connection is back; what was known stays while that fails', async (t) => {
  const { win, doc } = browser(t);
  const { watchRole } = await load('web/accountRole.js');
  const s = server('viewer'); // (an administrator away from home, with admin pages only from there)
  const told = [];
  const role = watchRole(s.ask, (admin) => told.push(admin));
  await role.asked;
  s.answer = 'admin';
  win.dispatchEvent(new Event('sentry-live-again'));
  await settle();
  assert.deepEqual(told, [false, true]);
  s.answer = new Error('offline');
  win.dispatchEvent(new Event('online'));
  await settle();
  assert.deepEqual([role.admin, told.length], [true, 2]);
  // (a phone that wakes up asks at once, not when the timer comes round)
  const { asked } = s;
  s.answer = 'admin';
  doc.dispatchEvent(new Event('visibilitychange'));
  await settle();
  assert.equal(s.asked, asked + 1);
  doc.dispatchEvent(new Event('visibilitychange'));
  await settle();
  assert.equal(s.asked, asked + 1, 'nothing is open: nothing to ask');
  role.stop();
  win.dispatchEvent(new Event('online'));
  t.mock.timers.tick(60000);
  await settle();
  assert.equal(s.asked, asked + 1, 'a page that was left asks no more');
});

test('an older answer that comes late is not used, and an answer without a role is none', async (t) => {
  const { win } = browser(t);
  const { watchRole } = await load('web/accountRole.js');
  const waiting = [];
  const told = [];
  const role = watchRole(() => new Promise((done) => waiting.push(done)), (admin) => told.push(admin));
  win.dispatchEvent(new Event('online'));
  waiting[1]({ role: 'admin' });
  await settle();
  waiting[0]({ role: 'viewer' });
  await settle();
  assert.deepEqual([role.admin, told], [true, [true]]);
  win.dispatchEvent(new Event('online'));
  waiting[2]({ user: null, role: null });
  await settle();
  assert.equal(role.admin, true);
});

test('the words and the forms tell watch-only from not known', async (t) => {
  browser(t);
  const { adminsOnlyText } = await load('web/accountRole.js');
  assert.equal(adminsOnlyText(false, 'The Encoder'), 'The Encoder is for administrators.');
  assert.match(adminsOnlyText(null, 'The Encoder'), /has not said yet/);
  document.createElement = () => ({ style: {} });
  const { makeFormReadOnly } = await load('web/readOnlyForm.js');
  const form = (admin) => {
    const f = Object.assign(new EventTarget(), { elements: [{ value: '30' }, {}], said: '', append(p) { f.said = p.textContent; } });
    makeFormReadOnly(f, admin);
    assert.ok(f.elements.every((c) => c.disabled));
    assert.equal(f.elements[0].value, '30', 'the saved values stay readable');
    const e = new Event('submit', { cancelable: true });
    f.dispatchEvent(e);
    assert.ok(e.defaultPrevented);
    return f.said;
  };
  assert.equal(form(false), 'Only an administrator can change this.');
  assert.match(form(null), /once the server has said/);
});

test('a page is drawn for the new role once no field is being filled in', async (t) => {
  const { doc } = browser(t);
  const { drawWhenFree } = await load('web/accountRole.js');
  let drawn = 0;
  const draw = drawWhenFree(() => { drawn++; });
  doc.activeElement = { matches: () => true };
  draw();
  draw();
  t.mock.timers.tick(1000);
  assert.equal(drawn, 0);
  doc.activeElement = null;
  t.mock.timers.tick(1000);
  assert.equal(drawn, 1);
});

for (const [name, file, at, key, home, more] of [
  ['flux', 'examples/ui-packs/flux/web/flux/main.js', 'overview', 'state', 'refreshJobBadges', 'jobs'],
  ['horizon', 'examples/ui-packs/horizon/web/hz/main.js', 'dashboard', 'app', 'pollConverter', 'jobs']
]) {
  test(`${name}: the page that is open is drawn again for the role that is known now`, async (t) => {
    const { win } = browser(t);
    const { watchRole, drawWhenFree } = await load('web/accountRole.js');
    const s = server(new Error('away'));
    const held = { admin: null };
    const env = { watchRole, drawWhenFree, api: s.ask, [key]: held, [home]: none, seen: { draws: 0 } };
    const page = new Function(...Object.keys(env), `let mountedId = '${at}'; const render = () => { seen.draws++; };
      ${between(read(file), 'let started = false;', '// ---------- start ----------')}
      return { askRole, start() { started = true; }, open(id) { mountedId = id; } };`)(...Object.values(env));
    await page.askRole();
    page.start();
    assert.deepEqual([held.admin, env.seen.draws], [null, 0]);
    s.answer = 'admin';
    win.dispatchEvent(new Event('sentry-live-again'));
    await settle();
    assert.deepEqual([held.admin, env.seen.draws], [true, 1]);
    page.open(more);
    s.answer = 'viewer';
    win.dispatchEvent(new Event('sentry-live-again'));
    await settle();
    assert.deepEqual([held.admin, env.seen.draws], [false, 1], 'a page that is the same for everyone is left alone');
    assert.match(read(file.replace('main.js', 'core.js')), /admin: null/);
  });
}

test('the original interface: the same, and a redraw waits while something is filled in', async (t) => {
  const { win, doc } = browser(t);
  const role = await load('web/accountRole.js');
  const checks = { hidden: true };
  doc.querySelector = () => checks;
  const s = server(new Error('away'));
  const env = { api: s.ask, state: { admin: null, route: 'policies' }, held: { page: false }, seen: { draws: 0, busy: true, fetches: 0 }, role, esc: String, page: {}, selecting: () => false };
  const code = between(read('web/app.js'), "  const ROLE_PAGES = ['overview'", '  // ---------- embedded Studio')
    .replace(/import\(/g, 'load(');
  const app = new Function(...Object.keys(env), `const occupied = () => seen.busy; const render = () => { seen.draws++; };
    const load = async () => { if (!seen.fetches++) throw new Error('The server restarts.'); return role; };
    ${code}
    return { askRole, adminsOnly, start() { started = true; } };`)(...Object.values(env));
  await app.askRole();
  app.start();
  assert.equal(env.state.admin, null, 'its own code could not be fetched: neither');
  assert.match(app.adminsOnly('The Encoder', ''), /Asking the server/);
  t.mock.timers.tick(2000);
  await settle();
  assert.deepEqual([env.seen.fetches, s.asked, env.state.admin], [2, 1, null]);
  s.answer = 'admin';
  t.mock.timers.tick(2000);
  await settle();
  assert.deepEqual([env.state.admin, checks.hidden, env.held.page, env.seen.draws], [true, false, true, 0]);
  env.seen.busy = false;
  s.answer = 'viewer';
  win.dispatchEvent(new Event('sentry-live-again'));
  await settle();
  assert.deepEqual([env.state.admin, checks.hidden, env.seen.draws], [false, true, 1]);
  assert.match(app.adminsOnly('The Encoder', ''), /is for administrators/);
  assert.match(read('web/app.js'), /admin: null, \/\/ true, false, or null/);
});

test('short words in the tables of the original interface stay whole beside a long path', () => {
  const css = read('web/shell.css');
  assert.match(css, /\.table td \{[^}]*overflow-wrap: anywhere/);
  assert.match(css, /\.table td\.words \{ overflow-wrap: break-word; \}/);
  assert.ok(css.indexOf('.table td.words {') > css.indexOf('.table td {'));
  const js = read('web/app.js');
  assert.ok((js.match(/<td class="(?:small )?words">/g) || []).length >= 5, 'Nodes, Vehicles and Interface');
});

test('Settings and dashboards do not offer a watch-only account what the server refuses', () => {
  const page = (rel) => read(`examples/ui-packs/${rel}`);
  for (const rel of ['aurora/web/aurora', 'flux/web/flux', 'horizon/web/hz', 'daylight/web/dl']) {
    const src = page(`${rel}/pages/settings.js`);
    const hidden = /const ADMIN_ONLY = \[([^\]]*)\]/.exec(src)[1];
    for (const k of ['nodes', 'security', 'homeassistant', 'help']) assert.ok(hidden.includes(`'${k}'`), `${rel}: ${k}`);
    assert.match(src, /An administrator chooses the interface for everyone\./, rel);
    // (a failed question is not an answer)
    assert.doesNotMatch(src, /role === 'admin'\)\.catch\(\(\) => false\)/, rel);
    assert.match(page(`${rel}/pages/policies.js`), /makeFormReadOnly\(/, rel);
  }
  // the log box is not there for a watch-only account: nothing reads it then
  for (const [rel, admin, log] of [['flux/web/flux/pages/overview.js', 'state.admin', "wireSeg(el, 'loglevel'"], ['horizon/web/hz/pages/dashboard.js', 'app.admin', "onSegs(el, 'lvl'"]]) {
    assert.ok(page(rel).includes(`    if (${admin}) {\n      ${log}`), rel);
  }
});

test('sentry: notifications that did not load can be asked for again in the same window', async () => {
  const src = read('examples/ui-packs/sentry/web/s6/pages/notifications.js');
  const h2 = { focused: 0, focus() { this.focused++; } };
  const messages = { innerHTML: '' };
  const el = { isConnected: true, querySelector: (q) => (q === 'h2' ? h2 : messages) };
  let fail = true;
  const api = async (p) => {
    if (p === '/api/auth/me') return { role: 'admin' };
    if (fail) throw new Error('No answer.');
    return { notifications: [] };
  };
  const env = {
    document: { createElement: () => el }, sheet: () => none, scope: () => ({ api, alive: () => true, signal: { addEventListener: none } }),
    act: (fn) => fn, esc: String, countText: String, ago: String, noteTone: () => '', icon: () => '', alertLink: () => null
  };
  await new Function(...Object.keys(env), `${src.replace(/^import .*$/gm, '').replace('export async', 'async')}; return notifications;`)(...Object.values(env))({});
  assert.match(messages.innerHTML, /role="alert">No answer\.<\/p><button data-retry>Try again/);
  fail = false;
  await el.onclick({ target: { closest: (q) => (q === '[data-retry]' ? {} : null) } });
  assert.match(messages.innerHTML, /Nothing needs you right now/);
  assert.equal(h2.focused, 1);
});

test('the Viewer\'s settings sections open without inline code, which the page\'s own policy blocks', () => {
  const html = read('src/renderer/index.html');
  assert.doesNotMatch(html, /settings-accordion-header"[^>]*onclick/);
  assert.match(read('src/renderer/scripts/ui/settingsModal.js'), /settings-accordion-header'\)\?\.addEventListener\('click'/);
});
