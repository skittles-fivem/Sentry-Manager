'use strict';

// The Viewer's Export panel (web/exportPanel.js): the start and the end can be
// fine-tuned a second or five at a time, across clips, and every interface
// pack shows where the player is now.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const ROOT = path.join(__dirname, '..');
const load = (rel) => import(pathToFileURL(path.join(ROOT, rel)).href);
const read = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8');

const CLIPS = [{ len: 60 }, { len: 59 }, { len: 60 }];

test('a nudge moves along the playlist, across clips, and stays inside it', async () => {
  const { moved } = await load('web/exportPanel.js');
  assert.deepEqual(moved(CLIPS, { index: 1, t: 10 }, 5), { index: 1, t: 15 });
  assert.deepEqual(moved(CLIPS, { index: 1, t: 2 }, -5), { index: 0, t: 57 }, 'back into the clip before');
  assert.deepEqual(moved(CLIPS, { index: 1, t: 57 }, 5), { index: 2, t: 3 }, 'on into the next clip (this one is 59 s)');
  assert.deepEqual(moved(CLIPS, { index: 0, t: 3 }, -5), { index: 0, t: 0 }, 'never before the first clip');
  assert.deepEqual(moved(CLIPS, { index: 2, t: 58 }, 5), { index: 2, t: 60 }, 'never past the last');
  assert.deepEqual(moved([], { index: 0, t: 3 }, 5), { index: 0, t: 3 });
});

test('nudges and the first 30 seconds stop at a gap in the footage instead of jumping hours', async () => {
  const { moved, follows } = await load('web/exportPanel.js');
  // a whole day: two clips back to back in the morning, then one in the evening
  const day = [
    { key: '2024-05-01_08-00-00', len: 60 },
    { key: '2024-05-01_08-01-00', len: 59.5 },
    { key: '2024-05-01_17-30-00', len: 60 }
  ];
  assert.equal(follows(day, 0), true, 'the next minute carries straight on');
  assert.equal(follows(day, 1), false, 'nine hours later is a gap');
  assert.equal(follows(day, 2), false, 'nothing after the last');
  assert.deepEqual(moved(day, { index: 0, t: 50 }, 30), { index: 1, t: 20 }, 'on into the next minute');
  assert.deepEqual(moved(day, { index: 1, t: 50 }, 30), { index: 1, t: 59.5 }, 'stops at the end of the drive, not 5:30 PM');
  assert.deepEqual(moved(day, { index: 2, t: 2 }, -5), { index: 2, t: 0 }, 'nor back over the gap');
  assert.deepEqual(moved(day, { index: 1, t: 2 }, -5), { index: 0, t: 57 }, 'back into the minute before');
  // a clip's time from a path-like key works too
  assert.equal(follows([{ key: 'RecentClips/2024-05-01_08-00-00-front.mp4', len: 60 }, { key: '2024-05-01 08:01:00', len: 60 }], 0), true);
});

test('a nudged stretch is the clips between, in playing order', async () => {
  const { moved, partsBetween } = await load('web/exportPanel.js');
  const start = moved(CLIPS, { index: 1, t: 1 }, -5);
  const parts = partsBetween(CLIPS, start, { index: 1, t: 20 });
  assert.deepEqual(parts.map((p) => [p.i, p.from, p.to]), [[0, 56, 60], [1, 0, 20]]);
});

test('the panel says where the player is and offers the nudges; Horizon draws the stretch and the time of day', () => {
  const xp = read('web/exportPanel.js');
  assert.match(xp, /Player now at/);
  assert.match(xp, /data-x="nudge"/);
  assert.match(xp, /onRange/);
  const hz = read('examples/ui-packs/horizon/web/hz/pages/viewer.js');
  assert.match(hz, /onRange: \(r\) =>/);
  assert.match(hz, /seek: \(\{ index, t \}\) =>/);
  assert.match(hz, /id="vw-xr"/);
  assert.match(read('examples/ui-packs/horizon/web/hz/app.css'), /\.tl-xr \{/);
});
