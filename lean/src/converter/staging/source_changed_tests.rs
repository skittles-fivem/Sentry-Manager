//! A clip whose original is not provably the version it was converted from
//! ends SOURCE_CHANGED and keeps the original. Each such refusal names the
//! check and what did not match (observed != recorded), and a metadata-only
//! change (ctime) while the original is first read is read once more and
//! taken only when the bytes are proven the same.

use super::tests::setup;
use super::*;
use std::os::unix::fs::PermissionsExt;

fn detail(e: &TxError) -> &str {
    assert_eq!(e.code, "SOURCE_CHANGED", "{e:?}");
    e.detail.as_deref().unwrap_or("")
}

fn base_name(env: &super::tests::Env) -> String {
    Path::new(&env.source).file_name().unwrap().to_string_lossy().into_owned()
}

fn with_hook<T>(hook: impl FnMut(&Path) + 'static, f: impl FnOnce() -> T) -> T {
    INSPECT_HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    let r = f();
    INSPECT_HOOK.with(|h| *h.borrow_mut() = None);
    r
}

#[test]
fn a_second_link_left_by_an_earlier_replace_is_named() {
    let env = setup("sc-backup-link");
    let rec = env.recorder();
    let backup = env.footage.join(format!("BACKUP-{}", base_name(&env)));
    fs::hard_link(&env.source, &backup).unwrap();
    let e = env.tx.prepare_replacement(&env.op(&rec)).unwrap_err();
    let d = detail(&e);
    assert!(d.starts_with("source-identity: nlink 2 != 1 (also named \"BACKUP-2026-10-20_07-40-00-front.mp4\" (the Encoder's backup name for the original"), "{d}");
    assert_eq!(fs::read(&env.source).unwrap(), env.original, "the original is kept");
}

#[test]
fn a_second_link_elsewhere_says_it_is_not_in_the_folder() {
    let env = setup("sc-other-link");
    let rec = env.recorder();
    fs::hard_link(&env.source, env.root.join("elsewhere.mp4")).unwrap();
    let e = env.tx.prepare_replacement(&env.op(&rec)).unwrap_err();
    assert!(detail(&e).starts_with("source-identity: nlink 2 != 1 (no other name for it in its folder"), "{e:?}");
}

#[test]
fn a_replaced_resized_or_missing_original_says_which() {
    let env = setup("sc-replaced");
    let rec = env.recorder();
    let ino = env.expected.inode.clone();
    // (the same bytes in another file renamed over it: it cannot reuse the inode)
    let other = env.root.join("same-bytes.mp4");
    fs::write(&other, &env.original).unwrap();
    fs::rename(&other, &env.source).unwrap();
    let now = fs::symlink_metadata(&env.source).unwrap().ino();
    let e = env.tx.prepare_replacement(&env.op(&rec)).unwrap_err();
    assert_eq!(detail(&e), format!("source-identity: ino {now} != {ino}"));

    let env = setup("sc-resized");
    let rec = env.recorder();
    fs::OpenOptions::new().append(true).open(&env.source).unwrap().write_all_at(b"x", env.original.len() as u64).unwrap();
    let e = env.tx.prepare_replacement(&env.op(&rec)).unwrap_err();
    assert_eq!(detail(&e), format!("source-identity: size {} != {}", env.original.len() + 1, env.original.len()));

    // (a missing original is refused by the root check first; the identity check says why too)
    let env = setup("sc-missing");
    fs::remove_file(&env.source).unwrap();
    let e = env.tx.assert_source_identity(&env.source, &env.expected).unwrap_err();
    assert_eq!(detail(&e), "source-identity: lstat ENOENT (no file at its name now: moved or deleted)");
}

#[test]
fn an_original_rewritten_before_the_swap_says_its_bytes_differ() {
    let env = setup("sc-rewritten");
    let rec = env.recorder();
    let prepared = env.tx.prepare_replacement(&env.op(&rec)).unwrap();
    let mut rewritten = env.original.clone();
    rewritten[99] ^= 1;
    fs::OpenOptions::new().write(true).open(&env.source).unwrap().write_all_at(&rewritten, 0).unwrap();
    let e = env.tx.swap_replacement(&Op { prepared: Some(&prepared), persist: Some(&rec), ..Default::default() }).unwrap_err();
    assert!(detail(&e).starts_with("link-backup: full hash: sha256 differs from record"), "{e:?}");
    assert_eq!(fs::read(&env.source).unwrap(), rewritten);
}

#[test]
fn without_hard_links_the_move_aside_keeps_its_reason() {
    let env = setup("sc-nolinks");
    let tag = env.root.to_string_lossy().into_owned();
    let rec = env.recorder();
    let prepared = env.tx.prepare_replacement(&env.op(&rec)).unwrap();
    let mut rewritten = env.original.clone();
    rewritten[7] ^= 1;
    fs::OpenOptions::new().write(true).open(&env.source).unwrap().write_all_at(&rewritten, 0).unwrap();
    let t2 = tag.clone();
    let _serial = super::super::owned::TEST_HOOK_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    *super::super::owned::TEST_HOOK.write().unwrap() = Some(std::sync::Arc::new(move |event: &str, from: &Path, _to: &Path| {
        if event == "link-before" && from.to_string_lossy().starts_with(&t2) {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "no links"));
        }
        Ok(())
    }));
    let r = env.tx.swap_replacement(&Op { prepared: Some(&prepared), persist: Some(&rec), ..Default::default() });
    *super::super::owned::TEST_HOOK.write().unwrap() = None;
    let e = r.unwrap_err();
    assert!(detail(&e).starts_with("move-original-aside: promote-no-replace: "), "{e:?}");
    assert!(detail(&e).contains("sha256 differs from record"), "{e:?}");
    assert_eq!(fs::read(&env.source).unwrap(), rewritten, "the original stays at its name");
}

#[test]
fn a_metadata_change_while_first_read_is_read_again_and_taken_when_the_same() {
    let env = setup("sc-ctime-once");
    let src = env.source.clone();
    let mut n = 0;
    let a = with_hook(
        move |p| {
            n += 1;
            if n == 1 && p == Path::new(&src) {
                // a permission change on the NAS while the clip is hashed: ctime only
                fs::set_permissions(&src, fs::Permissions::from_mode(0o640)).unwrap();
            }
        },
        || env.tx.capture_source(&env.source, None),
    )
    .unwrap();
    assert_eq!(a, env.expected, "the same version: bytes, size, device, inode");
}

#[test]
fn a_metadata_change_during_both_reads_is_refused_and_says_so() {
    let env = setup("sc-ctime-twice");
    let src = env.source.clone();
    let mut mode = 0o600;
    let e = with_hook(
        move |_| {
            mode ^= 0o040;
            fs::set_permissions(&src, fs::Permissions::from_mode(mode)).unwrap();
        },
        || env.tx.capture_source(&env.source, None),
    )
    .unwrap_err();
    let d = detail(&e);
    assert!(d.starts_with("capture-source: ctime_ns changed while hashed "), "{d}");
    assert!(d.contains("(dev, ino, size and mtime unchanged); read again: ctime_ns changed while hashed"), "{d}");
    assert!(d.ends_with("contents the same both times"), "{d}");
}

#[test]
fn bytes_rewritten_with_the_old_mtime_put_back_are_refused() {
    // a write that puts the old mtime back leaves only ctime changed: the
    // second read finds other bytes, so the first read's hash is not taken
    let env = setup("sc-ctime-bytes");
    let src = env.source.clone();
    let mut n = 0;
    let e = with_hook(
        move |_| {
            n += 1;
            if n == 1 {
                let old = fs::metadata(&src).unwrap().modified().unwrap();
                let f = fs::OpenOptions::new().write(true).open(&src).unwrap();
                f.write_all_at(b"Z", 10).unwrap();
                f.set_modified(old).unwrap();
            }
        },
        || env.tx.capture_source(&env.source, None),
    )
    .unwrap_err();
    let d = detail(&e);
    assert!(d.starts_with("capture-source: ctime_ns changed while hashed ") && d.ends_with("read again: its bytes differ (sha256)"), "{d}");
}

#[test]
fn a_write_while_first_read_says_what_changed() {
    let env = setup("sc-mtime");
    let src = env.source.clone();
    let e = with_hook(
        move |_| {
            let f = fs::OpenOptions::new().write(true).open(&src).unwrap();
            f.write_all_at(b"Z", 10).unwrap();
            f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3)).unwrap();
        },
        || env.tx.capture_source(&env.source, None),
    )
    .unwrap_err();
    assert!(detail(&e).starts_with("capture-source: mtime_ns changed while hashed "), "{e:?}");
}

#[test]
fn other_codes_from_inspect_stay_strict_and_without_detail() {
    // (recovery's backup read: a ctime change while it is read is still refused)
    let env = setup("sc-recover-strict");
    let src = env.source.clone();
    let e = with_hook(
        move |_| fs::set_permissions(&src, fs::Permissions::from_mode(0o640)).unwrap(),
        || env.tx.inspect_exact_file(&env.source, None, "REPLACEMENT_FAILED"),
    )
    .err()
    .unwrap();
    assert_eq!((e.code.as_str(), e.detail.as_deref()), ("REPLACEMENT_FAILED", None));
}

fn settled(env: &super::tests::Env) {
    // (as a clip on a share is: last written long ago)
    let t = std::ffi::CString::new(env.source.as_str()).unwrap();
    let old = libc::timespec { tv_sec: 1_700_000_000, tv_nsec: 123_456_700 };
    assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, t.as_ptr(), [old, old].as_ptr(), 0) }, 0);
}

/// How often the original was read in full while `f` ran.
fn reads_of<T>(env: &super::tests::Env, f: impl FnOnce() -> T) -> (usize, T) {
    let _serial = super::super::owned::TEST_HOOK_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (n2, src) = (n.clone(), env.source.clone());
    *super::super::owned::HASHED.write().unwrap() = Some(std::sync::Arc::new(move |ino| {
        if fs::metadata(&src).is_ok_and(|m| m.ino() == ino) {
            n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    let r = f();
    *super::super::owned::HASHED.write().unwrap() = None;
    (n.load(std::sync::atomic::Ordering::SeqCst), r)
}

#[test]
fn an_original_read_just_before_the_slot_is_not_read_in_it_while_it_is_untouched() {
    let now = std::time::Duration::ZERO;
    for proof in ["none", "holds", "old", "touched"] {
        let env = setup(&format!("sc-proven-{proof}"));
        settled(&env);
        let rec = env.recorder();
        let prepared = env.tx.prepare_replacement(&env.op(&rec)).unwrap();
        assert!(env.tx.prove_source(&prepared, None).is_none(), "its times changed a moment ago: they prove nothing yet");
        let mut p = env.tx.prove_settled(&prepared, None, now).unwrap();
        match proof {
            "old" => p.at = std::time::Instant::now().checked_sub(PROOF_LASTS).unwrap(),
            // (its permissions alone: read again in the slot, and found the same)
            "touched" => fs::set_permissions(&env.source, fs::Permissions::from_mode(0o640)).unwrap(),
            _ => {}
        }
        let given = (proof != "none").then_some(&p);
        let (reads, r) = reads_of(&env, || env.tx.swap_replacement(&Op { prepared: Some(&prepared), persist: Some(&rec), proven_source: given, ..Default::default() }));
        let saved = r.unwrap();
        assert!(saved.cleanup_pending.is_empty() && !saved.owned_paths.contains_key("replacementBackup"));
        assert_eq!(reads, usize::from(proof != "holds"), "{proof}");
        assert_ne!(fs::read(&env.source).unwrap(), env.original, "{proof}: replaced");
        assert!(!Path::new(&prepared.backup).exists());
    }
}

#[test]
fn whatever_is_done_to_an_original_after_it_was_read_is_seen_in_the_slot() {
    let now = std::time::Duration::ZERO;
    let mut rewritten = vec![];
    for how in ["written", "written and its time set back", "another file with its bytes", "a second name"] {
        let env = setup(&format!("sc-after-{}", how.len()));
        settled(&env);
        let rec = env.recorder();
        let prepared = env.tx.prepare_replacement(&env.op(&rec)).unwrap();
        let p = env.tx.prove_settled(&prepared, None, now).unwrap();
        assert!(p.holds(&env.source));
        let mut kept = env.original.clone();
        // (as another program would: a moment later)
        std::thread::sleep(std::time::Duration::from_millis(15));
        match how {
            "another file with its bytes" => {
                let other = env.root.join("same.mp4");
                fs::write(&other, &env.original).unwrap();
                fs::rename(&other, &env.source).unwrap();
            }
            "a second name" => fs::hard_link(&env.source, env.root.join("other-name.mp4")).unwrap(),
            _ => {
                kept[50] ^= 1;
                fs::OpenOptions::new().write(true).open(&env.source).unwrap().write_all_at(&kept, 0).unwrap();
                if how != "written" {
                    settled(&env);
                }
            }
        }
        assert!(!p.holds(&env.source), "{how}");
        let e = env.tx.swap_replacement(&Op { prepared: Some(&prepared), persist: Some(&rec), proven_source: Some(&p), ..Default::default() }).unwrap_err();
        assert_eq!(e.code, "SOURCE_CHANGED", "{how}: {e:?}");
        assert_eq!(fs::read(&env.source).unwrap(), kept, "{how}: what is there stays");
        assert!(!Path::new(&prepared.backup).exists());
        rewritten.push(how);
        // and it is not taken for proven again
        assert!(env.tx.prove_settled(&prepared, None, now).is_none(), "{how}");
    }
    assert_eq!(rewritten.len(), 4);
}
