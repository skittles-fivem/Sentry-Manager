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

/** The classes of an element. */
function classes() {
  const on = new Set();
  return { contains: (c) => on.has(c), toggle: (c, yes) => { on[yes ? 'add' : 'delete'](c); } };
}
/** A window and a document for as long as the test runs. */
function browser(t) {
  const win = new EventTarget();
  const doc = Object.assign(new EventTarget(), { hidden: false, activeElement: null, querySelector: () => null, documentElement: { classList: classes() } });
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

// ---------- a session that is over ----------
const PACKS = {
  sentry: 'examples/ui-packs/sentry/web/s6', aurora: 'examples/ui-packs/aurora/web/aurora', daylight: 'examples/ui-packs/daylight/web/dl',
  flux: 'examples/ui-packs/flux/web/flux', horizon: 'examples/ui-packs/horizon/web/hz'
};
for (const [name, file, from, to] of [
  ['the original interface', 'web/app.js', '  async function api(', '  /** Ask for the password and'],
  ['sentry', `${PACKS.sentry}/core.js`, 'export const OFFLINE_TEXT', '/** action (optional)'],
  ['aurora', `${PACKS.aurora}/core.js`, 'export class ApiError', '/** A raw-body upload'],
  ['daylight', `${PACKS.daylight}/core.js`, 'function signIn()', '/** Raw body upload'],
  ['flux', `${PACKS.flux}/core.js`, 'export class ApiError', '/** A raw-body upload'],
  ['horizon', `${PACKS.horizon}/core.js`, 'export class ApiError', '/** A raw upload']
]) {
  test(`${name}: a session that is over leads to the sign-in page and is no watch-only account`, async () => {
    const location = { pathname: '/', search: '', hash: '#/encoder', href: '' };
    let me = { user: null, role: null, needsSetup: false };
    const env = {
      location, enc: encodeURIComponent, XRW: {}, confirmPassword: none,
      fetch: async () => ({ ok: true, status: 200, statusText: 'OK', json: async () => me })
    };
    const api = new Function(...Object.keys(env), `${between(read(file), from, to).replace(/^export /gm, '')}; return api;`)(...Object.values(env));
    await assert.rejects(api('/api/auth/me'), /Signed out/);
    assert.equal(location.href, '/login?next=%2F%23%2Fencoder');
    // (someone is signed in: the answer, and the page stays)
    location.href = '';
    for (const role of ['viewer', 'admin']) {
      me = { user: 'me', role };
      assert.equal((await api('/api/auth/me')).role, role);
    }
    // (only that question says who is signed in)
    me = { user: null };
    assert.deepEqual(await api('/api/other'), me);
    assert.equal(location.href, '');
  });
}

// ---------- what only an administrator is offered ----------
test('the page is marked as an administrator\'s for the answer known now, and not before', async (t) => {
  const { win, doc } = browser(t);
  const { watchRole } = await load('web/accountRole.js');
  const marked = () => doc.documentElement.classList.contains('sentry-admin');
  const s = server(new Error('away'));
  const role = watchRole(s.ask, none);
  await role.asked;
  assert.equal(marked(), false);
  for (const [answer, yes] of [['admin', true], [new Error('away'), true], ['viewer', false], ['admin', true]]) {
    s.answer = answer;
    win.dispatchEvent(new Event('sentry-live-again'));
    await settle();
    assert.equal(marked(), yes, String(answer));
  }
  role.stop();
});

for (const [name, css, start, controls] of [
  ['the original interface', 'web/shell.css', 'web/app.js', { 'web/app.js': ['id="sel-review"', 'id="speed-index"', 'id="jobs-clear"', 'id="drive-gone"', 'class="pills"[^>]*><a class="pill add"'] }],
  ['flux', 'examples/ui-packs/flux/web/flux.css', `${PACKS.flux}/main.js`, {
    [`${PACKS.flux}/pages/footage.js`]: ['id="fo-scan"', 'id="fo-index"', 'href="#/encoder', 'settings/vehicles?add=1', '<button[^>]*data-drive-gone[^>]*>'],
    [`${PACKS.flux}/pages/viewer.js`]: ['settings/vehicles?add=1'], [`${PACKS.flux}/pages/policies.js`]: ['settings/vehicles?add=1'],
    [`${PACKS.flux}/pages/jobs.js`]: ['id="jobs-clear"']
  }],
  ['horizon', `${PACKS.horizon}/app.css`, `${PACKS.horizon}/main.js`, {
    [`${PACKS.horizon}/pages/footage.js`]: ['id="ft-scan"', 'id="ft-index"', 'href="#/encoder', 'settings/vehicles?add=1', '<button[^>]*data-drive-gone[^>]*>'],
    [`${PACKS.horizon}/pages/viewer.js`]: ['settings/vehicles?add=1'], [`${PACKS.horizon}/pages/policies.js`]: ['settings/vehicles?add=1'],
    [`${PACKS.horizon}/pages/jobs.js`]: ['id="j-clear"']
  }],
  ['aurora', `${PACKS.aurora}/app.css`, `${PACKS.aurora}/main.js`, {
    [`${PACKS.aurora}/pages/footage.js`]: ['id="rescan"', 'id="speed-index"', 'href="#/encoder', 'settings/vehicles/new', '<button[^>]*data-drive-gone[^>]*>'],
    [`${PACKS.aurora}/pages/viewer.js`]: ['settings/vehicles/new'], [`${PACKS.aurora}/pages/policies.js`]: ['settings/vehicles/new'],
    [`${PACKS.aurora}/pages/jobs.js`]: ['id="j-clear"']
  }],
  ['daylight', `${PACKS.daylight}/app.css`, `${PACKS.daylight}/app.js`, {
    [`${PACKS.daylight}/pages/footage.js`]: ['id="scan"', 'id="scan2"', 'id="speed-index"', 'id="drive-gone"', 'settings/add-vehicle', '<div class="card"[^>]*><h3>Save space'],
    [`${PACKS.daylight}/pages/viewer.js`]: ['settings/add-vehicle'], [`${PACKS.daylight}/pages/jobs.js`]: ['id="clear"']
  }]
]) {
  test(`${name}: what the server refuses a watch-only account is marked for administrators, and hidden without the mark`, () => {
    assert.ok(read(css).includes('html:not(.sentry-admin) [data-for-admin] { display: none !important; }'));
    assert.match(read(start), /watchRole\(\(\) => api\('\/api\/auth\/me'\)/);
    for (const [file, list] of Object.entries(controls)) {
      const src = read(file);
      for (const what of list) {
        const tags = src.match(new RegExp(what.includes('[^>]*') ? what : `<[a-z]+[^<>]*${what.replace(/[?+.]/g, '\\$&')}[^>]*>`, 'g')) || [];
        assert.ok(tags.length, `${file}: ${what}`);
        for (const tag of tags) assert.match(tag, /data-for-admin/, `${file}: ${tag}`);
      }
    }
  });
}

test('no dead ends: the finished jobs are not cleared by an address, the bundle and the Encoder have no link', () => {
  assert.match(read(`${PACKS.flux}/pages/jobs.js`), /params\.get\('clear'\) && state\.admin\)/);
  assert.match(read(`${PACKS.flux}/pages/jobs.js`), /commands: \(\) => \(state\.admin \? \[/);
  assert.match(read(`${PACKS.horizon}/pages/jobs.js`), /params\.get\('clear'\) && app\.admin\)/);
  // (the end of a long list of broken clips stays, its download is an administrator's)
  assert.match(read('web/health.js'), /… and more<span data-admin-only>: <a href="\/api\/support-bundle" download>/);
  assert.match(read(`${PACKS.sentry}/pages/activity.js`), /\$\{admin \? '[^']*<a href="#\/encoder">Open Encoder<\/a>' : ''\}/);
});

// ---------- a page that failed ----------
for (const [name, file, from, to, key] of [
  ['sentry', `${PACKS.sentry}/main.js`, 'let cleanup = () => {},', 'async function refresh() {', 'data-again'],
  ['aurora', `${PACKS.aurora}/main.js`, 'let active = null;', 'the title-bar vehicle pickers', 'Something went wrong'],
  ['daylight', `${PACKS.daylight}/app.js`, "const current = { route: 'home'", '// ---------- live updates ----------', 'Try again']
]) {
  test(`${name}: a page that failed without the server is drawn by itself when the connection is back`, async () => {
    const win = Object.assign(new EventTarget(), { scrollTo: none });
    const node = () => ({
      innerHTML: '', hidden: false, isConnected: true, style: {}, dataset: {}, children: [], classList: { add: none, remove: none, toggle: none },
      setAttribute: none, append: none, remove: none, replaceChildren: none, addEventListener: none, focus: none, close: none,
      querySelector(q) { return q === '.win-body' ? body : null; }, querySelectorAll: () => []
    });
    const body = node(); // what the page is drawn into
    let down = true;
    let draws = 0;
    const draw = async () => {
      if (down) throw Object.assign(new Error('Can\'t reach the server.'), { offline: true });
      draws++;
      body.innerHTML = 'the page';
    };
    const page = { mount: draw, render: draw };
    const env = {
      window: win, location: { hash: '#/jobs' }, history: { replaceState: none }, console: { warn: none },
      document: { createElement: node, getElementById: node, querySelectorAll: () => [], querySelector: () => null, body: node(), activeElement: null },
      $: node, $$: () => [], page: body, stage: node(), view: body, state: {}, esc: String, icon: () => '', toast: none, on: none,
      nav: [], current: () => null, clearFootageSelections: none, hideStudio: none, showStudio: none, notifications: none,
      scope: () => ({ abort: none, api: none }), offline: (e) => !!e.offline, OFFLINE_TEXT: 'Offline.', localStorage: { setItem: none },
      requestAnimationFrame: none, motionOK: () => false, reducedMotion: () => true, toggleMore: none, markDock: none, skyFx: { hold: none },
      hiddenRoute: () => false, comingBack: () => false, setVehicle: none, updateBadges: none, MORE_ROUTES: [],
      PAGES: { sky: { title: 'Sky' }, jobs: { title: 'Jobs', load: async () => ({ default: page }) } }, ROUTES: { home: {}, jobs: { label: 'Jobs', load: async () => page } },
      load: async () => page
    };
    const code = between(read(file), from, to).replace(/^export /gm, '').replace(/import\(/g, 'load(');
    // (Sentry and Daylight have their own name for the page that is on)
    const names = Object.keys(env).filter((k) => !(name === 'daylight' && k === 'current'));
    const run = new Function(...names, `${code.replace(/\/\/ *$/, '')}; return { render, tryFailed };`)(...names.map((k) => env[k]));
    const shown = () => body.innerHTML;
    await run.render();
    assert.ok(shown().includes(key), shown());
    const back = async () => { win.dispatchEvent(new Event('online')); for (let i = 0; i < 5; i++) await new Promise((r) => setTimeout(r)); };
    await back();
    assert.ok(shown().includes(key), 'still away: it says so again');
    down = false;
    await back();
    assert.equal(draws, 1);
    assert.ok(!shown().includes(key));
    await back();
    assert.equal(draws, 1, 'a page that is there is left alone');
    // (and after every opening of the live updates, the first one too)
    const src = read(file);
    assert.match(src.slice(src.indexOf("new EventSource('/api/events')")), /(?:eventsOpened|helloSeen|opened) = true;\n\s*tryFailed\(\);/);
  });
}
