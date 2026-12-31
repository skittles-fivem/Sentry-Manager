// Whether a click on the dimmed page around a window is meant to close it. Text selected with the
// mouse from inside the window to outside it ends with such a click too, though nobody clicked there:
// it counts only when the button was also pressed out there.
// (src/renderer/scripts/lib/clickAway.js is the same file for the original interface; web/app.js has it inline)
let pressed = null;
if (typeof document !== 'undefined') {
    document.addEventListener('pointerdown', (e) => { pressed = e.target; }, true);
    // (a click made by a script or the keyboard has no press of its own)
    document.addEventListener('click', () => { setTimeout(() => { pressed = null; }, 0); }, true);
}

/** `e`: a click; `around`: what lies around the window (or the <dialog>, whose backdrop it is). */
export const clickedAway = (e, around) => e.target === around && (pressed === null || pressed === around);
