use super::*;

pub(crate) fn journal(uid: &str, assignment: Vec<Vec<&str>>) -> Journal {
    Journal {
        schema: SCHEMA,
        rstest_version: "test".into(),
        run_uid: uid.into(),
        created_epoch: 0,
        workers: assignment.len(),
        dist: "load".into(),
        shuffle_seed: None,
        args: vec!["tests/".into()],
        collection_hash: Some("abc".into()),
        collection_size: assignment.iter().map(|w| w.len() as u64).sum(),
        assignment: assignment
            .into_iter()
            .map(|w| w.into_iter().map(String::from).collect())
            .collect(),
        timeline: None,
        shard: None,
    }
}

/// Serializes every test that mutates the process-global `RSTEST_CACHE`, so
/// two `with_cache_dir` closures never clobber each other's env/dir.
pub(crate) fn with_cache_dir<T>(f: impl FnOnce(&Path) -> T) -> T {
    // Held for the whole closure: RSTEST_CACHE is process-global, so these
    // tests must not overlap with any other env-touching test.
    let held = crate::test_env::lock();
    let base = std::env::temp_dir().join(format!(
        "rstest-replay-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let out = {
        let _cache = crate::test_env::set_var(&held, "RSTEST_CACHE", &base);
        f(&base)
    };
    let _ = std::fs::remove_dir_all(&base);
    out
}

#[test]
fn write_then_load_roundtrips_by_uid_and_latest() {
    with_cache_dir(|_| {
        let j = journal("run1", vec![vec!["a::t1", "a::t3"], vec!["a::t2"]]);
        write(&j);
        // By uid.
        assert_eq!(load(Some("run1"), None).unwrap(), j);
        // Via latest pointer.
        assert_eq!(load(None, None).unwrap(), j);
    });
}

#[test]
fn load_missing_is_a_helpful_error() {
    with_cache_dir(|_| {
        let err = load(Some("nope"), None).unwrap_err().to_string();
        assert!(err.contains("no replay journal at"), "{err}");
        assert!(err.contains("--journal"), "hint at the CI path: {err}");
    });
}

#[test]
fn schema_mismatch_is_rejected() {
    with_cache_dir(|dir| {
        let mut j = journal("bad", vec![vec!["a::t"]]);
        j.schema = 999;
        let path = dir.join(DIR).join("bad.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_vec(&j).unwrap()).unwrap();
        let err = load(Some("bad"), None).unwrap_err().to_string();
        assert!(err.contains("schema 999"), "{err}");
    });
}

#[test]
fn empty_assignment_is_not_written() {
    with_cache_dir(|dir| {
        write(&journal("empty", vec![vec![], vec![]]));
        assert!(!dir.join(DIR).join("empty.json").exists());
    });
}

#[test]
fn explicit_journal_path_wins_over_run_id() {
    with_cache_dir(|dir| {
        let j = journal("artifact", vec![vec!["x::t"], vec![]]);
        let p = dir.join("downloaded.json");
        std::fs::write(&p, serde_json::to_vec(&j).unwrap()).unwrap();
        assert_eq!(load(Some("ignored"), Some(&p)).unwrap(), j);
    });
}

#[test]
fn prune_keeps_newest_and_latest() {
    with_cache_dir(|dir| {
        let rdir = dir.join(DIR);
        for i in 0..(KEEP + 5) {
            // Distinct uids; write() refreshes latest and prunes each time.
            write(&journal(&format!("r{i:02}"), vec![vec!["a::t"]]));
        }
        let jsons: Vec<String> = std::fs::read_dir(&rdir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".json"))
            .collect();
        // KEEP per-uid files + latest.json.
        assert!(
            jsons.contains(&LATEST.to_string()),
            "latest kept: {jsons:?}"
        );
        let per_uid = jsons.iter().filter(|n| *n != LATEST).count();
        assert_eq!(per_uid, KEEP, "pruned to KEEP: {jsons:?}");
    });
}

// Unix path spellings (`/definitely/...` is not absolute on Windows).
#[cfg(unix)]
#[test]
fn portable_args_relativizes_paths_under_cwd() {
    let base = std::env::temp_dir().join(format!(
        "rstest-replay-args-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    let tests = base.join("tests");
    std::fs::create_dir_all(&tests).unwrap();
    let t = tests.display().to_string();
    let b = base.display().to_string();
    let got = portable_args(
        vec![
            t.clone(),
            format!("{t}/test_x.py::test_y"),
            format!("--rootdir={b}"),
            b.clone(),
            "-k".into(),
            "slow".into(),
            "/definitely/not/under/cwd".into(),
            "rel/path".into(),
        ],
        &base,
    );
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(
        got,
        vec![
            "tests",
            "tests/test_x.py::test_y",
            "--rootdir=.",
            ".",
            "-k",
            "slow",
            "/definitely/not/under/cwd",
            "rel/path",
        ]
    );
}

#[test]
fn load_rejects_worker_list_mismatch() {
    with_cache_dir(|dir| {
        let mut j = journal("mismatch", vec![vec!["a::t1"], vec!["a::t2"]]);
        j.workers = 3;
        let p = dir.join("m.json");
        std::fs::write(&p, serde_json::to_vec(&j).unwrap()).unwrap();
        let err = format!("{:#}", load(None, Some(&p)).unwrap_err());
        assert!(err.contains("3 worker(s) but 2"), "{err}");

        j.workers = 1;
        j.assignment.truncate(1);
        std::fs::write(&p, serde_json::to_vec(&j).unwrap()).unwrap();
        let err = format!("{:#}", load(None, Some(&p)).unwrap_err());
        assert!(err.contains("-n >= 2"), "{err}");
    });
}

#[test]
fn opt_out_value_parsing() {
    for on in ["", "0", "false", "FALSE", " 0 "] {
        assert!(opt_out_off(on), "{on:?} keeps journaling on");
    }
    for off in ["1", "true", "yes"] {
        assert!(!opt_out_off(off), "{off:?} turns journaling off");
    }
}

#[test]
fn record_stamps_schema_version_and_time() {
    let before = crate::time::now_epoch_secs();
    let j = Journal::record(
        "uid".into(),
        2,
        "loadfile".into(),
        Some(7),
        vec!["tests".into(), "-k".into(), "slow".into()],
        Some("h".into()),
        3,
        vec![vec!["a::t".into()], vec!["b::t".into(), "c::t".into()]],
    );
    assert_eq!(j.schema, SCHEMA);
    assert_eq!(j.rstest_version, env!("CARGO_PKG_VERSION"));
    assert!(j.created_epoch >= before);
    assert_eq!(
        (
            j.run_uid.as_str(),
            j.workers,
            j.dist.as_str(),
            j.shuffle_seed
        ),
        ("uid", 2, "loadfile", Some(7))
    );
    assert_eq!(j.args, ["tests", "-k", "slow"]);
    let p = j.pinned();
    assert_eq!(p.assignment, j.assignment);
    assert_eq!(
        (p.collection_hash.as_deref(), p.collection_size),
        (Some("h"), 3)
    );
}

#[test]
fn journaling_honors_the_opt_out_env() {
    let held = crate::test_env::lock();
    {
        let _v = crate::test_env::remove_var(&held, "RSTEST_NO_REPLAY_JOURNAL");
        assert!(journaling_enabled());
    }
    {
        let _v = crate::test_env::set_var(&held, "RSTEST_NO_REPLAY_JOURNAL", "1");
        assert!(!journaling_enabled());
    }
    let _v = crate::test_env::set_var(&held, "RSTEST_NO_REPLAY_JOURNAL", "false");
    assert!(journaling_enabled());
}

#[test]
fn load_reports_unparseable_journal() {
    with_cache_dir(|dir| {
        let p = dir.join("junk.json");
        std::fs::write(&p, b"{not json").unwrap();
        let err = load(None, Some(&p)).unwrap_err().to_string();
        assert_eq!(err, format!("parsing {} as a replay journal", p.display()));
    });
}

#[cfg(unix)]
#[test]
fn canonical_lenient_keeps_the_missing_tail() {
    let tmp = std::env::temp_dir();
    let canon = std::fs::canonicalize(&tmp).unwrap();
    assert_eq!(canonical_lenient(&tmp), canon);
    assert_eq!(
        canonical_lenient(&tmp.join("no-such-dir-xyz/f.py")),
        canon.join("no-such-dir-xyz/f.py")
    );
    // A path under cwd that does not exist yet still relativizes.
    assert_eq!(
        relativize(&format!("{}/new/t.py::x", tmp.display()), &canon),
        "new/t.py::x"
    );
}

#[test]
fn sanitize_blocks_traversal_and_exotic_chars() {
    assert_eq!(sanitize("a1b2._-"), "a1b2._-");
    // Slashes/backslashes become underscores, so the result is always a
    // single path component (no traversal); embedded dots are harmless once
    // no separators remain.
    assert_eq!(sanitize("../../etc/passwd"), ".._.._etc_passwd");
    assert_eq!(sanitize(".."), "_");
    assert_eq!(sanitize("."), "_");
    assert_eq!(sanitize("a/b\\c"), "a_b_c");
}

#[test]
fn recent_orders_reads_per_uid_journals_only() {
    with_cache_dir(|dir| {
        assert!(recent_orders().is_empty(), "no replay dir yet");
        let a = journal("a", vec![vec!["t::1"], vec!["t::2"]]);
        let b = journal("b", vec![vec!["t::3"], vec![]]);
        write(&a);
        write(&b);
        let rdir = dir.join(DIR);
        // latest.json under a uid of its own must not add an entry.
        std::fs::write(
            rdir.join(LATEST),
            serde_json::to_vec(&journal("only-latest", vec![vec!["t::9"]])).unwrap(),
        )
        .unwrap();
        std::fs::write(rdir.join("junk.json"), b"{not json").unwrap();
        let got = recent_orders();
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got["a"], a.assignment);
        assert_eq!(got["b"], b.assignment);
    });
}

#[test]
fn write_swallows_an_unwritable_cache() {
    let held = crate::test_env::lock();
    let base = std::env::temp_dir().join(format!(
        "rstest-replay-ro-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    // The cache "dir" is a regular file, so nothing under it can be created.
    let blocker = base.join("cache");
    std::fs::write(&blocker, b"").unwrap();
    {
        let _cache = crate::test_env::set_var(&held, "RSTEST_CACHE", &blocker);
        write(&journal("x", vec![vec!["a::t"], vec![]]));
        assert!(load(None, None).is_err());
    }
    assert_eq!(std::fs::read(&blocker).unwrap(), b"");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn prune_ignores_a_missing_dir() {
    prune(&std::env::temp_dir().join("rstest-replay-no-such-dir-xyz"));
}

#[test]
fn canonical_lenient_returns_an_unresolvable_path_as_is() {
    // No ancestor of a missing relative path canonicalizes (not even "").
    let p = Path::new("no-such-dir-xyz/f.py");
    assert_eq!(canonical_lenient(p), p);
}

#[test]
fn a_journals_shard_must_be_plain_k_of_n() {
    let mut j = journal("u", vec![vec!["a"], vec!["b"]]);
    j.shard = Some("2/10".into());
    assert!(validate(&j).is_ok());
    // Printed before replaying: no spelling that carries control characters.
    for bad in ["x", "\r1/2", "1/2\n"] {
        j.shard = Some(bad.into());
        assert!(validate(&j).is_err(), "{bad:?}");
    }
}
