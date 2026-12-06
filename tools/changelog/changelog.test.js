'use strict';

// changelog.json is valid, CHANGELOG.md is in step with it, and a release's
// notes hold only the changes since the build before.

const test = require('node:test');
const assert = require('node:assert');
const fs = require('fs');
const path = require('path');
const cl = require('./changelog');

const REPO = path.join(__dirname, '..', '..');

test('changelog.json is valid', () => {
  assert.deepEqual(cl.validate(cl.load()), []);
});

test('CHANGELOG.md is made from changelog.json (node tools/changelog/changelog.js write)', () => {
  assert.equal(fs.readFileSync(path.join(REPO, 'CHANGELOG.md'), 'utf8'), cl.markdown(cl.load()));
});

test('the image carries changelog.json beside BUILD_INFO.json', () => {
  const dockerfile = fs.readFileSync(path.join(REPO, 'Dockerfile'), 'utf8');
  assert.match(dockerfile, /^COPY [^\n]*\bchangelog\.json\b[^\n]* \.\/$/m);
  const ignore = fs.readFileSync(path.join(REPO, '.dockerignore'), 'utf8');
  assert.doesNotMatch(ignore, /^changelog\.json$/m);
});

const doc = () => ({
  builds: [
    { build: 'next', title: 'Waiting', changes: [{ type: 'new', text: 'A' }, { type: 'fixed', text: 'B' }] },
    { build: 12, date: '2026-01-02', commit: 'a'.repeat(40), title: 'Twelve', changes: [{ type: 'security', text: 'C' }] },
    { build: 10, date: '2026-01-01', title: 'Ten', changes: [{ type: 'improved', text: 'D' }] }
  ],
  notPublished: [{ build: 11, why: 'failed' }]
});

test('validate names what is wrong', () => {
  assert.deepEqual(cl.validate(doc()), []);
  const bad = doc();
  bad.builds.push({ build: 'next', title: 'x', changes: [{ type: 'new', text: 'x' }] });
  bad.builds[1].changes[0].type = 'feature';
  bad.builds[2].build = 13;
  bad.notPublished.push({ build: 12, why: 'x' });
  const e = cl.validate(bad).join('\n');
  assert.match(e, /"next" entry comes first/);
  assert.match(e, /"type" is one of new, improved, fixed, security/);
  assert.match(e, /newest first/);
  assert.match(e, /build 12 is also listed as published/);
});

// a fake git: tags, whether changelog.json changed since a commit, commit subjects
const fakeGit = ({ tags = [], changed = true, subjects = [] } = {}) => (...a) => {
  if (a[0] === 'tag') return tags.join('\n');
  if (a[0] === 'diff') return changed ? 'changelog.json' : '';
  if (a[0] === 'log') return subjects.join('\n');
  return null;
};

test('a new build takes the waiting entry, with only its own changes', () => {
  const r = cl.release(doc(), 13, { gitFn: fakeGit({ tags: ['build-12', 'build-10'] }) });
  assert.equal(r.tag, 'build-13');
  assert.equal(r.title, 'Build 13: Waiting');
  assert.equal(r.source, 'changelog');
  assert.match(r.body, /### New\n\n- A\n\n### Fixed\n\n- B/);
  assert.doesNotMatch(r.body, /- C|- D/, 'never the older builds');
  assert.match(r.body, /Changes since build 12/);
});

test('a waiting entry left over from the build before is not used again: the commits since are', () => {
  const r = cl.release(doc(), 13, { gitFn: fakeGit({ tags: ['build-12'], changed: false, subjects: ['Fix one', 'Downloads badge: update the count', 'Fix two'] }) });
  assert.equal(r.title, 'Build 13');
  assert.match(r.source, /^commits/);
  assert.match(r.body, /- Fix one\n- Fix two/);
  assert.doesNotMatch(r.body, /Downloads badge/);
});

test('a backfilled build takes its own entry', () => {
  const r = cl.release(doc(), 12, { gitFn: fakeGit() });
  assert.equal(r.title, 'Build 12: Twelve');
  assert.match(r.body, /### Security\n\n- C/);
  assert.match(r.body, /Changes since build 10/);
});

test('without an entry, the commit subjects since the previous build', () => {
  const d = doc();
  d.builds.shift();
  const r = cl.release(d, 14, { gitFn: fakeGit({ subjects: [] }) });
  assert.equal(r.source, 'commits');
  assert.match(r.body, /- Maintenance\./);
});

test('stamp gives the waiting entry its number and date', () => {
  const d = cl.stamp(doc(), 13, '2026-02-03');
  assert.deepEqual(d.builds[0], { build: 13, date: '2026-02-03', title: 'Waiting', changes: doc().builds[0].changes });
  assert.deepEqual(cl.validate(d), []);
  assert.throws(() => cl.stamp(d, 14), /no waiting/);
});

test('the Image workflow makes a release only after publishing from main, with only contents: write, and never fails the run', () => {
  const wf = fs.readFileSync(path.join(REPO, '.github/workflows/image.yml'), 'utf8');
  const job = wf.slice(wf.indexOf('\n  release:'));
  assert.ok(wf.indexOf('\n  release:') > wf.indexOf('\n  publish:'), 'after publish');
  assert.match(job, /\n    needs: \[names, publish\]\n/, 'only once the images are tagged');
  assert.match(job, /\n    if: needs\.names\.outputs\.tag == 'latest'\n/, 'only for a release from main');
  assert.match(job, /\n    continue-on-error: true\n/, 'a failed release never fails the run');
  assert.match(job, /\n    permissions:\n      contents: write\n    steps:/, 'contents: write and nothing else');
  assert.match(job, /node tools\/changelog\/changelog\.js release "\$n"/);
  assert.match(job, /gh release create "\$TAG" --target "\$SHA"/);
  const top = wf.slice(wf.indexOf('\npermissions:'), wf.indexOf('\njobs:'));
  assert.match(top, /contents: read/);
  assert.doesNotMatch(wf.slice(0, wf.indexOf('\n  release:')), /contents: write/, 'no other job may write the repository');
  const backfill = fs.readFileSync(path.join(REPO, '.github/workflows/releases.yml'), 'utf8');
  assert.match(backfill, /\non:\n  workflow_dispatch:\n\n/, 'the backfill runs by hand only');
  assert.doesNotMatch(backfill, /gh release (delete|edit "build-\$n")|docker|packages: write/, 'never removes or rewrites a release, never publishes an image');
});
