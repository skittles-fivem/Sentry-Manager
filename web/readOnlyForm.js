// A form of settings as a watch-only account sees it: the saved values stay readable, nothing can be
// changed, and a line says why. Controls outside the form (such as the vehicle picker) stay usable.

/** admin: false for a watch-only account, null while the server has not said (web/accountRole.js). */
export function makeFormReadOnly(form, admin = false) {
  for (const control of form.elements) control.disabled = true;
  form.addEventListener('submit', (event) => event.preventDefault());
  const why = document.createElement('p');
  why.className = 'read-only-why';
  why.style.cssText = 'margin:14px 0 0;font-size:13px;opacity:.85';
  why.textContent = admin === null ? 'This can be changed once the server has said that this account is an administrator’s.' : 'Only an administrator can change this.';
  form.append(why);
}
