use super::*;
use crate::scheduling::warm::Manifest;

fn manifest(modules: &[&str], env: &[&str]) -> Manifest {
    Manifest {
        modules: modules.iter().map(|s| s.to_string()).collect(),
        env: env.iter().map(|s| s.to_string()).collect(),
        ..Manifest::default()
    }
}

#[test]
fn a_new_deny_entry_alone_does_not_rebuild() {
    // Persona regression: the server denied a module that reads the worker
    // id; recording that deny made the next cycle rebuild an identical
    // template.
    let built = manifest(&["slowapp", "envapp"], &[]);
    let basis = Basis::of(&built);
    let mut now = manifest(&["slowapp", "envapp"], &[]);
    now.deny.insert(
        "envapp".into(),
        "reads PYTEST_XDIST_WORKER at import".into(),
    );
    assert!(!manifest_moved(Some(&basis), Some(&now)));
}

#[test]
fn new_modules_or_env_keys_rebuild() {
    let basis = Basis::of(&manifest(&["a"], &[]));
    assert!(manifest_moved(
        Some(&basis),
        Some(&manifest(&["a", "b"], &[]))
    ));
    assert!(manifest_moved(
        Some(&basis),
        Some(&manifest(&["a"], &["DJANGO_SETTINGS_MODULE"]))
    ));
    // A narrowed run never shrinks the manifest, but a subset is no reason
    // to rebuild either.
    assert!(!manifest_moved(Some(&basis), Some(&manifest(&["a"], &[]))));
}

#[test]
fn a_cold_server_rebuilds_once_a_manifest_exists() {
    assert!(manifest_moved(None, Some(&manifest(&["a"], &[]))));
    assert!(!manifest_moved(None, Some(&manifest(&[], &[]))));
    assert!(!manifest_moved(None, None));
}

#[test]
fn stamp_tracks_content_and_appearance() {
    let dir = std::env::temp_dir().join(format!("rstest-tpl-stamp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("mod.py");
    assert_eq!(stamp(&f), None);
    std::fs::write(&f, "x = 1\n").unwrap();
    let first = stamp(&f);
    assert!(first.is_some());
    std::fs::write(&f, "x = 22\n").unwrap();
    assert_ne!(stamp(&f), first);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn forks_live_workers_that_shut_down_cleanly() {
    super::super::tests::with_live_python(|_, python| {
        let mut env = super::super::tests::base_env();
        env.run_uid = format!("tpl-{}", std::process::id());
        env.warm = Some(crate::scheduling::warm::WorkerWarm {
            manifest: None,
            result: crate::scratch::dir().join("tpl-test-result.json"),
            coverage: None,
        });
        let mut server = TemplateServer::start(python, 2, &env).expect("template server");
        let seen = SeenStartupStderr::default();
        let workers = server.fork(&[0, 1], 2, &env, &seen).expect("fork workers");
        assert_eq!(workers.len(), 2);
        let mut pids: Vec<u32> = workers
            .iter()
            .map(|w| super::super::tests::pid_of(w).expect("pid"))
            .collect();
        assert!(pids.iter().all(|&p| super::super::tests::alive(p)));
        pids.dedup();
        assert_eq!(pids.len(), 2, "distinct workers");
        for w in workers {
            w.shutdown().expect("shutdown");
        }
        // A second fork from the same server: the session reuses it.
        let again = server.fork(&[0], 1, &env, &seen).expect("second fork");
        for w in again {
            w.shutdown().expect("shutdown");
        }
        drop(server);
    });
}
