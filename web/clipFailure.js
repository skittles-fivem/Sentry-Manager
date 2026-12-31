// Why a converted clip failed, in plain words, for every interface's
// Encoder page. The server sends failure.detail (the check that refused and
// what did not match, "observed != recorded") with an unsafe-owned-path or
// source-changed failure, and what the node said with a node-encode-failed
// one; it is kept in memory only, so after a restart the detail says "not
// known". The checks guard the original footage: a file that
// is not provably the version that was converted is never replaced.
//
// The Studio Encoder page (src/renderer/scripts/features/footageConverter.js)
// has the same words; tools/encoderRefusal.test.js keeps the two the same.

const NOT_KNOWN = [/^not known/i, 'The reason is not known: this clip failed before the server last restarted. Run it again (Retry failed, or a new Encoder job if Retry failed is refused) and the reason shows here and in the server log.'];

// unsafe-owned-path: a file the converter made or recorded is not exactly that file
const UNSAFE_OWNED_PATH = [
    NOT_KNOWN,
    [/nlink \d+ != 1/, 'The file has a second name (a hard link, often left by a backup or deduplication), so it was not touched.'],
    [/realpath|linked folder|symlink/i, 'Its folder is reached through a linked folder (a symlink), so it was not touched.'],
    [/outside/i, 'The file is outside the folder chosen for this conversion, so it was not touched.'],
    [/not a regular file/i, 'It is not a plain file, so it was not touched.'],
    [/\b(dev|ino) \S+ != /, 'Something else replaced or moved the file while it was being converted, so it was not touched.'],
    [/\bsize \S+ != |sha256|changed/i, 'The file changed while it was being converted, so it was not touched.'],
    [/./, 'A safety check on the file did not pass, so it was not touched.'],
];

// source-changed: the original is not provably the version that was converted
const KEPT = 'The original was kept as it is, not replaced.';
const SOURCE_CHANGED = [
    NOT_KNOWN,
    [/contents the same both times/, `The file changed after it was checked: its metadata time (ctime) changed, its contents did not. Something kept changing its permissions or attributes while it was read. ${KEPT} Run it again.`],
    [/nlink \d+ != 1[^;]*the Encoder's backup name/, `The file has a second name (a hard link), BACKUP-… beside it, left by an earlier Encoder replace that did not finish. ${KEPT}`],
    [/nlink \d+ != 1/, `The file has a second name (a hard link), often made by a backup or deduplication tool. ${KEPT}`],
    [/ENOENT|moved or deleted/, `The file changed after it was checked: it was moved or deleted. ${KEPT}`],
    [/realpath|linked folder/i, `Its folder is reached through a linked folder (a symlink), so it was not replaced. ${KEPT}`],
    [/not a regular file/i, `It is not a plain file, so it was not replaced. ${KEPT}`],
    [/bytes differ|sha256 differs/, `The file changed after it was checked: its contents changed. ${KEPT}`],
    [/\bino \S+ != |dev:ino/, `The file changed after it was checked: it was replaced by another file. ${KEPT}`],
    [/\bdev \S+ != /, `The file changed after it was checked: the share it is on was mounted again (its device number changed). ${KEPT} Run it again.`],
    [/\bsize \S+ != |size changed|bytes read \S+ != size/, `The file changed after it was checked: its size changed. ${KEPT}`],
    [/mtime_ns/, `The file changed after it was checked: it was written to while it was read. ${KEPT}`],
    [/ctime_ns/, `The file changed after it was checked: its metadata time (ctime) changed while it was read. ${KEPT} Run it again.`],
    [/./, `The file changed after it was checked. ${KEPT}`],
];

// node-encode-failed: what the node (or the connection to it) said. lean/src/nodes has these words:
// worker.rs the node's answers, main_side.rs and client.rs this server's
const NODE_ENCODE_FAILED = [
    NOT_KNOWN,
    [/^This server could not (read|save) the clip/i, 'This server could not read the clip, or could not save what the node sent back. Check this server\'s free disk space and its access to the footage folder, then use Retry failed.'],
    [/^No such node\b/i, 'The node was removed under Nodes, so this job could not send it the clip. Start a new Encoder job with another device, or pair the node again first.'],
    [/did not list its devices/i, 'The node was not ready to take clips, most likely because it had just started. Wait a minute, then use Retry failed.'],
    [/^Not found$/i, 'The other server no longer works as a node. Turn on "Let another server use this one" under Nodes there, then use Retry failed.'],
    [/^This node could not save the clip/i, 'The node could not save this clip on its own disk. Check that it can write to its /data folder, then use Retry failed.'],
    [/short of disk space|could not encode the clip:.*No space left on device/i, 'The node did not have enough free disk space for this clip. Besides room for the clips it already has, it needs three times this clip\'s size and 2 GB more, free where its /data folder is. Free some space there, then use Retry failed.'],
    [/made no progress/i, 'The node took this clip, but its encoder stood still and was stopped. Restart the node, then use Retry failed. If it happens again, check its graphics card and driver.'],
    [/could not encode the clip:.*killed \(signal 9\)/i, 'Something on the node killed this encode, most likely because the node ran out of memory. Lower the node\'s clips at once or give it more memory, then use Retry failed.'],
    [/could not encode the clip:.*(OpenEncodeSessionEx failed|No capable devices found)/i, 'The node took this clip, but its graphics card did not start another encode. Mostly that is too many at once on that card: the node\'s own conversions, this server on the same card, or another program. Lower the node\'s clips at once, then use Retry failed. If it happens with one clip at a time too, check the card\'s driver.'],
    [/^The node could not encode the clip/i, 'The node took this clip, but its own encoder failed on it. Its log has more. If every clip fails there, check the node\'s graphics card and driver.'],
    [/set to Off/i, 'The graphics card or CPU this clip was sent to is set to Off for the node. Set its clips at once again under Parallel conversions in the Encoder (if another server uses this node too, it may have turned it off), then use Retry failed.'],
    [/No such device|no longer has that device/i, 'The node no longer has the graphics card or CPU this clip was sent to. Choose another one for a new Encoder job.'],
    [/stayed busy|slots are busy|stopped converting the clips waiting/i, 'The node stayed busy with other clips and did not get to this one. Use Retry failed when it has less to do.'],
    [/certificate|^Not paired|Too many refused requests/i, 'The node is no longer paired with this server, or is not the server that was paired. If you reset it, remove it under Nodes and pair it again.'],
    [/connection|Could not reach|did not answer|took too long|lost the clip|No such job/i, 'The node was lost while it had this clip. Check that it is on and that the network between the two servers is steady, then use Retry failed.'],
    [/./, 'This clip did not come back converted from the node. The reason is below.'],
];

const TABLES = { 'unsafe-owned-path': UNSAFE_OWNED_PATH, 'source-changed': SOURCE_CHANGED, 'node-encode-failed': NODE_ENCODE_FAILED };

// failures without a detail that still need plain words: an encode stopped
// from outside (out of memory, or killed), tried again 3 times by the server
const NO_DETAIL = {
    'out-of-memory': 'The server ran out of memory while encoding this clip, so Linux stopped the encode. It was tried again 3 times, and fewer clips now encode at once on the CPU. Retry failed runs it again; if it keeps happening, lower Clips at once or give the server more memory.',
    'encoder-killed': 'Something outside the app stopped the encode (it was killed). It was tried again 3 times. Retry failed runs it again.',
    'source-read-only': 'This server cannot write to the clip\'s folder, so its original could not be replaced and was kept as it is. Give the server write access to the folder, then use Retry failed, or convert to a separate folder.',
};

// every code a clip fails with, and the codes of a check or a button that did not work, in a few
// words: [the Studio page's key, words, codes]. footageConverter.js has the same table, with its
// translations; tools/encoderRefusal.test.js keeps the two the same.
const CODE_WORDS = [
    ['whyEncode', 'the encode failed', 'encoder-failed'],
    ['whyNode', 'the node did not convert it', 'node-encode-failed'],
    ['whyNoEncoder', 'no working encoder was found for it', 'encoder-unavailable node-no-encoder unsupported device-unsupported'],
    ['whyCheck', 'the new file did not pass its check', 'verification-failed decode-failed probe-failed container-invalid codec-mismatch dimension-mismatch duration-mismatch frame-count-mismatch empty-output candidate-unreadable candidate-changed snapshot-failed snapshot-cleanup-failed snapshot-transfer-failed node-picture-mismatch invalid-publication-artifact publication-artifact-changed final-validation-failed destination-validation-failed'],
    ['whyTelemetry', 'the driving data could not be carried over', 'telemetry-invalid telemetry-mismatch source-timeline-mismatch'],
    ['whySize', 'the new file missed its size target', 'profile-size'],
    ['whyNotSmaller', 'the new file was not smaller', 'not-smaller no-savings keep-original'],
    ['whyUnreadable', 'the original could not be read; it may be damaged', 'source-unreadable source-invalid video-inspection-failed source-damaged source-cut-off source-timing-unsupported invalid-h264'],
    ['whyExtraTrack', 'it has sound or another track that converting would leave out; the original stays as it is', 'extra-track'],
    ['whyProtected', 'protected in Footage; left as it is', 'protected'],
    ['whyProtectionUnread', 'the server could not read which recordings are protected, so the original stays as it is', 'protection-unreadable'],
    ['whyNotVideo', 'not a kind of video the Encoder converts', 'unsupported-codec unsupported-container'],
    ['whyMissing', 'the original is no longer there', 'source-missing enoent'],
    ['whyChanged', 'the original changed meanwhile', 'source-changed'],
    ['whySafety', 'a safety check stopped it', 'unsafe-owned-path unsafe-destination-path source-outside-root'],
    ['whyFull', 'not enough free space', 'insufficient-staging-space insufficient-replacement-space enospc edquot'],
    ['whySave', 'the new file could not be saved', 'destination-write-failed replacement-failed staging-failed atomic-promotion-unsupported replacement-space-unavailable transaction-state-persist-failed checksum-record-failed'],
    ['whyExists', 'another file has its name already', 'destination-collision replacement-collision partial-collision'],
    ['whyCleanup', 'temporary files are still to be removed', 'cleanup-pending completed-cleanup-pending converted-cleanup-pending owned-cleanup-failed'],
    ['whyRecovery', 'stopped while a file was being saved; resume the job', 'recovery-required manual-intervention recovery-failed rollback-failed replacement-record-stale'],
    ['whyBackupUnproven', 'the original of a clip can\'t be read back or has changed; it is kept as BACKUP-… beside the converted clip', 'backup-unproven'],
    ['whyStopped', 'stopped before it was done', 'cancelled interrupted node-withdrawn'],
    ['whyShare', 'the share did not answer', 'enotconn enetdown ehostunreach econnreset etimedout eio ehostdown estale eagain econnaborted enetunreach'],
    ['whyReadOnly', 'its folder is read-only', 'source-read-only erofs'],
    ['whyMemory', 'the server ran out of memory', 'out-of-memory'],
    ['whyKilled', 'something outside the app stopped the encode', 'encoder-killed'],
    ['whyStarting', 'the Encoder is starting or stopping; try again in a moment', 'converter-starting service-shutdown auto-unavailable devices-unavailable benchmark-unavailable'],
    ['whyUnreachable', 'the folder can\'t be reached right now; is the share connected?', 'source-unavailable path-unavailable'],
    ['whyDenied', 'this server has no permission to use the folder', 'eacces eperm'],
    ['whyNotAllowed', 'the folder is outside the vehicle shares and output folders', 'path-not-allowed'],
    ['whyOverlap', 'the output folder can\'t be inside the footage folder, or the other way round', 'path-overlap'],
    ['whyBadSetting', 'one of the settings can\'t be used; reload the page and set it again', 'invalid-path invalid-bitrate invalid-codec invalid-profile invalid-quality invalid-lanes invalid-concurrency invalid-verify-mode invalid-network-mode invalid-output-mode invalid-group-selection invalid-group-order invalid-keep-larger invalid-keep-off-target invalid-auto-settings invalid-auto-window auto-config-required'],
    ['whyJobGone', 'the job is gone or its state has changed; reload the page', 'job-not-found job-not-paused job-not-active job-not-completed job-not-retryable no-failed-items'],
    ['whyJobActive', 'another conversion is running; finish or cancel it first', 'job-active'],
    ['whyNetwork', 'the server can\'t be reached', 'network-error timeout'],
    ['whyOther', 'something went wrong; the server log has more', 'operation-failed auto-check-failed worker-panicked producer-panicked benchmark-failed discovery-failed invalid-transaction-input invalid-request']
];

/** The words for a converter code, or null when it has none. */
export const codeWords = (code) => {
    const c = String(code || '').toLowerCase().replace(/_/g, '-');
    return CODE_WORDS.find(([, , codes]) => c && codes.split(' ').includes(c))?.[1] ?? null;
};

const RESULT = { 'already-in-destination': 'already at the destination', 'already-converted': 'already converted', 'system-folder': 'in a system folder (a NAS recycle bin, for example)', 'asset-retained': 'left as it is', 'no-savings': 'converting it would not make it smaller', 'source-cut-off': 'the original is cut off and will not play; left as it is', 'source-damaged': 'the original is damaged inside; left as it is', 'source-timing-unsupported': 'the original has a frame timing the Encoder cannot carry over; left as it is', 'extra-track': 'it has sound or another track that converting would leave out; left as it is', 'protected': 'protected in Footage; left as it is' };

/** A clip's result code (why it was skipped or failed) in plain words. */
export const resultText = (code) => (Object.hasOwn(RESULT, code) ? RESULT[code] : codeWords(code) || String(code || '').replace(/[_-]+/g, ' '));

/** The code of a check or a button that did not work, as a sentence (words the server sent stay). */
export const errorWords = (code) => {
    if (/\s/.test(String(code || ''))) return String(code);
    const words = codeWords(code) || (code ? `something went wrong (${resultText(code).toLowerCase()}); the server log has more` : 'something went wrong; the server log has more');
    return `${words[0].toUpperCase()}${words.slice(1)}${/[.?!]$/.test(words) ? '' : '.'}`;
};

/**
 * The plain words for a failed clip, or null when its failure carries no
 * detail (but for out-of-memory, encoder-killed and source-read-only, which need none). `detail` is the check's own words (empty for a reason not known).
 * @returns {{ plain: string, detail: string } | null}
 */
export function clipFailureWhy(failure) {
    const detail = typeof failure?.detail === 'string' ? failure.detail.trim() : '';
    if (!detail) return Object.hasOwn(NO_DETAIL, failure?.code) ? { plain: NO_DETAIL[failure.code], detail: '' } : null;
    const table = TABLES[failure?.code] || UNSAFE_OWNED_PATH;
    const [pattern, plain] = table.find(([p]) => p.test(detail));
    return { plain, detail: pattern === NOT_KNOWN[0] ? '' : detail };
}
