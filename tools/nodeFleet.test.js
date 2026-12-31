'use strict';

// Pages with many nodes (web/nodeFleet.js): up to 8 a page is as it always was; above that the
// numbers are told per node, one number is for all of them, and the clips are summed per server.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { pathToFileURL } = require('node:url');

const ROOT = path.join(__dirname, '..');
const read = (f) => fs.readFileSync(path.join(ROOT, f), 'utf8');
const load = () => import(pathToFileURL(path.join(ROOT, 'web/nodeFleet.js')).href);
const PACKS = { horizon: 'hz', flux: 'flux', aurora: 'aurora', daylight: 'dl' };
const node = (i, over = {}) => ({ id: `n${i}`, name: `rack ${i}`, address: `10.0.0.${i}:9000`, online: true, encoding: 8, busy: 23, slots: 8, devices: [{ name: 'RTX 4060' }], benchmark: null, ...over });
const many = (n, over = () => ({})) => Array.from({ length: n }, (_, i) => node(i + 1, over(i + 1)));

test('the numbers are told per node, never as one sum', async () => {
  const { numbersWords } = await load();
  assert.equal(numbersWords(Array(128).fill(8)), '128 nodes, each with 8 at once');
  assert.equal(numbersWords([...Array(120).fill(8), ...Array(6).fill(4), 0, 0], { offline: 3 }), '128 nodes: 120 with 8 at once each · 6 with 4 at once each · 2 off · 3 offline now');
  assert.equal(numbersWords(Array(9).fill(0)), '9 nodes: 9 off');
  assert.equal(numbersWords([8, 8, 8, 7, 7, 6, 5, 4, 3]), '9 nodes: 3 with 8 at once each · 2 with 7 at once each · 1 with 6 at once each · 3 with other numbers');
  assert.equal(numbersWords([1, 1, 1], { noun: { one: 'helper', many: 'helpers' } }), '3 helpers, each with 1 at once');
});

test('one number for all goes to each node’s first GPU, or its CPU, and not to one that cannot encode the codec', async () => {
  const { mainDevices, doneWords, mostAtOnce } = await load();
  const d = (id, over = {}) => ({ id, kind: 'node', isDefault: true, online: true, encoders: { h265: 'hevc', av1: 'av1' }, ...over });
  const devices = [
    { id: 'pci:0000:01:00.0', kind: 'nvidia' }, { id: 'cpu', kind: 'cpu' },
    d('node:a@pci:1'), d('node:a@cpu', { isDefault: false }), d('node:b@cpu'), d('node:old', { isDefault: undefined }),
    d('node:c@pci:1', { encoders: { h265: 'hevc', av1: null } }), d('node:e@pci:1', { encoders: { h265: 'hevc', av1: null }, cpuFallback: { av1: 'libsvtav1' } }),
    d('node:off@pci:1', { online: false, encoders: { h265: null, av1: null } })
  ];
  assert.deepEqual(mainDevices(devices, 'av1'), { ids: ['node:a@pci:1', 'node:b@cpu', 'node:old', 'node:e@pci:1', 'node:off@pci:1'], nodes: 5, cannot: 1, also: 0 });
  assert.equal(mainDevices(devices, 'h265').cannot, 0);
  assert.equal(doneWords({ nodes: 127, cannot: 1, also: 0 }, 8, 'av1'), '127 nodes set to 8 at once each. 1 cannot encode AV1 and stay as they are.');
  assert.equal(doneWords({ nodes: 128, cannot: 0, also: 0 }, 0, 'h265'), '128 nodes set to Off.');
  // with a device of this server on, a node's CPU does not do its GPU's clips (they come back here)
  assert.equal(mainDevices(devices, 'av1', { counts: new Map([['cpu', 1]]) }).cannot, 2);
  assert.equal(mainDevices(devices, 'av1', { counts: new Map([['cpu', 0], ['node:a@cpu', 2]]) }).cannot, 1);
  // 0 is every device of every node, whatever it encodes
  const nodes = devices.filter((x) => x.kind === 'node');
  assert.deepEqual(mainDevices(devices, 'av1', { n: 0, counts: new Map([['node:a@cpu', 2]]) }), { ids: nodes.map((x) => x.id), nodes: 6, cannot: 0, also: 0 });
  // a node that also converts on another device is told
  const also = mainDevices(devices, 'h265', { n: 4, counts: new Map([['node:a@pci:1', 8], ['node:a@cpu', 2], ['node:b@cpu', 3]]) });
  assert.deepEqual([also.nodes, also.also], [6, 1]);
  assert.equal(doneWords(also, 4, 'h265'), '6 nodes set to 4 at once each. 1 also use another GPU or their CPU, unchanged.');
  // the server says how many a device takes; an older one says nothing
  const answer = { limits: { device: 64, nodeDevice: 8 } };
  assert.deepEqual([mostAtOnce(answer, devices[0]), mostAtOnce(answer, devices[2]), mostAtOnce(answer, { id: 'node:a' }), mostAtOnce(null, devices[2])], [64, 8, 8, 64]);
});

test('the Nodes page: a card each up to 8, above that a line each with the offline ones first', async () => {
  const { nodesHtml, viewOf } = await load();
  const card = (n) => `<card ${n.id}>`;
  assert.equal(nodesHtml(many(8), card, { key: 'a' }), many(8).map(card).join(''));
  const nodes = many(128, (i) => (i === 100 ? { online: false, encoding: null, busy: null } : i === 90 ? { benchmark: { state: 'running' } } : {}));
  const html = nodesHtml(nodes, card, { key: 'b' });
  assert.deepEqual([...html.matchAll(/data-nf-node="(\w+)"/g)].map((m) => m[1]).slice(0, 4), ['n100', 'n90', 'n1', 'n2']);
  assert.equal(html.match(/data-nf-node=/g).length, 12);
  assert.match(html, /128 nodes: 127 online · 1 offline · 1,016 clips converting · 1,905 waiting there/);
  assert.doesNotMatch(html, /<card/, 'a card is drawn once its line is opened');
  assert.match(html, /8 of 8 converting · 15 waiting/);
  assert.match(html, /12 of 128 shown[\s\S]*Show 12 more[\s\S]*Show all 128/);
  viewOf('b').opened.add('n100');
  assert.match(nodesHtml(nodes, card, { key: 'b' }), /data-nf-node="n100" open>[\s\S]*<card n100>/);
  // found by name, address, GPU or state
  const names = (q) => { viewOf('c').q = q; return [...nodesHtml(nodes, card, { key: 'c' }).matchAll(/data-nf-node="(\w+)"/g)].map((m) => m[1]); };
  assert.deepEqual(names('offline'), ['n100']);
  assert.deepEqual(names('rack 77'), ['n77']);
  assert.deepEqual(names('10.0.0.5:'), ['n5']);
  assert.deepEqual(names('nothing like it'), []);
});

test('the clips being encoded are summed per server once there are many', async () => {
  const { manyAtWork, serversAtWork, clipsAtWork, workWords } = await load();
  const servers = Array.from({ length: 10 }, (_, i) => ({ id: `node:n${i}`, name: `rack ${i}`, encoding: 8, waiting: 15, fps: 800 }));
  const enc = { workers: Array(64).fill({}), workerCount: 82, servers: [{ id: null, name: null, encoding: 2, waiting: 0, fps: 60 }, ...servers] };
  assert.equal(manyAtWork(enc), true);
  assert.equal(clipsAtWork(enc), 82);
  assert.equal(workWords(enc), '82 clips encoding on 10 nodes and this server');
  assert.equal(manyAtWork({ workers: Array(32), workerCount: 32, servers: servers.slice(0, 4) }), false, 'four nodes: a block for each clip, as before');
  assert.equal(manyAtWork({ workers: Array(3) }), false, 'an answer of an older server');
  assert.equal(manyAtWork({ workers: Array(64), workerCount: 70, servers: [] }), false, 'no node: this server alone');
  const list = serversAtWork(enc, {
    lanes: [{ device: 'cpu', concurrency: 2 }, { device: 'node:n3@pci:1', concurrency: 8 }, { device: 'node:gone@pci:1', concurrency: 4 }],
    devices: [{ id: 'node:gone@pci:1', kind: 'node', nodeName: 'attic', online: false }], power: { nodes: [{ id: 'n3', totalW: 150 }] }
  });
  assert.equal(list.length, 12);
  assert.deepEqual([list[0].id, list[0].set, list[1].name], [null, 2, 'attic'], 'this server first, then by name');
  assert.deepEqual(list[1], { id: 'node:gone', name: 'attic', encoding: 0, waiting: 0, fps: null, set: 4, online: false, watts: null });
  const three = list.find((s) => s.id === 'node:n3');
  assert.deepEqual([three.set, three.watts], [8, 150]);
});

test('a line of every node’s power becomes one entry', async () => {
  const { nodesLine } = await load();
  const each = (n) => n.name;
  const few = many(8, () => ({ totalW: 100 }));
  assert.deepEqual(nodesLine(few, each), few.map(each));
  assert.deepEqual(nodesLine(many(20, (i) => ({ totalW: i === 3 ? null : 100, online: i !== 4 })), each), ['20 nodes 1,800 W (1 offline, 1 without a reading)']);
});

test('the Studio Encoder has every word, translated, and the same limit of 8', async () => {
  const { WORDS, FEW } = await load();
  const { translations } = vm.runInNewContext(`${read('src/renderer/scripts/data/translations.js').replace(/^export /gm, '')}\n({ translations });`, {});
  const places = (text) => (text.match(/\{\w+\}/g) || []).sort().join();
  for (const [key, words] of Object.entries(WORDS)) {
    const english = words.replaceAll('{nodes}', 'nodes').replaceAll('{node}', 'node');
    assert.equal(translations.en.ui.converter[key], english, key);
    for (const [lang, all] of Object.entries(translations)) {
      assert.equal(places(all.ui.converter[key]), places(english), `${lang} ${key}`);
    }
  }
  assert.equal(Number(/const FEW_NODES = (\d+);/.exec(read('src/renderer/scripts/features/footageConverter.js'))[1]), FEW);
  assert.equal(Number(/const FEW_NODES = (\d+);/.exec(read('src/renderer/scripts/features/hardwarePanel.js'))[1]), FEW);
});

test('no page asks the server once per node, or caps the number of all devices together', () => {
  const pages = ['web/app.js', 'examples/ui-packs/sentry/web/s6/pages/settings/helpers.js', ...Object.entries(PACKS).map(([p, d]) => `examples/ui-packs/${p}/web/${d}/pages/nodes.js`)];
  for (const f of pages) {
    assert.doesNotMatch(read(f), /nodes\.map\(async/, f);
    assert.match(read(f), /nodesHtml\(/, f);
    assert.match(read(f), /wireNodes\(/, f);
  }
  const helpers = Object.entries(PACKS).map(([p, d]) => read(`examples/ui-packs/${p}/web/${d}/nodelanes.js`));
  assert.equal(new Set(helpers).size, 1, 'the packs share one nodelanes.js');
  for (const f of ['web/vehicleEncoding.js', 'src/renderer/scripts/features/footageConverter.js']) assert.doesNotMatch(read(f), /in total, on up to|LANES_TOO_MANY/, f);
});

test('"Set all" reads the numbers off the page, and 0 turns off what a node also converts on', async () => {
  const { foldNodes } = await load();
  // (just enough of a page: what foldNodes uses of it)
  const page = () => {
    const make = (tagName) => ({
      tagName: tagName.toUpperCase(), attrs: {}, dataset: {}, children: [], listeners: {}, textContent: '', id: '',
      setAttribute(k, v) { this.attrs[k] = v; }, append(...n) { for (const c of n) { c.parentNode = this; this.children.push(c); } },
      insertBefore(n) { n.parentNode = this; this.children.push(n); }, addEventListener(t, f) { this.listeners[t] = f; }, focus() {}, blur() {}, closest: () => null,
      all() { return this.children.flatMap((c) => [c, ...(c.all?.() || [])]); }
    });
    return { createElement: make, getElementById: () => ({}), head: make('head'), activeElement: null };
  };
  const doc = page();
  const box = Object.assign(doc.createElement('div'), { ownerDocument: doc });
  const devices = [{ id: 'cpu', kind: 'cpu' }];
  const value = (id, n) => ({ tagName: 'INPUT', value: String(n), dataset: { laneValue: id } });
  const values = [value('cpu', 0)];
  const rows = Array.from({ length: 10 }, (_, i) => {
    const [gpu, cpu] = [`node:n${i}@pci:1`, `node:n${i}@cpu`];
    devices.push({ id: gpu, kind: 'node', isDefault: true, online: i > 0, encoders: { h265: i ? 'hevc' : null, av1: null }, ...(i === 1 ? {} : { cpuFallback: { av1: 'libsvtav1' } }) },
      { id: cpu, kind: 'node', isDefault: false, online: i > 0, encoders: { h265: 'libx265', av1: 'libsvtav1' } });
    const own = [value(gpu, 8), value(cpu, i === 2 ? 2 : 0)];
    values.push(...own);
    const el = Object.assign(doc.createElement('div'), { querySelectorAll: () => own });
    box.append(el);
    return { el, name: `rack ${i}`, off: i === 0 };
  });
  box.querySelectorAll = () => values;
  const said = [];
  let codec = 'h265';
  foldNodes(box, {
    key: 'test:set', rows, devices: () => devices, codec: () => codec, most: 8, done: (text) => said.push(text),
    set: (ids, n) => { for (const v of values) if (ids.includes(v.dataset.laneValue)) v.value = String(n); }
  });
  const all = box.all();
  const [field, button] = [all.find((e) => 'data-nf-n' in e.attrs), all.find((e) => 'data-nf-set' in e.attrs)];
  const press = async (n) => { field.value = String(n); await button.listeners.click(); return said.at(-1); };
  assert.equal(await press(4), '10 nodes set to 4 at once each. 1 also use another GPU or their CPU, unchanged.');
  codec = 'av1';
  assert.equal(await press(3), '9 nodes set to 3 at once each. 1 also use another GPU or their CPU, unchanged. 1 cannot encode AV1 and stay as they are.');
  values[0].value = '2';
  assert.equal(await press(5), '1 nodes set to 5 at once each. 9 cannot encode AV1 and stay as they are.', 'this server converts too');
  assert.equal(await press(0), '10 nodes set to Off.');
  assert.deepEqual(values.map((v) => v.value), ['2', ...Array(20).fill('0')], 'this server keeps its own');
});

test('every page marks a number with its device', () => {
  for (const f of ['web/vehicleEncoding.js', ...Object.entries(PACKS).map(([p, d]) => `examples/ui-packs/${p}/web/${d}/pages/encoder.js`)]) {
    const marks = read(f).match(/ data-lane-value.{0,4}/g) || [];
    assert.ok(marks.length, f);
    for (const m of marks) assert.equal(m, ' data-lane-value="${', f);
  }
});

test('the hardware panel sums many nodes and names the clips there are, not the ones listed', async () => {
  const { renderHardware, panelMemory } = await import(pathToFileURL(path.join(ROOT, 'src/renderer/scripts/features/hardwarePanel.js')).href);
  const servers = Array.from({ length: 128 }, (_, i) => ({ id: `node:n${i}`, name: `rack ${i}`, encoding: 8, waiting: 15, fps: 100 }));
  const devices = servers.map((s) => ({ id: `${s.id}@pci:1`, name: `${s.name} · GPU`, encoder: 'hevc_nvenc', hardware: true, workers: 8, fps: 100 }));
  const enc = { jobId: 'j', state: 'encoding', running: true, workers: Array(64).fill({ fps: 10 }), workerCount: 1024, fps: 12800, servers, devices, concurrency: 1024, run: {} };
  const power = { totalW: 90, combined: { totalW: 12890 }, nodes: servers.map((s, i) => ({ name: s.name, online: i > 1, totalW: 100 })) };
  const memo = panelMemory();
  const html = renderHardware({ encoder: enc, power }, memo);
  assert.match(html, /1,024 at once/);
  assert.match(html, /128 nodes · 1,024 converting · 1,920 waiting there · 12,800 fps/);
  assert.match(html, /This server 90 · 128 nodes 12,600 \(2 offline\)/);
  assert.match(html, /<details class="nd-each"><summary>Each node/);
  memo.nodesOpen = true;
  assert.match(renderHardware({ encoder: enc, power }, memo), /<details class="nd-each" open>/);
});
