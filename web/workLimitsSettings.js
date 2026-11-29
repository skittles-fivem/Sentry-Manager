// Settings → Advanced → Background work, the same in every interface that
// shows it (admins only: /api/settings/work-limits answers nobody else). How
// many clips the background jobs handle at once, picked from the memory and
// CPUs this server's container has (server/workLimits.js), with why; an
// admin can type a number for any of them, and an empty box is automatic.
// Plain markup (sentry-wl-*), colours inherited; the interface passes its
// own button and input classes.
//
// Below the limits, the Low memory switch (/api/settings/low-memory): the
// ffmpeg work this app starts runs at the smallest counts and decodes with one
// thread, with what gets slower and the memory in use now. A server without
// it answers 404, and then that part is not shown.
//
//   const w = createWorkLimitsSettings(el, { cls: { btn, primary, input }, toast, scope });
//   w.destroy();

const STYLE = `
.sentry-wl{display:flex;flex-direction:column;gap:12px;font-size:14px;line-height:1.5;min-width:0}
.sentry-wl p{margin:0}
.sentry-wl .wl-muted{opacity:.74}
.sentry-wl .wl-small{font-size:12.5px}
.sentry-wl .wl-list{display:flex;flex-direction:column;margin:0;padding:0;list-style:none}
.sentry-wl .wl-list li{display:grid;grid-template-columns:minmax(0,1fr) 96px;gap:4px 14px;align-items:center;padding:10px 0;border-top:1px solid rgba(127,127,127,.22)}
.sentry-wl .wl-list li:first-child{border-top:0}
.sentry-wl .wl-list b{font-weight:600}
.sentry-wl .wl-in{box-sizing:border-box;padding:7px 9px;border-radius:7px;border:1px solid rgba(127,127,127,.45);background:transparent;color:inherit;font:inherit;width:100%;min-width:0}
.sentry-wl .wl-row{display:flex;flex-wrap:wrap;gap:8px 12px;align-items:center}
.sentry-wl .wl-btn{all:unset;box-sizing:border-box;cursor:pointer;padding:7px 12px;border-radius:7px;border:1px solid rgba(127,127,127,.45);font-weight:600;white-space:nowrap;text-align:center}
.sentry-wl .wl-btn:hover{background:rgba(127,127,127,.14)}
.sentry-wl .wl-btn:focus-visible{outline:2px solid currentColor;outline-offset:2px}
.sentry-wl .wl-tag{display:inline-block;font-size:11px;font-weight:700;padding:1px 8px;border-radius:999px;background:rgba(127,127,127,.18);white-space:nowrap;vertical-align:1px}
.sentry-wl .wl-err{color:#e5484d}
.sentry-wl [hidden]{display:none!important}
.sentry-wl .wl-work{display:contents}
.sentry-wl .wl-low{display:flex;flex-direction:column;gap:10px;padding-top:12px;border-top:1px solid rgba(127,127,127,.22);min-width:0;overflow-wrap:anywhere}
.sentry-wl .wl-switch{display:flex;gap:12px;align-items:flex-start;cursor:pointer;min-width:0}
.sentry-wl input.wl-check{appearance:auto;-webkit-appearance:checkbox;box-sizing:border-box;width:20px;height:20px;min-width:20px;margin:1px 0 0;padding:0;border:0;border-radius:0;background:none;flex:none;cursor:pointer}
.sentry-wl input.wl-check:focus-visible{outline:2px solid currentColor;outline-offset:2px}
.sentry-wl input.wl-check:disabled{cursor:default;opacity:.6}
.sentry-wl .wl-slow{margin:0;padding-left:20px;display:flex;flex-direction:column;gap:4px}
`;
const esc = (t) => String(t ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const H = { 'Content-Type': 'application/json', 'X-Requested-With': 'sentry-six-manager' };
async function request(url, opts = {}) {
  const r = await fetch(url, { credentials: 'same-origin', ...opts, headers: { ...H, ...(opts.headers || {}) } });
  const d = await r.json().catch(() => ({}));
  if (!r.ok) throw Object.assign(new Error(d.error || `That did not work (${r.status}).`), { status: r.status });
  return d;
}
const ROWS = [
  ['speedIndex', 'Speed index', 'Clips read at once for the speed graph and place search, at most (it starts at one and adds more while the server keeps up).'],
  ['codecChecks', 'Codec checks', 'Clips whose video format is read at once after a scan.'],
  ['scrubPreviews', 'Scrub previews', 'Viewer timeline previews made at once.'],
  ['telemetryReads', 'Car data reads', 'Clips whose car data (every frame) is read at once for the dashboard.'],
  ['thumbnails', 'Thumbnails', 'Recording card pictures and Studio clip previews made at once.'],
];
const SIZES = { small: 'a small server', medium: 'a mid-size server', big: 'a full-size server' };
const gb = (b) => `${(b / 1024 ** 3).toFixed(1)} GB`;
const size = (b) => (b >= 1024 ** 3 ? gb(b) : `${Math.round((Number(b) || 0) / 1024 ** 2)} MB`);
const atATime = (n) => (n === 1 ? 'one at a time' : `${esc(n)} at a time`);
// "(instead of 3)", or "(as now)" where the normal count is already that low
const instead = (c) => (c.normal > c.low ? ` (instead of ${esc(c.normal)})` : ' (as now)');
let uid = 0;

export function createWorkLimitsSettings(el, { cls = {}, toast = null, scope } = {}) {
  const api = async (url, opts = {}) => {
    scope?.check();
    try { return await request(url, { ...opts, signal: scope?.signal }); }
    finally { scope?.check(); }
  };
  if (!document.getElementById('sentry-wl-css')) {
    const style = document.createElement('style');
    style.id = 'sentry-wl-css';
    style.textContent = STYLE;
    document.head.appendChild(style);
  }
  const btn = cls.btn || 'wl-btn';
  const primary = cls.primary || btn;
  const input = `wl-in${cls.input ? ` ${cls.input}` : ''}`;
  let alive = true;
  el.classList.add('sentry-wl');
  el.innerHTML = '<div class="wl-work"></div><div class="wl-low" hidden></div>';
  const work = el.querySelector('.wl-work');
  const lowBox = el.querySelector('.wl-low');
  const id = `sentry-wl-low-${++uid}`;
  let limits = null; // the last work-limits answer, for its "In use now" line
  let low = null; // the last low-memory answer; null while unknown or not there

  // what is in use now; with Low memory on, scrub previews and thumbnails at its count
  const inUse = (w) => `In use now: ${ROWS.map(([k, label]) => {
    const n = low?.on && low.counts?.[k] ? Math.min(w.limits[k], low.counts[k].low) : w.limits[k];
    return `${esc(label.toLowerCase())} ${esc(n)}`;
  }).join(', ')}.`;
  const showInUse = () => {
    const s = work.querySelector('[data-in-use]');
    if (s && limits) s.innerHTML = inUse(limits);
  };

  function draw(w, error = '') {
    limits = w;
    const r = w.resources;
    const from = (x) => (x === 'container' ? 'the container limit' : 'this machine');
    work.innerHTML = `<p>Picked for ${esc(SIZES[w.tier] || w.tier)}: <b>${esc(gb(r.memoryBytes))}</b> of memory (${from(r.memoryFrom)}) and <b>${esc(r.cpus)}</b> CPU${r.cpus === 1 ? '' : 's'} (${from(r.cpusFrom)}). Leave a box empty to keep it automatic.</p>
<form class="wl-form" novalidate><ul class="wl-list">${ROWS.map(([k, label, help]) => `<li><span><b>${esc(label)}</b> ${w.override[k] ? '<span class="wl-tag">Set by hand</span>' : ''}<br><span class="wl-muted wl-small">${esc(help)}</span></span><input class="${input}" type="number" inputmode="numeric" min="1" max="${w.max[k]}" step="1" name="${k}" value="${w.override[k] ?? ''}" placeholder="Auto: ${w.auto[k]}" aria-label="${esc(label)} (automatic: ${w.auto[k]})"></li>`).join('')}</ul>
${error ? `<p class="wl-err">${esc(error)}</p>` : ''}<div class="wl-row"><button class="${primary}" type="submit">Save</button><button class="${btn}" type="button" data-auto ${Object.keys(w.override).length ? '' : 'disabled'}>All automatic</button><span class="wl-muted wl-small" data-in-use>${inUse(w)}</span></div></form>`;
    const form = work.querySelector('form');
    const save = async (body) => {
      try {
        const next = await api('/api/settings/work-limits', { method: 'PUT', body: JSON.stringify(body) });
        if (!alive) return;
        draw(next);
        toast?.('Background work limits saved.');
      } catch (e) {
        if (alive && e.name !== 'AbortError') draw(w, e.message);
      }
    };
    form.onsubmit = (e) => {
      e.preventDefault();
      save(Object.fromEntries(ROWS.map(([k]) => [k, form.elements[k].value.trim() || null])));
    };
    work.querySelector('[data-auto]').onclick = () => save({});
  }

  function drawLow(l, error = '') {
    low = l;
    const c = l.counts || {};
    const m = l.memory || {};
    const slow = [];
    if (c.scrubPreviews) slow.push(`Viewer timeline previews made ${atATime(c.scrubPreviews.low)}${instead(c.scrubPreviews)}.`);
    if (c.thumbnails) slow.push(`Recording card pictures and Studio clip previews made ${atATime(c.thumbnails.low)}${instead(c.thumbnails)}.`);
    if (c.conversions) slow.push(`Conversions encode and verify ${c.conversions.low === 1 ? 'one clip' : `${esc(c.conversions.low)} clips`} at a time, over every job (instead of each job's own number at once), so they take longer.`);
    slow.push('Each of these ffmpeg runs also decodes with one thread, so each one is slower.');
    lowBox.hidden = false;
    lowBox.innerHTML = `<label class="wl-switch" for="${id}"><input class="wl-check" type="checkbox" id="${id}" aria-labelledby="${id}-name" aria-describedby="${id}-help"${l.on ? ' checked' : ''}><span><b id="${id}-name">Low memory</b><br><span class="wl-muted wl-small" id="${id}-help">Runs the ffmpeg work this app starts at the smallest counts, and decodes with one thread, to use as little memory as it can.</span></span></label>
<p>What gets slower when it is on:</p><ul class="wl-slow">${slow.map((t) => `<li>${t}</li>`).join('')}</ul>
<p class="wl-muted wl-small">Nothing it makes changes: the same pictures, and conversions stay identical and fully checked. A change applies to the next preview, picture or clip; work already running finishes as it started.</p>
${error ? `<p class="wl-err">${esc(error)}</p>` : ''}<div class="wl-row"><span>Memory in use now: the app <b>${esc(size(m.appBytes))}</b>, its ffmpeg and other helpers <b>${esc(size(m.childrenBytes))}</b> (${esc(m.children ?? 0)} running)</span><button class="${btn}" type="button" data-refresh>Refresh</button></div>`;
    showInUse();
    const box = lowBox.querySelector('input');
    const refresh = lowBox.querySelector('[data-refresh]');
    // one request at a time; the redraw puts the focus back where it was
    const run = async (opts, after) => {
      const focus = box.matches?.(':focus') ? 'input' : refresh.matches?.(':focus') ? '[data-refresh]' : '';
      box.disabled = refresh.disabled = true;
      try {
        const next = await api('/api/settings/low-memory', opts);
        if (!alive) return;
        drawLow(next);
        after?.(next);
      } catch (e) {
        if (alive && e.name !== 'AbortError') drawLow(l, e.message);
      }
      if (alive && focus) lowBox.querySelector(focus)?.focus?.();
    };
    box.onchange = () => run({ method: 'PUT', body: JSON.stringify({ on: box.checked }) },
      (next) => toast?.(next.on ? 'Low memory turned on.' : 'Low memory turned off.'));
    refresh.onclick = () => run({});
  }

  api('/api/settings/work-limits').then((w) => { if (alive) draw(w); }, (e) => {
    if (alive && e.name !== 'AbortError') work.innerHTML = `<p class="wl-err">${esc(e.message)}</p>`;
  });
  // an older server has no Low memory (404): that part stays hidden
  api('/api/settings/low-memory').then((l) => { if (alive) drawLow(l); }, (e) => {
    if (!alive || e.name === 'AbortError' || e.status === 404 || e.status === 403) return;
    lowBox.hidden = false;
    lowBox.innerHTML = `<p class="wl-err">${esc(e.message)}</p>`;
  });
  return {
    destroy() {
      alive = false;
      low = null;
      limits = null;
      el.classList.remove('sentry-wl');
      el.innerHTML = '';
    },
  };
}
