// Recycle Bin: restore, delete forever, empty, per vehicle.

import { $, esc, icon, api, state, bytes, plural, whenFull, toast, confirmDialog, empty, loadVehicles, store } from '../core.js';
import { readBinNote, KEPT_SAFE } from '/web/cleanupNotes.js';
import { movedWhen, filesElsewhere, offTheList } from '/web/footageDays.js';

export default {
  title: 'Recycle Bin',
  kicker: 'Moved out of the way',
  icon: 'trash',
  topics: ['bin'],
  async mount(ctx) {
    const { body, actions } = ctx;
    let dead = false;
    let scope = store.get('bin-scope', state.vehicles.length > 1 ? 'all' : (state.vehicles[0]?.id || 'all'));
    if (scope !== 'all' && !state.vehicles.some((v) => v.id === scope)) scope = 'all';
    let items = [];
    const picked = new Set(); // the ids ticked, kept while the list is drawn again
    let working = false; // several being restored: the list waits for the last one
    actions.innerHTML = `${state.vehicles.length > 1 ? `<label class="veh-pick"><span class="sr-only">Vehicle</span>${icon('car')}<select class="input" id="b-scope"><option value="all">All vehicles</option>${state.vehicles.map((v) => `<option value="${esc(v.id)}"${v.id === scope ? ' selected' : ''}>${esc(v.name)}</option>`).join('')}</select></label>` : ''}<button class="btn danger" type="button" id="b-empty">${icon('trash')} Empty</button>`;
    const name = (id) => state.vehicles.find((v) => v.id === id)?.name || '';

    let asked = 0;
    async function load() {
      if (working) return;
      const mine = ++asked;
      const of = scope === 'all' ? state.vehicles : state.vehicles.filter((v) => v.id === scope);
      let out, note;
      try {
        [out, note] = await Promise.all([api(`/api/bin?brief=1${scope === 'all' ? '' : `&vehicle=${encodeURIComponent(scope)}`}`), readBinNote(of, api)]);
      } catch (err) {
        if (dead || mine !== asked) return; // a newer load is under way
        throw err;
      }
      if (dead || mine !== asked) return;
      items = out.items || [];
      for (const id of [...picked]) if (!items.some((i) => i.id === id)) picked.delete(id);
      // (the list is drawn anew: the keyboard stays where it was)
      const at = body.contains(document.activeElement) ? document.activeElement : null;
      const held = at && { id: at.closest('[data-item]')?.dataset.item, sel: ['[data-pick]', '[data-restore]', '[data-delete]', '[data-all]', '[data-restore-picked]'].find((s) => at.matches(s)) };
      const total = items.reduce((n, i) => n + (i.bytes || 0), 0);
      $('#b-empty', actions).disabled = !items.length;
      ctx.sub(items.length ? `${plural(items.length, 'item')} · ${bytes(total)}` : '');
      body.innerHTML = `<p class="note ${note.auto ? 'warn' : 'ok'}" style="margin-bottom:18px">${icon('shield', 'ico-sm')} ${esc(note.text)}</p>
        ${items.length ? `<div class="row bin-pick"><label class="check"><input type="checkbox" data-all> Select all</label><button class="btn sm" type="button" data-restore-picked></button></div>` : ''}
        ${items.length ? items.map((i) => `<div class="bin-item" data-item="${esc(i.id)}"><label class="check"><input type="checkbox" data-pick aria-label="Select ${esc(i.label)}"${picked.has(i.id) ? ' checked' : ''}></label><div><b>${esc(i.label)}</b><br><span class="muted small">${plural(i.fileCount ?? i.files?.length ?? 0, 'file')} · ${bytes(i.bytes)} · moved ${esc(movedWhen(i, whenFull))} by ${i.reason === 'policy' ? 'a policy' : 'you'}${scope === 'all' && name(i.vehicleId) ? ` · ${esc(name(i.vehicleId))}` : ''}${i.conflict ?? (i.files || []).some((f) => f.conflict) ? ' · some files could not be restored (name taken)' : ''}</span></div>
          <div class="row"><button class="btn sm" type="button" data-restore>${icon('refresh')} Restore</button><button class="btn sm danger" type="button" data-delete>Delete forever</button></div></div>`).join('')
          : empty('The Recycle Bin is empty', 'Recordings you move here, or that a policy moves, wait here until you restore or delete them.')}`;
      drawPicked();
      if (held?.sel) {
        const row = held.id ? [...body.querySelectorAll('[data-item]')].find((r) => r.dataset.item === held.id) : body;
        row?.querySelector(held.sel)?.focus({ preventScroll: true });
      }
    }
    // the line over the list: how many are ticked
    function drawPicked() {
      const all = body.querySelector('[data-all]');
      if (!all) return;
      all.checked = picked.size === items.length;
      all.indeterminate = picked.size > 0 && !all.checked;
      const b = body.querySelector('[data-restore-picked]');
      b.innerHTML = `${icon('refresh')} ${working ? 'Restoring…' : picked.size ? `Restore ${picked.size} selected` : 'Restore selected'}`;
      b.disabled = working || !picked.size;
    }
    /** Restores each of them, on past one that cannot be, then one message about them all. */
    async function restoreAll(ids) {
      const sum = { items: 0, conflicts: 0, missing: 0, failed: 0, stayed: 0, error: '', protected: 0 };
      working = true;
      asked++; // (a list still on its way is the old one)
      for (const b of [...body.querySelectorAll('button, input'), ...actions.querySelectorAll('button, select')]) b.disabled = true;
      drawPicked();
      try {
        for (const id of ids) {
          try {
            const out = await api(`/api/bin/${encodeURIComponent(id)}/restore`, { body: {} });
            if (out.conflicts || out.missing || out.failed) sum.stayed++;
            else { sum.items++; picked.delete(id); }
            for (const k of ['conflicts', 'missing', 'failed', 'protected']) sum[k] += Number(out[k]) || 0;
            if (out.failed) sum.error = out.error || sum.error;
          } catch (err) {
            if (err.status === 401) return; // (signed out: the page goes to the sign-in)
            sum.stayed++;
            sum.error = err.message;
          }
        }
      } finally { working = false; }
      const why = [sum.conflicts ? `${plural(sum.conflicts, 'file')} could not be (a file with that name exists)` : '', sum.missing ? `${plural(sum.missing, 'file')} not found in the Recycle Bin` : '', sum.error].filter(Boolean).join('; ');
      toast(`Restored ${plural(sum.items, 'item')}${sum.stayed ? `; ${plural(sum.stayed, 'item')} not or only partly${why ? `: ${why.replace(/\.$/, '')}` : ''}` : ''}.${sum.protected ? KEPT_SAFE : ''}`, sum.stayed ? 'bad' : 'ok');
      if (dead) return;
      const pick = $('#b-scope', actions);
      if (pick) pick.disabled = false;
      await loadVehicles().catch(() => {});
      await show();
    }

    actions.addEventListener('change', (e) => {
      if (e.target.id !== 'b-scope') return;
      scope = e.target.value;
      store.set('bin-scope', scope);
      // the other vehicle's list goes at once: Empty must never count one and delete another
      items = [];
      picked.clear();
      $('#b-empty', actions).disabled = true;
      ctx.sub('');
      body.innerHTML = '<p class="loading">Loading…</p>';
      show();
    });
    // a load that failed says so, with a retry (nothing to empty meanwhile)
    const show = () => load().catch((err) => {
      items = [];
      $('#b-empty', actions).disabled = true;
      body.innerHTML = `<div class="note bad"><p>${esc(err.message)}</p><button class="btn sm" type="button" data-retry>Try again</button></div>`;
    });
    $('#b-empty', actions).addEventListener('click', async () => {
      const total = items.reduce((n, i) => n + (i.bytes || 0), 0);
      const ids = items.map((i) => i.id); // (what the question counts: later arrivals stay in the bin)
      if (!(await confirmDialog({ title: 'Empty the Recycle Bin?', body: `<p>${plural(items.length, 'item')} (${bytes(total)})${scope === 'all' ? '' : ` of ${esc(name(scope))}`} will be deleted for good. This can’t be undone.</p>`, ok: 'Empty the Bin', danger: true }))) return;
      try {
        const out = await api('/api/bin/empty', { body: { confirm: true, vehicle: scope === 'all' ? null : scope, ids } });
        toast(`Deleted ${plural(out.deleted, 'item')} (${bytes(out.bytes)}).`, out.failed > 0 ? 'bad' : 'ok');
      } catch (err) { toast(err.message, 'bad'); }
      await loadVehicles().catch(() => {});
      load();
    });
    body.addEventListener('click', async (e) => {
      if (e.target.closest('[data-retry]')) { show(); return; }
      if (e.target.closest('[data-restore-picked]')) {
        if (!working) restoreAll(items.map((i) => i.id).filter((id) => picked.has(id)));
        return;
      }
      const row = e.target.closest('[data-item]');
      if (!row) return;
      const item = items.find((i) => i.id === row.dataset.item);
      if (e.target.closest('[data-restore]')) {
        try {
          const out = await api(`/api/bin/${encodeURIComponent(item.id)}/restore`, { body: {} });
          const why = [out.conflicts ? `${out.conflicts} could not be (a file with that name exists)` : '', out.missing ? `${out.missing} not found in the Recycle Bin` : '', out.failed ? `${out.failed} could not be moved back: ${out.error || 'unknown error'}` : ''].filter(Boolean).join('; ');
          toast(`${why ? `Restored ${out.restored} file(s); ${why}.` : 'Restored.'}${out.protected ? KEPT_SAFE : ''}`, why ? 'bad' : 'ok');
        } catch (err) { toast(err.message, 'bad'); }
      } else if (e.target.closest('[data-delete]')) {
        if (!(await confirmDialog({ title: 'Delete forever?', body: `<p><b>${esc(item.label)}</b> (${bytes(item.bytes)}) will be deleted from the share. This can’t be undone.</p>`, ok: 'Delete forever', danger: true }))) return;
        try {
          await api(`/api/bin/${encodeURIComponent(item.id)}/delete`, { body: { confirm: true } });
          toast('Deleted.');
        } catch (err) {
          if (!filesElsewhere(err)) toast(err.message, 'bad');
          else await offTheList(item.id, esc(item.label), api, confirmDialog).then((off) => off && toast('Removed from the list.'), (x) => toast(x.message, 'bad'));
        }
      } else return;
      await loadVehicles().catch(() => {});
      load();
    });
    body.addEventListener('change', (e) => {
      const t = e.target;
      const id = t.closest('[data-item]')?.dataset.item;
      if (t.matches('[data-all]')) {
        for (const i of items) if (t.checked) picked.add(i.id); else picked.delete(i.id);
        for (const box of body.querySelectorAll('[data-pick]')) box.checked = t.checked;
      } else if (id && t.matches('[data-pick]')) {
        if (t.checked) picked.add(id); else picked.delete(id);
      } else return;
      drawPicked();
    });
    body.innerHTML = '<p class="loading">Loading…</p>';
    await load();
    return {
      // (a page still waiting, or showing an error, gets the answer or the error either way)
      refresh() { (body.querySelector('[data-item], .empty') ? load().catch(() => {}) : show()); },
      destroy() { dead = true; }
    };
  }
};
