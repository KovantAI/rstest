use super::*;

fn key(env_fp: &str) -> Key {
    Key {
        python: "/py".into(),
        rstest: "0.11.1".into(),
        env_fp: env_fp.into(),
        rootdir: "/proj".into(),
    }
}

#[test]
fn refused_off_unix_under_outer_coverage_and_when_the_manifest_says_so() {
    assert!(refusal(false, false, false, None)
        .unwrap()
        .contains("needs fork (Unix)"));
    assert!(refusal(true, true, false, None)
        .unwrap()
        .contains("outer pytest-cov"));
    // Command-line coverage is measured by the zygote: no refusal.
    assert_eq!(refusal(true, false, true, None), None);
    let m = Manifest {
        refused: Some("--cov is set only in addopts".into()),
        ..Manifest::default()
    };
    assert!(refusal(true, false, false, Some(&m))
        .unwrap()
        .contains("only in addopts"));
    // Moving `--cov` to the command line lifts it.
    assert_eq!(refusal(true, false, true, Some(&m)), None);
    assert_eq!(
        refusal(true, false, false, Some(&Manifest::default())),
        None
    );
    assert_eq!(refusal(true, false, false, None), None);
}

#[test]
fn command_line_coverage_is_measured_by_the_zygote() {
    let a = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let c = WarmCoverage::of(&a(&[
        "--cov=pkg",
        "--cov-branch",
        "--cov-config",
        "cfg.ini",
        "-q",
        "tests",
    ]))
    .unwrap();
    assert_eq!(
        c.args,
        a(&["--cov=pkg", "--cov-config", "cfg.ini", "--cov-branch"])
    );
    assert!(c.data.ends_with("warm.coverage"));
    assert!(WarmCoverage::of(&a(&["--cov"])).is_some());
    assert_eq!(WarmCoverage::of(&a(&["--cov=pkg", "--no-cov"])), None);
    assert_eq!(WarmCoverage::of(&a(&["tests"])), None);
}

#[test]
fn record_merges_in_first_seen_order() {
    let mut r = Record::default();
    let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    r.merge(v(&["a", "b"]), v(&["/p1"]), false);
    r.merge(v(&["b", "c", "a"]), v(&["/p2"]), true);
    assert_eq!(r.imported, v(&["a", "b", "c"]));
    assert_eq!(r.sys_path, v(&["/p1"]));
    assert!(r.coverage);
}

/// A fresh per-test temp dir, removed on drop.
struct TmpDir(PathBuf);
impl TmpDir {
    fn new() -> Self {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("rstest-warm-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_in(dir: &Path, prior: Option<Manifest>, key: Key) -> WarmRun {
    let usable = prior.as_ref().is_some_and(|m| m.key == key);
    WarmRun {
        env: WorkerWarm {
            manifest: None,
            result: dir.join("result.json"),
            coverage: None,
        },
        key,
        path: dir.join("manifest.json"),
        prior: prior.filter(|_| usable),
    }
}

#[test]
fn a_stale_key_drops_the_old_manifest() {
    let dir = TmpDir::new();
    let old = Manifest {
        key: key("old"),
        modules: vec!["stale".into()],
        deny: BTreeMap::from([("x".into(), "why".into())]),
        ..Manifest::default()
    };
    let run = run_in(dir.path(), Some(old), key("new"));
    assert!(run.prior.is_none());
    let (mut sink, _cap) = Sink::captured();
    finish(run, Record::default(), &mut sink);
    let m = load(&dir.path().join("manifest.json")).unwrap();
    assert_eq!(m.key, key("new"));
    assert!(m.modules.is_empty() && m.deny.is_empty());
}

#[test]
fn finish_merges_denies_and_notes_only_new_ones() {
    let dir = TmpDir::new();
    let prior = Manifest {
        key: key("k"),
        modules: vec!["old".into()],
        deny: BTreeMap::from([("known".into(), "opens a socket at import".into())]),
        ..Manifest::default()
    };
    std::fs::write(
            dir.path().join("result.json"),
            r#"{"imported": 7, "seconds": 0.5, "hazard": "envapp: reads PYTEST_XDIST_WORKER at import",
                "error": null, "denied": {"envapp": "reads PYTEST_XDIST_WORKER at import",
                "known": "opens a socket at import", "models": "import error (AppRegistryNotReady: x)"}}"#,
        )
        .unwrap();
    let run = run_in(dir.path(), Some(prior), key("k"));
    let (mut sink, cap) = Sink::captured();
    let mut record = Record::default();
    record.merge(vec!["new".into()], vec!["/p".into()], false);
    record.rewrite.insert("_hypothesis_globals".into());
    record.env.insert("DJANGO_SETTINGS_MODULE".into());
    let stats = finish(run, record, &mut sink).unwrap();
    assert_eq!(
        stats,
        crate::reporting::report::WarmStats {
            modules: 7,
            denied: 3,
            seconds: 0.5
        }
    );
    let err = cap.err();
    assert!(err.contains("envapp reads PYTEST_XDIST_WORKER at import"));
    assert!(!err.contains("known"));
    assert!(err.contains("1 module(s) failed to import"));
    assert!(err.contains("ran cold"));
    let m = load(&dir.path().join("manifest.json")).unwrap();
    // Merged, prior order first: a narrowed run never shrinks the manifest.
    assert_eq!(m.modules, vec!["old".to_string(), "new".to_string()]);
    assert!(m.rewrite.contains("_hypothesis_globals"));
    assert!(m.env.contains("DJANGO_SETTINGS_MODULE"));
    assert_eq!(m.deny.len(), 3);
    assert!(!dir.path().join("result.json").exists());
}

#[test]
fn a_run_no_worker_finished_resets_the_manifest() {
    // Corpus regression: a template that broke every session kept being
    // reused, since no worker lived to record a corrected manifest.
    let dir = TmpDir::new();
    let prior = Manifest {
        key: key("k"),
        modules: vec!["bad".into()],
        ..Manifest::default()
    };
    store(&dir.path().join("manifest.json"), &prior);
    let mut run = run_in(dir.path(), Some(prior), key("k"));
    run.env.manifest = Some(dir.path().join("manifest.json"));
    let (mut sink, cap) = Sink::captured();
    assert_eq!(finish(run, Record::default(), &mut sink), None);
    assert!(!dir.path().join("manifest.json").exists());
    assert!(cap.err().contains("reset"));
}

#[test]
fn an_unchanged_manifest_is_not_rewritten() {
    // `--watch` re-stats the manifest to tell when its template server is
    // stale: rewriting identical content every run would rebuild it every
    // cycle.
    let dir = TmpDir::new();
    let prior = Manifest {
        key: key("k"),
        modules: vec!["a".into(), "b".into()],
        ..Manifest::default()
    };
    let path = dir.path().join("manifest.json");
    store(&path, &prior);
    let before = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let mut record = Record::default();
    record.merge(vec!["b".into()], vec![], false); // a narrowed rerun
    let (mut sink, _cap) = Sink::captured();
    finish(run_in(dir.path(), Some(prior), key("k")), record, &mut sink);
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        before
    );
    assert_eq!(
        load(&path).unwrap().modules,
        vec!["a".to_string(), "b".to_string()]
    );
}

#[test]
fn coverage_in_the_workers_refuses_later_runs_only_from_addopts() {
    let dir = TmpDir::new();
    let mut record = Record::default();
    record.merge(vec!["a".into()], vec![], true);
    let (mut sink, _cap) = Sink::captured();
    finish(run_in(dir.path(), None, key("k")), record, &mut sink);
    let m = load(&dir.path().join("manifest.json")).unwrap();
    assert!(refusal(true, false, false, Some(&m)).is_some());

    // `--cov` on the command line: the zygote measured it, nothing latches.
    let dir = TmpDir::new();
    let mut record = Record::default();
    record.merge(vec!["a".into()], vec![], true);
    let mut run = run_in(dir.path(), None, key("k"));
    run.env.coverage = WarmCoverage::of(&["--cov".to_string()]);
    finish(run, record, &mut sink);
    let m = load(&dir.path().join("manifest.json")).unwrap();
    assert_eq!(m.refused, None);
}

#[test]
fn stamped_manifest_round_trips_and_an_unstamped_one_reads_as_none() {
    let dir = TmpDir::new();
    let path = dir.path().join("manifest.json");
    let m = Manifest {
        key: key("k"),
        modules: vec!["app".into()],
        ..Manifest::default()
    };
    store(&path, &m);
    assert_eq!(load(&path).as_ref(), Some(&m));
    // Flat beside the fields the zygote reads (python/.../warm.py).
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        (raw["schema"].clone(), raw["modules"][0].clone()),
        (1.into(), "app".into())
    );
    // The pre-schema shape: the bare manifest.
    std::fs::write(&path, serde_json::to_vec(&m).unwrap()).unwrap();
    assert_eq!(load(&path), None);
}
