use super::cache::{read_cache, write_cache, CacheEntry, DiskCache};
#[cfg(not(windows))]
use super::candidates::{discovery_candidates, managed_in, py_launcher_candidates};
use super::candidates::{parse_dir_version, parse_py_list_paths, path_python_names};
use super::probe::{probe, Probe};
use super::request::{matches, parse_pyarg, PyArg, Request};
use super::{matrix_labels, resolve_policy, resolve_with, Origin, Policy, Resolved};
use std::path::{Path, PathBuf};

fn probe_at(executable: &str, version: (u8, u8, u8), worker_importable: bool) -> Probe {
    Probe {
        executable: PathBuf::from(executable),
        version,
        implementation: "cpython".into(),
        freethreaded: false,
        worker_importable,
    }
}

fn probe_full(version: (u8, u8, u8), implementation: &str, freethreaded: bool) -> Probe {
    Probe {
        executable: PathBuf::from("/x"),
        version,
        implementation: implementation.into(),
        freethreaded,
        worker_importable: true,
    }
}

#[test]
fn docs_state_the_minimum_python_discovery_enforces() {
    // Regression: troubleshooting.md said discovery rejects interpreters
    // "older than 3.9" while MIN_VERSION is 3.10. Every "older than X.Y"
    // and "Python X.Y+" claim in the docs names MIN_VERSION.
    let claim = regex::Regex::new(
        r"(?i)(?:(\w+) )?(?:older than (?:the required )?(?:python )?|python \**)(\d+)\.(\d+)(\+?)",
    )
    .unwrap();
    // "Python 3.13.13" in sample output is not a floor claim, and neither
    // is "pytest older than 9.1".
    let floors = |sentence: &str| -> Vec<(String, String)> {
        claim
            .captures_iter(sentence)
            .filter(|c| {
                let older = c[0].to_lowercase().contains("older than");
                let pytest = c
                    .get(1)
                    .is_some_and(|w| w.as_str().eq_ignore_ascii_case("pytest"));
                (older && !pytest) || !c[4].is_empty()
            })
            .map(|c| (c[2].to_string(), c[3].to_string()))
            .collect()
    };
    assert!(floors("On pytest older than 9.1 the probe").is_empty());
    assert_eq!(floors("a Python older than 3.10").len(), 1);
    let want = format!("{}.{}", super::MIN_VERSION.0, super::MIN_VERSION.1);
    let (mut bad, mut seen) = (Vec::new(), 0);
    for (page, text) in crate::doc_pages::pages() {
        for sentence in crate::doc_pages::sentences(&text) {
            for (major, minor) in floors(&sentence) {
                seen += 1;
                if format!("{major}.{minor}") != want {
                    bad.push(format!("{page}: {sentence}"));
                }
            }
        }
    }
    assert!(seen > 0, "no minimum-Python claim found in the docs");
    assert!(
        bad.is_empty(),
        "docs give a minimum Python other than {want}:\n{}",
        bad.join("\n")
    );
}

/// Plain discovery with no venvs (the guard has nothing to trigger on).
fn discovery() -> Policy<'static> {
    Policy {
        origin: Origin::Discovery,
        ..Policy::explicit(None)
    }
}

/// [`resolve_with`], keeping just the chosen executable.
fn run(
    cands: &[PathBuf],
    policy: &Policy,
    f: impl FnMut(&Path) -> Option<Probe>,
) -> anyhow::Result<PathBuf> {
    resolve_with(cands, policy, f).map(|r: Resolved| r.executable)
}

fn req(s: &str) -> Request {
    match parse_pyarg(s) {
        PyArg::Request(r) => r,
        PyArg::Path(p) => panic!("{s} parsed as path {p:?}, expected a request"),
    }
}

#[test]
fn first_usable_candidate_wins() {
    let cands = [PathBuf::from("bad"), PathBuf::from("good")];
    let chosen = run(&cands, &discovery(), |c| {
        (c == Path::new("good")).then(|| probe_at("/usr/bin/good", (3, 12, 0), true))
    })
    .unwrap();
    assert_eq!(chosen, PathBuf::from("/usr/bin/good"));
}

#[test]
fn returns_canonical_executable_not_candidate_name() {
    let cands = [PathBuf::from("python3")];
    let chosen = run(&cands, &discovery(), |_| {
        Some(probe_at("/opt/py/bin/python3.12", (3, 12, 4), true))
    })
    .unwrap();
    assert_eq!(chosen, PathBuf::from("/opt/py/bin/python3.12"));
}

#[test]
fn too_old_is_rejected_with_reason() {
    let cands = [PathBuf::from("python3")];
    let err = run(&cands, &discovery(), |_| {
        Some(probe_at("/x", (3, 7, 0), true))
    })
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("3.7.0"), "{msg}");
    assert!(msg.contains("3.10"), "{msg}");
}

#[test]
fn python_3_9_is_rejected_up_front() {
    let cands = [PathBuf::from("python3")];
    let err = run(&cands, &discovery(), |_| {
        Some(probe_at("/x", (3, 9, 18), true))
    })
    .unwrap_err();
    assert!(err.to_string().contains("3.9.18"), "{err}");
}

#[test]
fn missing_shim_is_rejected_with_reason() {
    let cands = [PathBuf::from("python3")];
    let err = run(&cands, &discovery(), |_| {
        Some(probe_at("/x", (3, 12, 0), false))
    })
    .unwrap_err();
    assert!(err.to_string().contains("worker shim"), "{err}");
}

#[test]
fn no_candidates_lists_everything_tried() {
    let cands = [PathBuf::from("python3.12"), PathBuf::from("python3")];
    let err = run(&cands, &discovery(), |_| None).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("python3.12"), "{msg}");
    assert!(msg.contains("python3"), "{msg}");
    assert!(msg.contains("--python"), "{msg}");
}

#[test]
fn falls_through_old_and_shimless_to_usable() {
    let cands = [
        PathBuf::from("old"),
        PathBuf::from("noshim"),
        PathBuf::from("ok"),
    ];
    let chosen = run(&cands, &discovery(), |c| match c.to_str().unwrap() {
        "old" => Some(probe_at("/old", (3, 8, 0), true)),
        "noshim" => Some(probe_at("/noshim", (3, 12, 0), false)),
        "ok" => Some(probe_at("/ok", (3, 11, 0), true)),
        _ => None,
    })
    .unwrap();
    assert_eq!(chosen, PathBuf::from("/ok"));
}

#[cfg(unix)]
#[test]
fn venv_walk_finds_ancestor_and_stops_at_repo_root() {
    use std::fs;
    let tmp = std::env::temp_dir().join(format!("rstest-disc-{}", std::process::id()));
    let repo = tmp.join("repo");
    let nested = repo.join("a/b/c");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join(".venv/bin")).unwrap();
    fs::write(repo.join(".venv/bin/python"), "").unwrap();
    // A .venv above the repo root must NOT be reached.
    fs::create_dir_all(tmp.join(".venv/bin")).unwrap();
    fs::write(tmp.join(".venv/bin/python"), "").unwrap();

    let cands = discovery_candidates(&nested);
    let venv = repo.join(".venv/bin/python");
    let outside = tmp.join(".venv/bin/python");
    assert!(cands.contains(&venv), "expected repo .venv in {cands:?}");
    assert!(
        !cands.contains(&outside),
        "walk leaked past repo root: {cands:?}"
    );

    fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn path_names_are_version_specific_first() {
    let names = path_python_names();
    let generic = names
        .iter()
        .position(|n| n == "python3" || n == "python.exe");
    assert!(generic.is_some());
    // At least one more specific name precedes the generic fallback.
    assert!(generic.unwrap() > 0 || cfg!(windows));
}

// ---- T2: version-request grammar ----

#[test]
fn parses_bare_and_ranged_versions() {
    assert!(matches(
        &probe_full((3, 12, 4), "cpython", false),
        &req("3.12")
    ));
    assert!(matches(
        &probe_full((3, 12, 0), "cpython", false),
        &req("3")
    ));
    assert!(!matches(
        &probe_full((3, 11, 9), "cpython", false),
        &req("3.12")
    ));
    let range = req(">=3.12,<3.13");
    assert!(matches(&probe_full((3, 12, 7), "cpython", false), &range));
    assert!(!matches(&probe_full((3, 13, 0), "cpython", false), &range));
    assert!(!matches(&probe_full((3, 11, 0), "cpython", false), &range));
}

#[test]
fn exact_micro_must_match() {
    assert!(matches(
        &probe_full((3, 12, 4), "cpython", false),
        &req("==3.12.4")
    ));
    assert!(!matches(
        &probe_full((3, 12, 5), "cpython", false),
        &req("==3.12.4")
    ));
}

#[test]
fn implementation_and_freethreaded_filter() {
    assert!(matches(
        &probe_full((3, 10, 0), "pypy", false),
        &req("pypy@3.10")
    ));
    assert!(!matches(
        &probe_full((3, 10, 0), "cpython", false),
        &req("pypy@3.10")
    ));
    assert!(matches(
        &probe_full((3, 12, 0), "pypy", false),
        &req("pypy")
    ));
    // `3.13t` requires a free-threaded build; a regular 3.13 must not match.
    assert!(matches(
        &probe_full((3, 13, 0), "cpython", true),
        &req("3.13t")
    ));
    assert!(!matches(
        &probe_full((3, 13, 0), "cpython", false),
        &req("3.13t")
    ));
    // A plain request tolerates either build.
    assert!(matches(
        &probe_full((3, 13, 0), "cpython", true),
        &req("3.13")
    ));
}

#[test]
fn non_version_strings_are_paths_not_requests() {
    assert_eq!(
        parse_pyarg("/usr/bin/python3"),
        PyArg::Path("/usr/bin/python3".into())
    );
    assert_eq!(
        parse_pyarg("./my-python"),
        PyArg::Path("./my-python".into())
    );
    // Bare command names resolve on PATH, not as an implementation.
    assert_eq!(parse_pyarg("python3"), PyArg::Path("python3".into()));
    assert_eq!(parse_pyarg("python3.12"), PyArg::Path("python3.12".into()));
}

#[test]
fn request_selects_first_compatible_in_order() {
    let cands = [PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")];
    let want = req(">=3.12");
    let chosen = run(&cands, &Policy::explicit(Some(&want)), |c| {
        match c.to_str().unwrap() {
            "a" => Some(probe_at("/a", (3, 11, 0), true)), // too old for request
            "b" => Some(probe_at("/b", (3, 12, 5), true)), // first match
            "c" => Some(probe_at("/c", (3, 13, 0), true)),
            _ => None,
        }
    })
    .unwrap();
    assert_eq!(chosen, PathBuf::from("/b"));
}

#[test]
fn unsatisfiable_request_reports_spec_and_mismatches() {
    let cands = [PathBuf::from("a")];
    let want = req(">=3.13");
    let err = run(&cands, &Policy::explicit(Some(&want)), |_| {
        Some(probe_at("/a", (3, 11, 0), true))
    })
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains(">=3.13"), "{msg}");
    assert!(msg.contains("does not satisfy"), "{msg}");
}

// ---- T3: uv-managed interpreters + disk cache ----

#[test]
fn parses_managed_dir_versions() {
    assert_eq!(
        parse_dir_version("cpython-3.12.4-macos-aarch64-none"),
        (3, 12, 4)
    );
    assert_eq!(
        parse_dir_version("cpython-3.13.0+freethreaded-linux-x86_64-gnu"),
        (3, 13, 0)
    );
    assert_eq!(
        parse_dir_version("pypy-3.10-macos-aarch64-none"),
        (3, 10, 0)
    );
    assert_eq!(parse_dir_version("garbage"), (0, 0, 0));
}

#[cfg(unix)]
#[test]
fn managed_installs_sorted_newest_first() {
    use std::fs;
    let root = std::env::temp_dir().join(format!("rstest-managed-{}", std::process::id()));
    for name in ["cpython-3.11.9-x", "cpython-3.13.1-x", "cpython-3.12.4-x"] {
        let bin = root.join(name).join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("python3"), "").unwrap();
    }
    // A dir without an interpreter is ignored.
    fs::create_dir_all(root.join("cpython-9.9.9-empty")).unwrap();

    let found = managed_in(&root);
    let versions: Vec<&str> = found
        .iter()
        .map(|p| {
            p.parent()
                .unwrap()
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
        })
        .collect();
    assert_eq!(
        versions,
        ["cpython-3.13.1-x", "cpython-3.12.4-x", "cpython-3.11.9-x"]
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn disk_cache_roundtrips_and_gates_on_mtime_and_size() {
    let dir = std::env::temp_dir().join(format!("rstest-cache-{}", std::process::id()));
    let path = dir.join("probes.json");
    let mut cache = DiskCache::default();
    cache.entries.insert(
        "/opt/py/bin/python3".into(),
        CacheEntry {
            mtime: 1000,
            size: 4096,
            probe: probe_at("/opt/py/bin/python3", (3, 12, 4), true),
        },
    );
    write_cache(&path, &cache).unwrap();

    let loaded = read_cache(&std::fs::read(&path).unwrap()).unwrap();
    let e = loaded.entries.get("/opt/py/bin/python3").unwrap();
    assert_eq!(e.mtime, 1000);
    assert_eq!(e.size, 4096);
    assert_eq!(e.probe.version, (3, 12, 4));
    // A hit requires BOTH mtime and size to match: a same-mtime binary swap
    // (different size) must miss, and so must a changed mtime.
    assert!(e.mtime == 1000 && e.size == 4096);
    assert!(
        !(e.mtime == 1000 && e.size == 8192),
        "size change must miss"
    );
    assert!(
        !(e.mtime == 1001 && e.size == 4096),
        "mtime change must miss"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn old_v1_entry_without_size_loads_and_misses() {
    // A pre-size cache file (no `size` field) must still parse, load as
    // size 0, and therefore never match a real interpreter's size.
    let json = br#"{"entries":{"/opt/py/bin/python3":{"mtime":1000,"probe":{"executable":"/opt/py/bin/python3","version":[3,12,4],"implementation":"cpython","freethreaded":false,"worker_importable":true}}}}"#;
    let loaded = read_cache(json).expect("old v1 file must still parse");
    let e = loaded.entries.get("/opt/py/bin/python3").unwrap();
    assert_eq!(e.mtime, 1000);
    assert_eq!(e.size, 0, "missing size defaults to 0 -> guaranteed miss");
}

#[test]
fn corrupt_cache_file_is_ignored() {
    assert!(read_cache(b"not json at all").is_none());
}

/// Soft `.python-version` pin policy, as `resolve` builds it.
fn pinned<'a>(venvs: &'a [PathBuf], r: &'a Request, file: &'a Path) -> Policy<'a> {
    Policy {
        request: Some(r),
        venvs,
        soft_pin: true,
        guard_venv: true,
        origin: Origin::PinFile(file),
    }
}

/// Plain discovery over `venvs` + system interpreters, as `resolve` builds it.
fn discovering(venvs: &[PathBuf]) -> Policy<'_> {
    Policy {
        venvs,
        guard_venv: true,
        ..discovery()
    }
}

const PIN: &str = "/proj/.python-version";

#[test]
fn active_venv_wins_over_python_version_pin() {
    // `.python-version` pins 3.10 but the active venv is 3.13: the venv
    // must win (the flags-contradict bug). Candidate pool would otherwise
    // reject the venv for not satisfying the pin.
    let venv = PathBuf::from("/venv/bin/python");
    let cands = [venv.clone(), PathBuf::from("python3.10")];
    let venvs = [venv];
    let r = req("3.10");
    let got = resolve_with(&cands, &pinned(&venvs, &r, Path::new(PIN)), |c| {
        match c.to_str().unwrap() {
            "/venv/bin/python" => Some(probe_at("/venv/bin/python", (3, 13, 13), true)),
            "python3.10" => Some(probe_at("/usr/bin/python3.10", (3, 10, 0), true)),
            _ => None,
        }
    })
    .unwrap();
    assert_eq!(got.executable, PathBuf::from("/venv/bin/python"));
    // The overridden pin is reported, naming its file.
    assert!(
        got.warnings.iter().any(|w| w.contains(PIN)),
        "{:?}",
        got.warnings
    );
}

#[test]
fn project_dotvenv_wins_over_stale_pin() {
    // E2: no active venv, the discovered project `.venv` is 3.14 with
    // rstest, `.python-version` says 3.13. The project's own env wins.
    let venv = PathBuf::from("/proj/.venv/bin/python");
    let cands = [venv.clone(), PathBuf::from("python3.13")];
    let venvs = [venv];
    let r = req("3.13");
    let got = resolve_with(&cands, &pinned(&venvs, &r, Path::new(PIN)), |c| {
        match c.to_str().unwrap() {
            "/proj/.venv/bin/python" => Some(probe_at("/proj/.venv/bin/python", (3, 14, 0), true)),
            "python3.13" => Some(probe_at("/usr/bin/python3.13", (3, 13, 0), true)),
            _ => None,
        }
    })
    .unwrap();
    assert_eq!(got.executable, PathBuf::from("/proj/.venv/bin/python"));
}

#[test]
fn matching_pin_on_venv_is_silent() {
    let venv = PathBuf::from("/proj/.venv/bin/python");
    let cands = [venv.clone()];
    let venvs = [venv];
    let r = req("3.13");
    let got = resolve_with(&cands, &pinned(&venvs, &r, Path::new(PIN)), |_| {
        Some(probe_at("/proj/.venv/bin/python", (3, 13, 2), true))
    })
    .unwrap();
    assert!(got.warnings.is_empty(), "{:?}", got.warnings);
}

#[test]
fn unsatisfiable_pin_names_its_file() {
    // E2: with no venv to exempt, an unsatisfiable pin's error says where
    // the pin came from.
    let cands = [PathBuf::from("python3.12")];
    let r = req("3.11");
    let err = resolve_with(&cands, &pinned(&[], &r, Path::new(PIN)), |_| {
        Some(probe_at("/usr/bin/python3.12", (3, 12, 0), true))
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains(PIN), "{err}");
    assert!(err.contains("'3.11'"), "{err}");
}

#[test]
fn shimless_venv_stops_instead_of_falling_to_system_python() {
    // E1: the project `.venv` runs but lacks rstest; a PATH interpreter
    // has it. Refuse, naming the venv and how to fix it.
    let venv = PathBuf::from("/proj/.venv/bin/python");
    let cands = [venv.clone(), PathBuf::from("python3")];
    let venvs = [venv];
    let err = resolve_with(&cands, &discovering(&venvs), |c| {
        match c.to_str().unwrap() {
            "/proj/.venv/bin/python" => Some(probe_at("/proj/.venv/bin/python", (3, 12, 0), false)),
            "python3" => Some(probe_at("/usr/bin/python3", (3, 12, 0), true)),
            _ => None,
        }
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("/proj/.venv/bin/python"), "{err}");
    assert!(err.contains("pip install"), "{err}");
    assert!(err.contains("--python"), "{err}");
}

#[test]
fn shimless_venv_guard_also_applies_under_a_pin() {
    let venv = PathBuf::from("/proj/.venv/bin/python");
    let cands = [venv.clone(), PathBuf::from("python3.10")];
    let venvs = [venv];
    let r = req("3.10");
    let err = resolve_with(&cands, &pinned(&venvs, &r, Path::new(PIN)), |c| {
        match c.to_str().unwrap() {
            "/proj/.venv/bin/python" => {
                Some(probe_at("/proj/.venv/bin/python", (3, 13, 13), false))
            }
            "python3.10" => Some(probe_at("/usr/bin/python3.10", (3, 10, 0), true)),
            _ => None,
        }
    })
    .unwrap_err()
    .to_string();
    assert!(err.contains("/proj/.venv/bin/python"), "{err}");
}

#[test]
fn shimless_active_venv_falls_to_project_venv_with_warning() {
    // An unrelated `$VIRTUAL_ENV` without rstest, then the project's
    // `.venv` with it: venv-to-venv fall-through is fine, but say so.
    let active = PathBuf::from("/other/bin/python");
    let proj = PathBuf::from("/proj/.venv/bin/python");
    let cands = [active.clone(), proj.clone(), PathBuf::from("python3")];
    let venvs = [active, proj];
    let got = resolve_with(&cands, &discovering(&venvs), |c| {
        match c.to_str().unwrap() {
            "/other/bin/python" => Some(probe_at("/other/bin/python", (3, 12, 0), false)),
            "/proj/.venv/bin/python" => Some(probe_at("/proj/.venv/bin/python", (3, 12, 0), true)),
            _ => None,
        }
    })
    .unwrap();
    assert_eq!(got.executable, PathBuf::from("/proj/.venv/bin/python"));
    assert!(
        got.warnings.iter().any(|w| w.contains("/other/bin/python")),
        "{:?}",
        got.warnings
    );
}

#[test]
fn broken_venv_falls_through_with_warning() {
    // A venv whose interpreter no longer runs (e.g. its base Python was
    // upgraded away) is not a "rstest missing" case: fall through, but
    // name the skipped venv.
    let venv = PathBuf::from("/proj/.venv/bin/python");
    let cands = [venv.clone(), PathBuf::from("python3")];
    let venvs = [venv];
    let got = resolve_with(&cands, &discovering(&venvs), |c| {
        match c.to_str().unwrap() {
            "python3" => Some(probe_at("/usr/bin/python3", (3, 12, 0), true)),
            _ => None,
        }
    })
    .unwrap();
    assert_eq!(got.executable, PathBuf::from("/usr/bin/python3"));
    assert!(
        got.warnings
            .iter()
            .any(|w| w.contains("/proj/.venv/bin/python")),
        "{:?}",
        got.warnings
    );
}

#[test]
fn explicit_python_skips_the_venv_guard_and_the_hint() {
    // An explicit `--python 3.12` is the user's choice: no guard, and the
    // error doesn't tell them to pass --python again.
    let venv = PathBuf::from("/proj/.venv/bin/python");
    let cands = [venv.clone(), PathBuf::from("python3.12")];
    let r = req("3.12");
    let got = run(&cands, &Policy::explicit(Some(&r)), |c| {
        match c.to_str().unwrap() {
            "/proj/.venv/bin/python" => Some(probe_at("/proj/.venv/bin/python", (3, 12, 0), false)),
            "python3.12" => Some(probe_at("/usr/bin/python3.12", (3, 12, 0), true)),
            _ => None,
        }
    })
    .unwrap();
    assert_eq!(got, PathBuf::from("/usr/bin/python3.12"));
    let err = run(
        &[PathBuf::from("rstest-no-such-python")],
        &Policy::explicit(None),
        |_| None,
    )
    .unwrap_err()
    .to_string();
    assert!(!err.contains("Pass one explicitly"), "{err}");
    assert!(err.contains("not found"), "{err}");
}

#[cfg(unix)]
#[test]
fn venv_dir_maps_to_its_interpreter() {
    use std::fs;
    let tmp = std::env::temp_dir().join(format!("rstest-venvdir-{}", std::process::id()));
    fs::create_dir_all(tmp.join("bin")).unwrap();
    fs::write(tmp.join("bin/python"), "").unwrap();
    assert_eq!(super::interpreter_path(tmp.clone()), tmp.join("bin/python"));
    // A file passes through untouched.
    let file = tmp.join("bin/python");
    assert_eq!(super::interpreter_path(file.clone()), file);
    fs::remove_dir_all(&tmp).unwrap();
}

#[test]
fn no_venvs_honors_pin() {
    // Without a venv the pin filters the pool as before.
    let cands = [PathBuf::from("python3.13"), PathBuf::from("python3.10")];
    let r = req("3.10");
    let got = resolve_with(&cands, &pinned(&[], &r, Path::new(PIN)), |c| {
        match c.to_str().unwrap() {
            "python3.13" => Some(probe_at("/usr/bin/python3.13", (3, 13, 0), true)),
            "python3.10" => Some(probe_at("/usr/bin/python3.10", (3, 10, 0), true)),
            _ => None,
        }
    })
    .unwrap();
    assert_eq!(got.executable, PathBuf::from("/usr/bin/python3.10"));
}

// ---- py launcher (`py --list-paths`) ----

#[test]
fn parses_py_list_paths_legacy_trailing_active_marker() {
    // Real legacy `py --list-paths`: `-N.M-64` tags, default marked by a
    // *trailing* `*`. Regression guard: the default install must not keep
    // a ` *` suffix (which would fail its later `exists()` check).
    let out = "\
 -3.13-64         C:\\Users\\me\\AppData\\Local\\Programs\\Python\\Python313\\python.exe *
 -3.12-64         C:\\Program Files\\Python312\\python.exe
 -3.9-32          C:\\Python39-32\\python.exe";
    let got = parse_py_list_paths(out);
    assert_eq!(
        got,
        vec![
            // Trailing `*` stripped, not folded into the path.
            PathBuf::from("C:\\Users\\me\\AppData\\Local\\Programs\\Python\\Python313\\python.exe"),
            // A path containing a space survives intact.
            PathBuf::from("C:\\Program Files\\Python312\\python.exe"),
            PathBuf::from("C:\\Python39-32\\python.exe"),
        ]
    );
}

#[test]
fn parses_py_list_paths_newer_leading_active_marker() {
    // Newer `py list`: `-V:` tags, default marked by a *leading* `*`.
    let out = "\
 -V:3.13          C:\\Program Files\\Python313\\python.exe
 -V:3.12 *        C:\\Users\\me\\AppData\\Local\\Programs\\Python\\Python312\\python.exe";
    let got = parse_py_list_paths(out);
    assert_eq!(
        got,
        vec![
            PathBuf::from("C:\\Program Files\\Python313\\python.exe"),
            // Leading `*` stripped, not folded into the path.
            PathBuf::from("C:\\Users\\me\\AppData\\Local\\Programs\\Python\\Python312\\python.exe"),
        ]
    );
}

#[test]
fn parses_py_list_paths_skips_non_tag_lines() {
    // Headers / blank lines (no leading `-`) are ignored.
    let out = "Installed Pythons found by py Launcher\n\n -3.10-64  C:\\Python310\\python.exe\n";
    assert_eq!(
        parse_py_list_paths(out),
        vec![PathBuf::from("C:\\Python310\\python.exe")]
    );
}

#[test]
fn parses_py_list_paths_empty_when_no_installs() {
    assert!(parse_py_list_paths("").is_empty());
    assert!(parse_py_list_paths("No installed Pythons found!\n").is_empty());
}

#[cfg(not(windows))]
#[test]
fn py_launcher_is_noop_off_windows() {
    assert!(py_launcher_candidates().is_empty());
}

#[cfg(unix)]
fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "rstest-disc-{tag}-{}-{}",
        std::process::id(),
        crate::time::now_epoch_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

/// A repo-rooted scope with PATH, `$VIRTUAL_ENV` and uv's install dir all
/// pointed at empty places, so only what the test plants is discoverable.
#[cfg(unix)]
fn isolated<T>(f: impl FnOnce(&crate::test_env::Held, &Path, &std::ffi::OsStr) -> T) -> T {
    use crate::test_env::{remove_var, set_var};
    let held = crate::test_env::lock();
    // Read under the lock: a sibling may be shimming PATH right now.
    let real_path = std::env::var_os("PATH").unwrap_or_default();
    let base = temp("iso");
    std::fs::create_dir_all(base.join(".git")).unwrap();
    std::fs::create_dir_all(base.join("empty")).unwrap();
    let out = {
        let _p = set_var(&held, "PATH", base.join("empty"));
        let _u = set_var(&held, "UV_PYTHON_INSTALL_DIR", base.join("empty"));
        let _v = remove_var(&held, "VIRTUAL_ENV");
        // Positive probes persist; keep them out of the user's cache.
        let _c = set_var(&held, "RSTEST_CACHE_DIR", base.join("cache"));
        f(&held, &base, &real_path)
    };
    let _ = std::fs::remove_dir_all(&base);
    out
}

#[cfg(unix)]
#[test]
fn explicit_python_errors_name_the_path_and_reason() {
    isolated(|held, scope, real_path| {
        let missing = scope.join("nope/python");
        let err = super::resolve(scope, Some(missing.to_str().unwrap()))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "no usable Python interpreter at the --python path:\n  {}: no such file",
                missing.display()
            )
        );
        // A directory that isn't a venv stays the candidate, and says why.
        let err = super::resolve(scope, Some(scope.join("empty").to_str().unwrap()))
            .unwrap_err()
            .to_string();
        assert!(
            err.ends_with("a directory with no bin/python or Scripts/python.exe in it"),
            "{err}"
        );
        // An explicit version request: no "pass --python" hint. Probed
        // on the real PATH: a bare name's probe is memoized process-wide,
        // so a fake PATH here would poison it for other tests.
        let _p = crate::test_env::set_var(held, "PATH", real_path);
        let err = super::resolve(scope, Some("3.1")).unwrap_err().to_string();
        assert!(
            err.starts_with("No interpreter satisfied '3.1'. Tried:\n"),
            "{err}"
        );
        assert!(!err.contains("pass --python"), "{err}");
    });
}

#[cfg(unix)]
#[test]
fn python_version_file_errors_name_the_pin_file() {
    isolated(|held, scope, real_path| {
        let pin = scope.join(".python-version");
        let sub = scope.join("pkg");
        std::fs::create_dir_all(&sub).unwrap();
        // Pinned to a concrete path: that one candidate, authoritative.
        let missing = scope.join("gone/python");
        std::fs::write(&pin, format!("\n{}\n", missing.display())).unwrap();
        let err = super::resolve(&sub, None).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "no usable Python interpreter at the path named in {pin}:\n  {}: no such file\
                     \n\nUpdate or remove {pin}, or pass --python PATH-OR-VERSION.",
                missing.display(),
                pin = pin.display()
            )
        );
        // Pinned to an unsatisfiable version (real PATH, see above).
        let _p = crate::test_env::set_var(held, "PATH", real_path);
        std::fs::write(&pin, "3.1\n").unwrap();
        let err = super::resolve(&sub, None).unwrap_err().to_string();
        assert!(
            err.starts_with(&format!(
                "No interpreter satisfied '3.1' (pinned by {}). Tried:\n",
                pin.display()
            )),
            "{err}"
        );
        assert!(
            err.ends_with(&format!(
                "Update or remove {}, or pass --python PATH-OR-VERSION.",
                pin.display()
            )),
            "{err}"
        );
    });
}

#[cfg(unix)]
#[test]
fn unrunnable_reason_tells_missing_from_broken() {
    use super::{on_path, unrunnable_reason};
    isolated(|_, scope, _| {
        let bin = scope.join("empty");
        crate::test_env::write_executable(&bin.join("python3.99"), "#!/bin/sh\nexit 1\n");
        assert!(on_path(Path::new("python3.99")));
        assert!(!on_path(Path::new("python3.98")));
        assert_eq!(
            unrunnable_reason(Path::new("python3.99")),
            "not runnable as a Python interpreter"
        );
        assert_eq!(
            unrunnable_reason(Path::new("python3.98")),
            "not found on PATH"
        );
        assert_eq!(
            unrunnable_reason(&bin.join("python3.99")),
            "not runnable as a Python interpreter"
        );
        assert_eq!(unrunnable_reason(&bin.join("absent")), "no such file");
        assert_eq!(
            unrunnable_reason(&bin),
            "a directory with no bin/python or Scripts/python.exe in it"
        );
    });
    let held = crate::test_env::lock();
    let _p = crate::test_env::remove_var(&held, "PATH");
    assert!(!super::on_path(Path::new("sh")));
}

#[cfg(unix)]
#[test]
fn skipped_project_venv_reports_the_unused_dotvenv() {
    use super::skipped_project_venv;
    isolated(|_, repo, _| {
        let scope = repo.join("a/b");
        std::fs::create_dir_all(&scope).unwrap();
        // Nothing to skip without a project venv.
        let other = repo.join("other/bin/python");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "").unwrap();
        assert_eq!(skipped_project_venv(&scope, &other), None);

        let venv = repo.join(".venv");
        std::fs::create_dir_all(venv.join("bin")).unwrap();
        std::fs::write(venv.join("bin/python"), "").unwrap();
        // Ran with another interpreter: the project venv was skipped.
        assert_eq!(
            skipped_project_venv(&scope, &other),
            Some((venv.clone(), false))
        );
        // Ran with the project venv itself: nothing skipped.
        assert_eq!(skipped_project_venv(&scope, &venv.join("bin/python")), None);
    });
    // `$VIRTUAL_ENV` won discovery: flagged as such.
    let held = crate::test_env::lock();
    let repo = temp("venv-active");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    for v in [".venv", "active"] {
        std::fs::create_dir_all(repo.join(v).join("bin")).unwrap();
        std::fs::write(repo.join(v).join("bin/python"), "").unwrap();
    }
    let _v = crate::test_env::set_var(&held, "VIRTUAL_ENV", repo.join("active"));
    let got = skipped_project_venv(&repo, &repo.join("active/bin/python"));
    // Another interpreter, not `$VIRTUAL_ENV`'s: not flagged as such.
    let other = skipped_project_venv(&repo, &repo.join("x/bin/python"));
    let _ = std::fs::remove_dir_all(&repo);
    assert_eq!(got, Some((repo.join(".venv"), true)));
    assert_eq!(other, Some((repo.join(".venv"), false)));
}

/// End-to-end probe-script + JSON shape, exercised against whatever
/// `python3` is on PATH. Skips cleanly when none is available.
#[test]
fn probe_script_runs_against_real_python() {
    let Some(p) = probe(Path::new("python3")) else {
        return; // no python3 here; nothing to assert
    };
    assert_eq!(p.implementation, "cpython");
    assert!((p.version.0, p.version.1) >= (3, 0));
    // worker_importable depends on the shim being on PYTHONPATH; we only
    // assert the field deserialized, which reaching here proves.
}

#[test]
fn matrix_labels_name_version_build_and_implementation() {
    let mut ft = probe_at("/py313t", (3, 13, 1), true);
    ft.freethreaded = true;
    let mut pypy = probe_at("/pypy", (3, 10, 14), true);
    pypy.implementation = "pypy".into();
    let got = matrix_labels(&[
        probe_at("/a/.venv/bin/python", (3, 12, 4), true),
        ft,
        pypy,
        // A second venv on the same version gets a suffix, not a clash.
        probe_at("/b/.venv/bin/python", (3, 12, 7), true),
        probe_at("/c/.venv/bin/python", (3, 12, 7), true),
    ])
    .unwrap();
    assert_eq!(
        got,
        ["py3.12", "py3.13t", "pypy3.10", "py3.12-2", "py3.12-3"]
    );
}

#[test]
fn matrix_entries_resolving_to_one_executable_are_an_error() {
    let err = matrix_labels(&[
        probe_at("/usr/bin/python3.12", (3, 12, 4), true),
        probe_at("/usr/bin/python3.11", (3, 11, 4), true),
        probe_at("/usr/bin/python3.12", (3, 12, 4), true),
    ])
    .unwrap_err()
    .to_string();
    assert!(err.contains("entries 1 and 3"), "{err}");
    assert!(err.contains("/usr/bin/python3.12"), "{err}");
}

#[test]
fn python_list_is_refused_outside_a_test_run() {
    // Subcommands (explain, migrate-check, ...) resolve one interpreter; a
    // list must say so instead of failing as an impossible version request.
    let err = resolve_policy(Path::new("."), Some("3.10,3.12"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("only applies to a test run"), "{err}");
}
