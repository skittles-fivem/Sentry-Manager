// What the Benchmark's speed tuner (lean/src/converter/tune.rs) says of one run, for every
// interface's Encoder: with Constant quality it looks for quicker settings first, and later
// conversions use what it finds. The Studio Encoder page (benchmarkLines in
// src/renderer/scripts/features/footageConverter.js) says the same.

/** One plain line about a run's `tuned`, or '' when nothing was looked for. */
export function tunedLine(run) {
    const t = run?.tuned;
    if (!t) return '';
    if (t.faster === true && Number.isFinite(t.speedup)) {
        const change = Number(t.sizeChangePercent) || 0;
        return `Found settings ${t.speedup}× as fast at the same measured picture quality (${change > 0 ? '+' : ''}${change}% size). Conversions at this quality level now use them.`;
    }
    if (t.error) return 'The search for quicker settings did not finish, so the usual settings stay.';
    if (!(t.tried > 1)) return 'None of the quicker settings works on this device, so the usual ones stay.';
    return 'The usual settings are already the quickest that keep the picture quality and the size.';
}

/** What the page says while the tuner runs: progress is { step: 'tune', index, total }. */
export const tuneProgress = (p) => `looking for the quickest settings (${p.index} of ${p.total})`;
