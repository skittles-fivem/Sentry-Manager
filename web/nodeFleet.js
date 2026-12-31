// Pages with many nodes, for every interface: up to FEW nodes a page stays as
// it always was; above that its nodes are folded away, a few are shown at a
// time with a field to find one, one control gives all of them the same
// number (each can still have its own), and the clips being encoded are
// summed per server instead of drawn one by one.
//
// The Studio Encoder page passes its own words (translated, see WORDS); the
// other interfaces show these. The styles here only lay things out: colours
// and controls are the interface's own (opts.classes).

/** Up to this many nodes a page shows them all, as it always did. */
export const FEW = 8;
/** Of more, this many are shown at first and with each "Show more". */
export const PAGE = 12;

// ({nodes} and {node}: what the interface calls them, opts.noun)
export const WORDS = {
    fleetTotal: '{count} {nodes}',
    fleetAll: '{count} {nodes}, each with {n} at once',
    fleetWith: '{count} with {n} at once each',
    fleetOther: '{count} with other numbers',
    fleetOff: '{count} off',
    fleetOffline: '{count} offline now',
    fleetLabel: 'Clips at once on each {node}',
    fleetSet: 'Set all {count} {nodes}',
    fleetHint: 'On its first GPU, or its CPU when it has none. This replaces the numbers set for single {nodes}; below, each can get its own again.',
    fleetDone: '{count} {nodes} set to {n} at once each.',
    fleetDoneOff: '{count} {nodes} set to Off.',
    fleetCannot: '{count} cannot encode {codec} and stay as they are.',
    fleetAlso: '{count} also use another GPU or their CPU, unchanged.',
    fleetEach: 'Each {node} on its own',
    fleetFind: 'Find a {node}',
    fleetNone: 'No {node} found.',
    fleetShown: '{shown} of {count} shown',
    fleetMore: 'Show {count} more',
    fleetEvery: 'Show all {count}'
};
const NODES = { one: 'node', many: 'nodes' };
const CODECS = { h265: 'H.265', av1: 'AV1' };

const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const num = (n) => (typeof n === 'number' ? n.toLocaleString() : String(n));
const fin = (n) => typeof n === 'number' && Number.isFinite(n);

/** A word of WORDS with its places filled in: by opts.t (key, English, values) where the page translates. */
function say(key, values = {}, opts = {}) {
    const all = { ...values, node: (opts.noun || NODES).one, nodes: (opts.noun || NODES).many };
    for (const k of Object.keys(all)) all[k] = num(all[k]);
    if (opts.t) return opts.t(key, WORDS[key], all);
    return WORDS[key].replace(/\{(\w+)\}/g, (whole, k) => (k in all ? all[k] : whole));
}

// ---------- what a page remembers while it is open (drawn again, left and opened again) ----------

const views = new Map();
/** What is typed in the find field, how many are shown and what is open, by the list's key. */
export function viewOf(key) {
    if (!views.has(key)) views.set(key, { q: '', shown: PAGE, open: false, n: null, opened: new Set() });
    return views.get(key);
}
const found = (text, q) => q.toLowerCase().split(/\s+/).every((w) => String(text).toLowerCase().includes(w));

// ---------- numbers and words ----------

/** The most clips at once a page lets one choose for a device: `answer` is the server's devices answer. */
export function mostAtOnce(answer, device) {
    const node = device?.kind === 'node' || String(device?.id || '').startsWith('node:');
    return (node ? answer?.limits?.nodeDevice : answer?.limits?.device) || 64;
}

/**
 * Many nodes' numbers in one line, per node: "128 nodes: 120 with 8 at once
 * each · 6 with 4 at once each · 2 off". `totals`: each node's clips at once.
 */
export function numbersWords(totals, { offline = 0, ...opts } = {}) {
    const by = new Map();
    for (const n of totals) by.set(n, (by.get(n) || 0) + 1);
    const count = totals.length;
    const last = offline ? [say('fleetOffline', { count: offline }, opts)] : [];
    const [n] = by.keys();
    if (by.size === 1 && n > 0) return [say('fleetAll', { count, n }, opts), ...last].join(' · ');
    const off = by.get(0) || 0;
    const on = [...by].filter(([k]) => k > 0).sort((a, b) => b[1] - a[1] || b[0] - a[0]);
    // (a lone fourth number is named too: "1 with other numbers" would say less)
    const named = on.length > 4 ? on.slice(0, 3) : on;
    const others = on.slice(named.length).reduce((sum, [, c]) => sum + c, 0);
    return `${say('fleetTotal', { count }, opts)}: ${[
        ...named.map(([k, c]) => say('fleetWith', { count: c, n: k }, opts)),
        others ? say('fleetOther', { count: others }, opts) : '',
        off ? say('fleetOff', { count: off }, opts) : '', ...last
    ].filter(Boolean).join(' · ')}`;
}

const nodeOf = (id) => String(id).split('@')[0];
/**
 * The devices one number for all nodes is for: each node's first GPU, or its
 * CPU when it has none (isDefault), and a node of an older version whole.
 * A node known not to encode `codec` is left as it is; one whose CPU does it
 * for its GPU can only while this server's own devices are off. 0 turns every
 * device of every node off. `counts`: each device's number now (id → number).
 * { ids, nodes: how many get it, cannot, also: how many of them use another
 * device as well }
 */
export function mainDevices(devices, codec, { n = 1, counts = new Map() } = {}) {
    const all = (devices || []).filter((d) => d?.kind === 'node');
    if (n === 0) return { ids: all.map((d) => d.id), nodes: new Set(all.map((d) => nodeOf(d.id))).size, cannot: 0, also: 0 };
    const here = [...counts].some(([id, count]) => count > 0 && !id.startsWith('node:'));
    const main = all.filter((d) => d.isDefault === true || !String(d.id).includes('@'));
    const can = (d) => d.online === false || !d.encoders || !codec || Boolean(d.encoders[codec] || (!here && d.cpuFallback?.[codec]));
    const ids = main.filter(can).map((d) => d.id);
    const [set, nodes] = [new Set(ids), new Set(ids.map(nodeOf))];
    const also = new Set(all.filter((d) => !set.has(d.id) && nodes.has(nodeOf(d.id)) && counts.get(d.id) > 0).map((d) => nodeOf(d.id)));
    return { ids, nodes: ids.length, cannot: main.length - ids.length, also: also.size };
}

/** What one number for all did, in words. */
export function doneWords({ nodes, cannot, also }, n, codec, opts = {}) {
    return [
        say(n ? 'fleetDone' : 'fleetDoneOff', { count: nodes, n }, opts),
        also ? say('fleetAlso', { count: also }, opts) : '',
        cannot ? say('fleetCannot', { count: cannot, codec: CODECS[codec] || codec }, opts) : ''
    ].filter(Boolean).join(' ');
}

// ---------- the numbers per device: folding a list of nodes ----------

const CSS = `
.nf{display:grid;gap:10px;min-width:0;grid-column:1/-1}
.nf p{margin:0}
.nf-sum{font-weight:600;overflow-wrap:anywhere}
.nf-all{display:grid;grid-template-columns:minmax(0,1fr) auto;gap:8px 12px;align-items:end;padding:12px;border:1px solid color-mix(in srgb,currentColor 22%,transparent);border-radius:10px;min-width:0}
.nf-all label{display:grid;gap:4px;min-width:0}
.nf-all input{width:100%;min-width:0;box-sizing:border-box}
.nf-all .nf-hint{grid-column:1/-1}
.nf-hint,.nf-count{font-size:.88em;opacity:.78}
.nf-each{min-width:0}
.nf-each>summary,.nf-node>summary{cursor:pointer;min-height:44px;display:flex;align-items:center;gap:8px;min-width:0;list-style:none}
.nf-each>summary::-webkit-details-marker,.nf-node>summary::-webkit-details-marker{display:none}
.nf-each>summary::before,.nf-node>summary::before{content:"";flex:none;width:7px;height:7px;border:solid currentColor;border-width:0 2px 2px 0;transform:rotate(-45deg);opacity:.7;margin:0 4px}
.nf-each[open]>summary::before,.nf-node[open]>summary::before{transform:rotate(45deg)}
.nf-find{width:100%;box-sizing:border-box;margin:0 0 10px;min-width:0}
.nf-rows{display:grid;gap:8px;min-width:0}
.nf-rows>[hidden]{display:none!important}
.nf-more{display:flex;flex-wrap:wrap;align-items:center;gap:8px 12px}
.nf-more:not([hidden]){margin-top:10px!important}
.nf-node{border:1px solid color-mix(in srgb,currentColor 18%,transparent);border-radius:10px;min-width:0}
.nf-node>summary{padding:4px 12px;flex-wrap:wrap}
.nf-node>summary b{flex:1 1 9em;min-width:0;overflow-wrap:anywhere}
.nf-node>summary span{font-size:.9em}
.nf-node-b{padding:0 10px 10px;min-width:0;overflow-x:auto}
.nf-on::before,.nf-gone::before{content:"";display:inline-block;width:8px;height:8px;border-radius:50%;background:#2fa36b;margin-right:6px}
.nf-gone::before{background:#e5484d}
.nf-lines{display:grid;gap:0;margin:0;padding:0;list-style:none}
.nf-lines li{display:grid;grid-template-columns:minmax(0,1.6fr) minmax(0,1.3fr) minmax(0,1fr) 6em;gap:2px 12px;padding:8px 2px;border-top:1px solid color-mix(in srgb,currentColor 14%,transparent);font-size:.94em;min-width:0}
.nf-lines b{overflow-wrap:anywhere}
.nf-lines .nf-fps{text-align:right;font-variant-numeric:tabular-nums}
.nf-lines .nf-idle{opacity:.6}
@media (max-width:560px){
.nf-all{grid-template-columns:minmax(0,1fr)}
.nf-lines li{grid-template-columns:minmax(0,1fr) auto}
.nf-lines .nf-fps{text-align:left}
}`;
function injectCss(doc) {
    if (!doc.head || doc.getElementById('nf-css')) return;
    const style = doc.createElement('style');
    style.id = 'nf-css';
    style.textContent = CSS;
    doc.head.append(style);
}
function make(doc, tag, props = {}, ...children) {
    const { data = {}, ...rest } = props;
    const el = Object.assign(doc.createElement(tag), rest);
    for (const [k, v] of Object.entries(data)) el.setAttribute(`data-nf-${k}`, v);
    el.append(...children);
    return el;
}
/** The clips at once of the devices in `el` as the page shows them, by id: the inputs or numbers marked data-lane-value="<id>". */
const shownCounts = (el) => [...el.querySelectorAll('[data-lane-value]')].map((i) => [i.dataset.laneValue, Math.max(0, Number('value' in i && i.tagName === 'INPUT' ? i.value : i.textContent) || 0)]);
const shownTotal = (row) => shownCounts(row).reduce((sum, [, n]) => sum + n, 0);

/**
 * Folds the nodes of `box` when they are more than FEW: a line with their
 * numbers, one number for all of them, and behind "Each node on its own" the
 * nodes themselves, some at a time, with a field to find one. Nothing changes
 * with fewer. Call it after the nodes' markup was drawn (again); what was
 * typed and opened is remembered under `key`.
 * opts: key, rows ([{ el, name, off }], or the elements with data-nf-name in
 * the box), total(row element), devices (() => the devices answer's list),
 * counts (() => each device's number, a Map; without it the box's), codec (() => the codec), most (the most at once), set(ids, n, button) (sets
 * n on those devices; may be async), done(text), classes { input, btn, field },
 * noun, t.
 * Answers { refresh } (after a number changed) or null.
 */
export function foldNodes(box, opts) {
    if (!box) return null;
    const doc = box.ownerDocument;
    const rows = opts.rows || [...box.querySelectorAll('[data-nf-name]')].map((el) => ({ el, name: el.dataset.nfName, off: el.dataset.nfOff === '1' }));
    if (rows.length <= FEW) return null;
    // (folded before and not drawn again since)
    const had = rows[0].el.closest('.nf')?.nfFold;
    if (had) return had;
    injectCss(doc);
    const v = viewOf(opts.key);
    const k = { input: 'input', btn: 'btn', field: '', ...(opts.classes || {}) };
    const total = opts.total || shownTotal;
    const w = (key, values) => say(key, values, opts);

    const sum = make(doc, 'p', { className: 'nf-sum' });
    const n = make(doc, 'input', { className: k.input, type: 'number', min: '0', max: String(opts.most || 8), step: '1', inputMode: 'numeric' });
    n.setAttribute('data-nf-n', '');
    const setAll = make(doc, 'button', { type: 'button', className: k.btn, textContent: w('fleetSet', { count: rows.length }), data: { set: '' } });
    const all = make(doc, 'div', { className: 'nf-all' },
        make(doc, 'label', { className: k.field }, make(doc, 'span', { textContent: w('fleetLabel') }), n), setAll,
        make(doc, 'p', { className: 'nf-hint', textContent: w('fleetHint') }));

    const find = make(doc, 'input', { className: `${k.input} nf-find`, type: 'search', placeholder: w('fleetFind'), value: v.q, autocomplete: 'off', data: { find: opts.key } });
    find.setAttribute('aria-label', w('fleetFind'));
    const list = make(doc, 'div', { className: 'nf-rows' });
    const count = make(doc, 'span', { className: 'nf-count' });
    count.setAttribute('role', 'status');
    const more = make(doc, 'button', { type: 'button', className: k.btn, data: { more: '' } });
    const every = make(doc, 'button', { type: 'button', className: k.btn, textContent: w('fleetEvery', { count: rows.length }), data: { every: '' } });
    const foot = make(doc, 'p', { className: 'nf-more' }, count, more, every);
    const each = make(doc, 'details', { className: 'nf-each', open: v.open }, make(doc, 'summary', { textContent: w('fleetEach') }), find, list, foot);
    const wrap = make(doc, 'div', { className: 'nf' }, sum, all, each);
    rows[0].el.parentNode.insertBefore(wrap, rows[0].el);
    list.append(...rows.map((r) => r.el));

    const filter = () => {
        const match = rows.filter((r) => found(r.name, v.q));
        const shown = new Set(match.slice(0, v.shown));
        for (const r of rows) r.el.hidden = !shown.has(r);
        count.textContent = match.length ? w('fleetShown', { shown: shown.size, count: match.length }) : w('fleetNone');
        const left = match.length - shown.size;
        more.hidden = left === 0;
        more.textContent = w('fleetMore', { count: Math.min(PAGE, left) });
        every.hidden = left <= PAGE;
    };
    const refresh = () => {
        const totals = rows.map((r) => total(r.el));
        const text = numbersWords(totals, { ...opts, offline: rows.filter((r) => r.off).length });
        if (sum.textContent !== text) sum.textContent = text;
        // (what most nodes have, until a number is typed)
        if (v.n === null && doc.activeElement !== n) {
            const by = new Map();
            for (const t of totals) by.set(t, (by.get(t) || 0) + 1);
            n.value = String(Math.min(opts.most || 8, [...by].sort((a, b) => b[1] - a[1])[0][0]));
        }
    };
    if (v.n !== null) n.value = v.n;
    filter();
    refresh();
    each.addEventListener('toggle', () => { v.open = each.open; });
    find.addEventListener('input', (e) => { e.stopPropagation(); v.q = find.value.trim(); v.shown = PAGE; filter(); });
    more.addEventListener('click', () => { v.shown += PAGE; filter(); });
    every.addEventListener('click', () => { v.shown = rows.length; filter(); });
    n.addEventListener('input', (e) => { e.stopPropagation(); v.n = n.value; });
    const run = async () => {
        const want = Math.max(0, Math.min(opts.most || 8, Math.round(Number(n.value))));
        if (n.value === '' || !Number.isFinite(want)) { n.focus(); return; }
        const codec = opts.codec?.();
        // (a page of an older interface marks its numbers without the device's id)
        const counts = opts.counts?.() || new Map(shownCounts(box).filter(([id]) => id));
        const main = mainDevices(opts.devices(), codec, { n: want, counts });
        v.n = null;
        if ((await opts.set(main.ids, want, setAll)) === false) return;
        refresh();
        opts.done?.(doneWords(main, want, codec, opts));
    };
    setAll.addEventListener('click', run);
    // (Enter in a field sends the form around it)
    for (const field of [n, find]) {
        field.addEventListener('keydown', (e) => {
            if (e.key !== 'Enter') return;
            e.preventDefault();
            // (a page that is not drawn again while something is typed in it shows the new numbers)
            if (field === n) { n.blur(); run(); }
        });
    }
    wrap.nfFold = { refresh };
    return wrap.nfFold;
}

// ---------- the Nodes page ----------

/** "8 of 8 converting · 15 waiting", "offline", ...: what a node does now, as GET /api/nodes tells it. */
export function nodeNow(n) {
    if (!n.online) return 'offline';
    if (n.benchmark?.state === 'running') return 'a benchmark is running';
    if (!n.slots) return 'online';
    if (n.encoding === null || n.encoding === undefined) return `${num(n.busy ?? 0)} of ${num(n.slots)} busy`;
    return `${num(n.encoding)} of ${num(n.slots)} converting${n.busy > n.encoding ? ` · ${num(n.busy - n.encoding)} waiting` : ''}`;
}

/**
 * The paired nodes for a Nodes page: `card(n)` for each, as always, up to FEW;
 * of more a line each that opens to its card, the offline ones first, some at
 * a time, with a field to find one. Wire it with wireNodes after each draw.
 */
export function nodesHtml(nodes, card, opts) {
    if (nodes.length <= FEW) return nodes.map(card).join('');
    const v = viewOf(opts.key);
    const k = { input: 'input', btn: 'btn', ...(opts.classes || {}) };
    const w = (key, values) => esc(say(key, values, opts));
    const off = nodes.filter((n) => !n.online);
    const running = nodes.filter((n) => n.benchmark?.state === 'running');
    const add = (key) => nodes.reduce((sum, n) => sum + (n.online && fin(n[key]) ? n[key] : 0), 0);
    const [now, busy] = [add('encoding'), add('busy')];
    const order = [...off, ...running.filter((n) => n.online), ...nodes.filter((n) => n.online && !running.includes(n))];
    const match = order.filter((n) => found([n.name, n.address, n.online ? 'online' : 'offline', ...(n.devices || []).map((d) => d.name)].join(' '), v.q));
    const shown = match.slice(0, v.shown);
    const left = match.length - shown.length;
    return `<div class="nf" data-nf-list="${esc(opts.key)}">
      <p class="nf-sum">${w('fleetTotal', { count: nodes.length })}: ${num(nodes.length - off.length)} online${off.length ? ` · ${num(off.length)} offline` : ''}${now || busy ? ` · ${num(now)} clips converting${busy > now ? ` · ${num(busy - now)} waiting there` : ''}` : ''}</p>
      <input class="${esc(k.input)} nf-find" style="margin:0" type="search" data-nf-find="${esc(opts.key)}" placeholder="${w('fleetFind')}" aria-label="${w('fleetFind')}" value="${esc(v.q)}" autocomplete="off">
      <div class="nf-rows">${shown.map((n) => `<details class="nf-node" data-nf-node="${esc(n.id)}"${v.opened.has(n.id) ? ' open' : ''}><summary><b>${esc(n.name)}</b><span class="${n.online ? 'nf-on' : 'nf-gone'}">${esc(nodeNow(n))}</span></summary><div class="nf-node-b">${v.opened.has(n.id) ? card(n) : ''}</div></details>`).join('') || `<p>${w('fleetNone')}</p>`}</div>
      ${shown.length ? `<p class="nf-more"><span class="nf-count" role="status">${w('fleetShown', { shown: shown.length, count: match.length })}</span>${left ? `<button type="button" class="${esc(k.btn)}" data-nf-more>${w('fleetMore', { count: Math.min(PAGE, left) })}</button>` : ''}${left > PAGE ? `<button type="button" class="${esc(k.btn)}" data-nf-every>${w('fleetEvery', { count: match.length })}</button>` : ''}</p>` : ''}
    </div>`;
}

/** The list's own controls. `repaint` draws the page again from what was read last, without asking the server. */
export function wireNodes(root, key, repaint) {
    const box = root.querySelector(`[data-nf-list="${key}"]`);
    if (!box) return;
    injectCss(root.ownerDocument);
    const v = viewOf(key);
    // (what is typed elsewhere on the page, an address to pair with, is not lost)
    const again = () => {
        const typed = [...root.querySelectorAll('input[name]:not([type=checkbox]):not([type=radio])')].map((i) => [i.name, i.value]);
        repaint();
        for (const [name, value] of typed) {
            const i = root.querySelector(`input[name="${name}"]`);
            if (i && !i.value) i.value = value;
        }
    };
    const find = box.querySelector('[data-nf-find]');
    find.oninput = () => {
        v.q = find.value;
        v.shown = PAGE;
        const at = find.selectionStart;
        again();
        const next = root.querySelector(`[data-nf-find="${key}"]`);
        next?.focus({ preventScroll: true });
        next?.setSelectionRange(at, at);
    };
    find.onkeydown = (e) => { if (e.key === 'Enter') e.preventDefault(); };
    const more = (n) => () => { v.shown = n; again(); };
    const [one, all] = [box.querySelector('[data-nf-more]'), box.querySelector('[data-nf-every]')];
    if (one) one.onclick = more(v.shown + PAGE);
    if (all) all.onclick = more(Infinity);
    for (const d of box.querySelectorAll('[data-nf-node]')) {
        const id = d.dataset.nfNode;
        d.querySelector('summary').onclick = (e) => {
            e.preventDefault();
            if (!v.opened.delete(id)) v.opened.add(id);
            again();
            [...root.querySelectorAll('[data-nf-node]')].find((x) => x.dataset.nfNode === id)?.querySelector('summary').focus({ preventScroll: true });
        };
    }
}

// ---------- the running job ----------

/** How many clips are being encoded (the answer names the first ones only). */
export const clipsAtWork = (enc) => enc?.workerCount ?? enc?.workers?.length ?? 0;

/** Whether the clips being encoded are summed per server: more nodes than FEW, or more clips than the answer names. */
export function manyAtWork(enc) {
    const servers = enc?.servers || [];
    return servers.length > 0 && (servers.filter((s) => s.id).length > FEW || enc.workerCount > (enc.workers || []).length);
}

/**
 * One entry per server of a running job: { id, name, set, encoding, waiting,
 * fps, watts, online }, this one first (id null). `lanes`: the job's; a node
 * with a number and no clip now is there too.
 */
export function serversAtWork(enc, { lanes = [], devices = [], power = null } = {}) {
    const key = (id) => (String(id).startsWith('node:') ? String(id).split('@')[0] : null);
    const out = new Map((enc?.servers || []).map((s) => [s.id, { ...s, set: 0, online: true, watts: null }]));
    const known = new Map();
    for (const d of devices || []) if (d?.kind === 'node') known.set(key(d.id), { name: d.nodeName || d.name, online: (known.get(key(d.id))?.online ?? false) || d.online !== false });
    for (const l of lanes || []) {
        const id = key(l.device);
        if (!out.has(id)) out.set(id, { id, name: id ? known.get(id)?.name || id.slice(5) : null, encoding: 0, waiting: 0, fps: null, set: 0, online: id ? known.get(id)?.online ?? false : true, watts: null });
        out.get(id).set += Number(l.concurrency) || 0;
    }
    for (const n of power?.nodes || []) if (out.has(`node:${n.id}`) && fin(n.totalW)) out.get(`node:${n.id}`).watts = n.totalW;
    const by = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });
    return [...out.values()].sort((a, b) => Boolean(a.id) - Boolean(b.id) || by.compare(a.name || '', b.name || ''));
}

/** What many nodes do now, in one line: "1,020 clips encoding on 126 nodes and this server". */
export function workWords(enc, opts = {}) {
    const servers = enc?.servers || [];
    const busy = servers.filter((s) => s.id && s.encoding > 0).length;
    return `${num(clipsAtWork(enc))} clips encoding on ${say('fleetTotal', { count: busy }, opts)}${servers.some((s) => !s.id && s.encoding) ? ' and this server' : ''}`;
}

/** Draws them into `box`, one line per server; the find field and what is shown stay while the numbers change. */
export function drawServers(box, list, opts) {
    const doc = box.ownerDocument;
    const v = viewOf(opts.key);
    const k = { input: 'input', btn: 'btn', ...(opts.classes || {}) };
    const w = (key, values) => esc(say(key, values, opts));
    if (!box.querySelector(`[data-nf-live="${opts.key}"]`)) {
        injectCss(doc);
        box.innerHTML = `<div class="nf" data-nf-live="${esc(opts.key)}"><p class="nf-sum"></p><input class="${esc(k.input)} nf-find" style="margin:0" type="search" placeholder="${w('fleetFind')}" aria-label="${w('fleetFind')}" value="${esc(v.q)}" autocomplete="off"><ul class="nf-lines"></ul><p class="nf-more"></p></div>`;
        const root = box.firstElementChild;
        root.addEventListener('input', () => { v.q = root.querySelector('input').value; v.shown = PAGE; root.nfDraw(); });
        root.addEventListener('click', (e) => {
            if (e.target.closest('[data-nf-more]')) v.shown += PAGE;
            else if (e.target.closest('[data-nf-every]')) v.shown = Infinity;
            else return;
            root.nfDraw();
        });
    }
    const root = box.firstElementChild;
    const put = (sel, html) => { const el = root.querySelector(sel); if (el.nfHtml !== html) { el.nfHtml = html; el.innerHTML = html; } };
    root.nfDraw = () => {
        const nodes = list.filter((s) => s.id);
        const busy = nodes.filter((s) => s.encoding > 0).length;
        const add = (key) => list.reduce((sum, s) => sum + (fin(s[key]) ? s[key] : 0), 0);
        put('.nf-sum', `${num(add('encoding'))} clips encoding on ${num(busy)} of ${w('fleetTotal', { count: nodes.length })}${list.some((s) => !s.id && s.encoding) ? ' and this server' : ''}${add('waiting') ? ` · ${num(add('waiting'))} waiting there` : ''}`);
        const match = list.filter((s) => found(s.id ? s.name : 'This server', v.q));
        const shown = match.slice(0, v.shown);
        const left = match.length - shown.length;
        put('.nf-lines', shown.map((s) => `<li${s.encoding ? '' : ' class="nf-idle"'}><b>${esc(s.id ? s.name : 'This server')}</b><span>${s.id && !s.online && !s.encoding ? 'offline' : `${num(s.encoding)}${s.set ? ` of ${num(s.set)}` : ''} encoding`}</span><span>${s.waiting ? `${num(s.waiting)} waiting there` : ''}</span><span class="nf-fps">${fin(s.fps) ? `${num(Math.round(s.fps))} fps` : ''}${fin(s.watts) ? `${fin(s.fps) ? '<br>' : ''}${num(Math.round(s.watts))} W` : ''}</span></li>`).join(''));
        put('.nf-more', `<span class="nf-count">${match.length ? w('fleetShown', { shown: shown.length, count: match.length }) : w('fleetNone')}</span>${left ? `<button type="button" class="${esc(k.btn)}" data-nf-more>${w('fleetMore', { count: Math.min(PAGE, left) })}</button>` : ''}${left > PAGE ? `<button type="button" class="${esc(k.btn)}" data-nf-every>${w('fleetEvery', { count: match.length })}</button>` : ''}`);
    };
    root.nfDraw();
}

// ---------- every server's power, in one line or in rows ----------

const nodesPower = (nodes) => {
    const off = nodes.filter((n) => !n.online).length;
    const quiet = nodes.filter((n) => n.online && !fin(n.totalW)).length;
    const watts = nodes.reduce((sum, n) => sum + (n.online && fin(n.totalW) ? n.totalW : 0), 0);
    const not = [off ? `${num(off)} offline` : '', quiet ? `${num(quiet)} without a reading` : ''].filter(Boolean).join(', ');
    return `${num(Math.round(watts))} W${not ? ` (${not})` : ''}`;
};

/**
 * The entries of a one-line list of every node, `each(n)` for up to FEW nodes;
 * of more one entry: "128 nodes 18,432 W (2 offline)".
 */
export function nodesLine(nodes, each, opts = {}) {
    if (nodes.length <= FEW) return nodes.map(each);
    return [`${say('fleetTotal', { count: nodes.length }, opts)} ${nodesPower(nodes)}`];
}

/**
 * Rows of [name, value], one per node: { rows, fold }. Of more nodes than FEW,
 * one row for all of them, and `fold` is the markup that opens to a row each:
 * `wrap(rows)` is the page's own list around them. What is open stays open
 * when the page draws it again. `value(text)`: the one row's value as the page
 * writes it.
 */
export function nodeRows(key, nodes, row, wrap, { value = (text) => text, ...opts } = {}) {
    if (nodes.length <= FEW) return { rows: nodes.map(row), fold: '' };
    injectCss(document);
    return {
        rows: [[say('fleetTotal', { count: nodes.length }, opts), value(nodesPower(nodes))]],
        fold: `<details class="nf-each" data-nf-fold="${esc(key)}"${viewOf(key).open ? ' open' : ''}><summary>${esc(say('fleetEach', {}, opts))}</summary>${wrap(nodes.map(row))}</details>`
    };
}
if (typeof document !== 'undefined') {
    // (toggle does not bubble)
    document.addEventListener('toggle', (e) => { const key = e.target?.dataset?.nfFold; if (key) viewOf(key).open = e.target.open; }, true);
}
