// A click outside a window closes it only when the press began outside too: text selected from
// inside the window to outside it ends with such a click (web/clickAway.js).
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const REPO = path.join(__dirname, '..');
const read = (p) => fs.readFileSync(path.join(REPO, p), 'utf8');

test('only a press and a click both outside close a window', () => {
  const on = {};
  const timers = [];
  const doc = { addEventListener: (type, f) => { on[type] = f; } };
  const src = read('web/clickAway.js').replace('export const clickedAway', 'const clickedAway');
  const clickedAway = new Function('document', 'setTimeout', `${src}; return clickedAway;`)(doc, (f) => timers.push(f));
  const around = {};
  const input = {};
  const click = (from, target) => {
    if (from) on.pointerdown({ target: from });
    on.click();
    const closes = clickedAway({ target }, around);
    timers.splice(0).forEach((f) => f());
    return closes;
  };
  assert.equal(click(around, around), true, 'a click outside');
  assert.equal(click(input, around), false, 'selected from the field to outside');
  assert.equal(click(null, around), true, 'a click made by a script, after that');
  assert.equal(click(around, input), false);
  assert.equal(click(input, input), false);
});

test('no window goes by where a click ended alone, and both copies are the same', () => {
  assert.equal(read('src/renderer/scripts/lib/clickAway.js'), read('web/clickAway.js'));
  const files = (dir) => fs.readdirSync(path.join(REPO, dir), { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? files(`${dir}/${e.name}`) : e.name.endsWith('.js') ? [`${dir}/${e.name}`] : []));
  const packs = fs.readdirSync(path.join(REPO, 'examples/ui-packs'), { withFileTypes: true }).filter((e) => e.isDirectory()).map((e) => `examples/ui-packs/${e.name}`);
  const bare = ['web', 'src/renderer', ...packs].flatMap(files).flatMap((f) => read(f).split('\n').filter((l) => /\.target === (bg|pal|dlg|modal|modalEl|overlay|backdrop|\w+Modal)\b/.test(l) && !/from === /.test(l) || /target\.id === '[^']*dlg/.test(l)).map((l) => `${f}: ${l.trim()}`));
  // (the welcome screen's click there closes nothing)
  assert.deepEqual(bare.filter((l) => !/welcomeModal/.test(l)), []);
});
