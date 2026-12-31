// Whether this account is an administrator's, for what a page offers. The server decides every
// request by itself: this only keeps buttons away that it would refuse.
//
// The answer can change while the page is open: with "admin pages only from the home network" on,
// an administrator away from home has a watch-only view. And the question itself can fail, on a
// server that restarts. So it is asked again until it is answered, and again whenever the
// connection comes back. A question that failed says nothing: what was known stays, and what was
// never known is null, which is neither an administrator nor watch-only.
//
//   const role = watchRole(() => api('/api/auth/me'), (admin) => { state.admin = admin; ... });
//   await role.asked; // the first answer, or its first failure: a start waits for no more
//
// A control only an administrator can use carries data-for-admin. Each interface's CSS hides those
// until this file has marked the page as an administrator's (sentry-admin on <html>): they come and
// go with the answer, and the page they are on is not drawn again.

const WAITS = [2000, 5000, 15000, 30000];

/** ask: reads /api/auth/me. changed(admin): told each new answer, true or false. */
export function watchRole(ask, changed) {
  const role = { admin: null, asked: null, stop };
  let asking = 0; // the newest question: an older answer that comes late is not used
  let failed = 0;
  let timer = 0;
  async function again() {
    const mine = ++asking;
    clearTimeout(timer);
    timer = 0;
    let me = null;
    try { me = await ask(); } catch { /* asked again below */ }
    if (mine !== asking) return role.admin;
    if (!me?.role) {
      timer = setTimeout(again, WAITS[Math.min(failed++, WAITS.length - 1)]);
      return role.admin;
    }
    failed = 0;
    const admin = me.role === 'admin';
    if (admin !== role.admin) {
      role.admin = admin;
      document.documentElement.classList.toggle('sentry-admin', admin);
      changed(admin);
    }
    return admin;
  }
  const shown = () => { if (!document.hidden && timer) again(); };
  /** For a page that is left: nothing is asked or told any more. */
  function stop() {
    asking++;
    clearTimeout(timer);
    timer = 0;
    removeEventListener('sentry-live-again', again);
    removeEventListener('online', again);
    document.removeEventListener('visibilitychange', shown);
  }
  // (sentry-live-again: the live updates are connected again, as web/critical.js hears it)
  addEventListener('sentry-live-again', again);
  addEventListener('online', again);
  document.addEventListener('visibilitychange', shown);
  role.asked = again();
  return role;
}

/** What stands in the place of a page that only administrators have. */
export function adminsOnlyText(admin, page) {
  return admin === false ? `${page} is for administrators.` : 'The server has not said yet whether this account is an administrator’s. This page opens once it has.';
}

/** Draws the page again for the new answer, once no window is open and no field is being filled in. */
export function drawWhenFree(draw) {
  let timer = 0;
  return function free() {
    clearTimeout(timer);
    if (document.querySelector('dialog[open]') || document.activeElement?.matches?.('input, select, textarea')) timer = setTimeout(free, 1000);
    else draw();
  };
}
