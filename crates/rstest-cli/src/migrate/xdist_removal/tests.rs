use std::collections::BTreeMap;

use super::*;
use crate::migrate::Rec;

#[test]
fn probe_command_scrubs_the_remote_cache_token() {
    let cmd = probe_command(Path::new("python"));
    assert!(
        cmd.get_envs()
            .any(|(k, v)| k == "RSTEST_CACHE_REMOTE_TOKEN" && v.is_none()),
        "xdist-removal probe inherits RSTEST_CACHE_REMOTE_TOKEN"
    );
}

/// [`scan_source`] with no project-declared specs, as a non-test module.
fn scan(text: &str, rel_path: &str) -> Vec<RemovalFinding> {
    scan_source(text, rel_path, &BTreeSet::new(), false)
}

/// Count findings per kind.
fn kinds(findings: &[RemovalFinding]) -> BTreeMap<&str, usize> {
    let mut m = BTreeMap::new();
    for f in findings {
        *m.entry(f.kind.as_str()).or_insert(0) += 1;
    }
    m
}

fn v(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

#[test]
fn addopts_n_and_dist_are_ignored_and_break_after_removal() {
    let f = scan_addopts(
        &v(&["-n", "4", "--dist", "loadgroup", "-q"]),
        "pytest.ini addopts",
        None,
    );
    assert_eq!(f.len(), 2, "{f:?}");
    assert!(f.iter().all(|f| f.blocking && f.kind == "addopts_ignored"));
    assert_eq!(f[0].text, "-n 4");
    assert!(f[0].fix.contains("numprocesses = 4"), "{}", f[0].fix);
    assert_eq!(f[1].text, "--dist loadgroup");
    assert!(f[1].fix.contains("dist = \"loadgroup\""));
    assert!(f[1].why.contains("xdist_group"), "grouping loss is named");
}

#[test]
fn addopts_attached_and_eq_forms() {
    let f = scan_addopts(
        &v(&["-nauto", "--dist=loadfile", "--numprocesses=2"]),
        "s",
        None,
    );
    let texts: Vec<&str> = f.iter().map(|f| f.text.as_str()).collect();
    assert_eq!(texts, ["-nauto", "--dist=loadfile", "--numprocesses=2"]);
    assert!(f[0].fix.contains("numprocesses = \"auto\""));
}

#[test]
fn addopts_dist_already_in_tool_rstest() {
    let f = scan_addopts(&v(&["--dist", "loadgroup"]), "s", Some("loadgroup"));
    assert!(f[0].fix.contains("already carries"), "{}", f[0].fix);
    assert!(!f[0].why.contains("xdist_group"), "nothing is lost today");
}

#[test]
fn addopts_dist_no_and_worksteal_fixes() {
    let f = scan_addopts(&v(&["--dist=no"]), "s", None);
    assert!(f[0].fix.contains("-n 0"));
    let f = scan_addopts(&v(&["--dist", "worksteal"]), "s", None);
    assert!(f[0].fix.contains("slowest-first"));
}

#[test]
fn addopts_xdist_only_flags() {
    let f = scan_addopts(
        &v(&[
            "--tx",
            "3*popen",
            "--rsyncdir=src",
            "-d",
            "--maxprocesses",
            "8",
            "--looponfail",
            "-f",
            "--max-worker-restart=2",
            "-v",
        ]),
        "s",
        None,
    );
    let texts: Vec<&str> = f.iter().map(|f| f.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "--tx 3*popen",
            "--rsyncdir=src",
            "-d",
            "--maxprocesses 8",
            "--looponfail",
            "-f",
            "--max-worker-restart=2"
        ]
    );
    assert!(f.iter().all(|f| f.blocking && f.kind == "addopts_flag"));
    assert!(f[4].fix.contains("--watch"));
}

#[test]
fn addopts_plugin_loads() {
    let f = scan_addopts(
        &v(&[
            "-p",
            "xdist.looponfail",
            "-p",
            "no:xdist",
            "-pxdist",
            "-p",
            "cov",
        ]),
        "s",
        None,
    );
    let texts: Vec<&str> = f.iter().map(|f| f.text.as_str()).collect();
    assert_eq!(
        texts,
        ["-p xdist.looponfail", "-pxdist"],
        "`no:xdist` is fine"
    );
}

#[test]
fn addopts_clean_has_no_findings() {
    // `--durations` shares no prefix with a table entry; `-p` values that
    // aren't xdist are skipped with their value.
    let f = scan_addopts(
        &v(&["-q", "--durations=5", "-p", "-d", "-ra", "--strict-markers"]),
        "s",
        None,
    );
    assert!(f.is_empty(), "{f:?}");
}

#[test]
fn ini_required_plugins_and_xdist_keys() {
    let extra = vec![
        (
            "required_plugins".to_string(),
            v(&["pytest-cov", "pytest-xdist>=3"]),
        ),
        ("rsyncdirs".to_string(), v(&["src", "tests"])),
        ("markers".to_string(), v(&["slow"])),
    ];
    let f = scan_ini_keys(&extra, "pytest.ini");
    assert_eq!(
        kinds(&f),
        BTreeMap::from([("ini_key", 1), ("required_plugin", 1)])
    );
    let req = f.iter().find(|f| f.kind == "required_plugin").unwrap();
    assert!(req.blocking);
    assert_eq!(req.text, "pytest-xdist>=3");
    let key = f.iter().find(|f| f.kind == "ini_key").unwrap();
    assert!(!key.blocking);
    assert_eq!(key.text, "rsyncdirs = src tests");
}

#[test]
fn source_unguarded_import_blocks_with_helper_fix() {
    let src = "import os\nfrom xdist import get_xdist_worker_id\n\ndef f(r):\n    return get_xdist_worker_id(r)\n";
    let f = scan(src, "tests/conftest.py");
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].kind, "import");
    assert_eq!(f[0].location, "tests/conftest.py:2");
    assert!(f[0].blocking);
    assert!(f[0].fix.contains("worker_id"));
    assert!(f[0].fix.contains("PYTEST_XDIST_WORKER"));
}

#[test]
fn source_import_forms() {
    for line in [
        "import xdist",
        "import xdist.plugin",
        "from xdist.scheduler import LoadScheduling",
        "  from xdist import is_xdist_worker",
        "import os, xdist",
        "import pytest, xdist.plugin",
        "import os as o, xdist as x",
    ] {
        assert_eq!(scan(line, "c.py").len(), 1, "{line}");
    }
    for line in [
        "import xdistlike",
        "import os, xdistlike",
        "# import xdist",
        "x = 'import xdist'",
    ] {
        assert!(scan(line, "c.py").is_empty(), "{line}");
    }
    // Not an import (it can't raise ImportError): its own, non-blocking kind.
    let f = scan("pytest.importorskip(\"xdist\")", "c.py");
    assert!(f.iter().all(|f| f.kind != "import" && !f.blocking), "{f:?}");
}

#[test]
fn import_fix_is_per_line() {
    let src = "from xdist import is_xdist_worker\nimport xdist.plugin as xp\n";
    let f = scan(src, "conftest.py");
    assert_eq!(f.len(), 2, "{f:?}");
    assert!(f[0].fix.contains("is_xdist_worker"), "{}", f[0].fix);
    assert!(!f[1].fix.contains("is_xdist_worker"), "{}", f[1].fix);
    assert!(f[1].fix.contains("xdist.plugin"), "{}", f[1].fix);
}

#[test]
fn source_guarded_import_is_fine() {
    let src = "try:\n    # optional\n    import xdist\nexcept ImportError:\n    xdist = None\n";
    assert!(scan(src, "c.py").is_empty());
    let src = "if TYPE_CHECKING:\n    from xdist.workermanage import WorkerController\n";
    assert!(scan(src, "c.py").is_empty());
    // Not the first statement of the block, and nested blocks inside it.
    let src = "if typing.TYPE_CHECKING:\n    from _pytest.config import Config\n    from xdist.workermanage import WorkerController\n";
    assert!(scan(src, "c.py").is_empty());
    let src = "try:\n    import os\n    if os.name:\n        import xdist\nexcept ImportError:\n    pass\n";
    assert!(scan(src, "c.py").is_empty());
}

#[test]
fn render_header_excludes_allowed_from_blocking() {
    let mut f = scan_addopts(&v(&["-n", "4"]), "pytest.ini", None);
    assert!(f.iter().all(|f| f.blocking));
    let total = f.len();
    f[0].allowed = true;
    let (mut sink, cap) = Sink::captured();
    render(&f, &mut sink);
    let header = cap.out().lines().next().unwrap().to_string();
    assert_eq!(
        header,
        format!("  {total} finding(s), {} blocking, 1 allowed:", total - 1)
    );
}

#[test]
fn source_hasplugin_gated_import_is_fine() {
    let src = "\
def pytest_configure(config):
    if config.pluginmanager.hasplugin(\"xdist\"):
        from xdist import is_xdist_worker
";
    let f = scan(src, "conftest.py");
    assert_eq!(kinds(&f), BTreeMap::from([("hasplugin_gate", 1)]), "{f:?}");
    for cond in [
        "pm.hasplugin('xdist') and not config.option.foo",
        "config.option.foo and pm.hasplugin('xdist')",
        "pm.getplugin('xdist')",
        "pm.getplugin('xdist') is not None",
        "(pm.hasplugin('xdist'))",
    ] {
        let src = format!("if {cond}:\n    from xdist import is_xdist_worker\n");
        assert_eq!(kinds(&scan(&src, "c.py")).get("import"), None, "{cond}");
    }
    // Gates whose body can still run without xdist don't guard it.
    for cond in [
        "not pm.hasplugin('xdist')",
        "not(pm.hasplugin('xdist'))",
        "pm.getplugin('xdist') is None",
        "pm.hasplugin('xdist') or os.environ.get('PYTEST_XDIST_WORKER')",
        "pm.hasplugin('xdist') == False",
        "pm.hasplugin('xdist') is not None",
    ] {
        let src = format!("if {cond}:\n    from xdist import is_xdist_worker\n");
        assert_eq!(kinds(&scan(&src, "c.py")).get("import"), Some(&1), "{cond}");
    }
}

#[test]
fn source_type_checking_guard_must_be_positive() {
    for cond in [
        "TYPE_CHECKING and sys.version_info >= (3, 9)",
        "(typing.TYPE_CHECKING)",
    ] {
        let src = format!("if {cond}:\n    import xdist\n");
        assert!(scan(&src, "c.py").is_empty(), "{cond}");
    }
    for cond in [
        "not TYPE_CHECKING",
        "TYPE_CHECKING or sys.version_info < (3, 9)",
        "TYPE_CHECKING_LATER",
    ] {
        let src = format!("if {cond}:\n    import xdist\n");
        assert_eq!(scan(&src, "c.py").len(), 1, "{cond}");
    }
    // The `else` of a TYPE_CHECKING block runs.
    let src = "if TYPE_CHECKING:\n    pass\nelse:\n    import xdist\n";
    assert_eq!(scan(src, "c.py").len(), 1);
}

#[test]
fn source_hook_class_registration() {
    let class = "\
class XdistHooks:
    def pytest_configure_node(self, node):
        pass
";
    // Registered only behind an xdist gate: safe.
    let src = format!(
            "{class}\ndef pytest_configure(config):\n    if config.pluginmanager.hasplugin('xdist'):\n        config.pluginmanager.register(XdistHooks())\n"
        );
    assert_eq!(kinds(&scan(&src, "conftest.py")).get("hook"), None);
    // Registered unconditionally: blocks.
    let src = format!(
            "{class}\ndef pytest_configure(config):\n    config.pluginmanager.register(XdistHooks(), 'x')\n"
        );
    let f = scan(&src, "conftest.py");
    assert!(f.iter().any(|f| f.kind == "hook" && f.blocking), "{f:?}");
    // Registered elsewhere: flagged, but not blocking.
    let f = scan(class, "conftest.py");
    assert_eq!(f.len(), 1, "{f:?}");
    assert!(f[0].kind == "hook" && !f[0].blocking);
    // A module-level hook defined only under a gate.
    let src = "if pm.hasplugin('xdist'):\n    def pytest_configure_node(node):\n        pass\n";
    assert_eq!(kinds(&scan(src, "conftest.py")).get("hook"), None);
}

#[test]
fn plugin_roots_dedup_and_startup_modules() {
    let p = |entry: &str| ProbedPlugin {
        dist: "pytest-foo".into(),
        root: "/sp/pytest_foo".into(),
        entry: Some(entry.into()),
    };
    let plugins = [p("/sp/pytest_foo/a.py"), p("/sp/pytest_foo/b.py")];
    let roots = plugin_roots(plugins.iter());
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[Path::new("/sp/pytest_foo")].1.len(), 2);
    let entry = Path::new("/sp/pytest_foo/sub/plugin.py");
    for f in [
        "/sp/pytest_foo/sub/plugin.py",
        "/sp/pytest_foo/__init__.py",
        "/sp/pytest_foo/sub/__init__.py",
    ] {
        assert!(imported_at_startup(Path::new(f), entry), "{f}");
    }
    for f in [
        "/sp/pytest_foo/other.py",
        "/sp/pytest_foo/other/__init__.py",
    ] {
        assert!(!imported_at_startup(Path::new(f), entry), "{f}");
    }
}

#[test]
fn source_import_outside_the_guard_still_blocks() {
    // After the try/except, at a shallower level than the try body.
    let src = "try:\n    import yaml\nexcept ImportError:\n    yaml = None\nimport xdist\n";
    assert_eq!(scan(src, "c.py").len(), 1);
    // Inside a function: raises when called.
    let src = "def f():\n    import xdist\n";
    assert_eq!(scan(src, "c.py").len(), 1);
    // Inside `except ImportError:` of an unrelated try.
    let src = "try:\n    import a\nexcept ImportError:\n    import xdist\n";
    assert_eq!(scan(src, "c.py").len(), 1);
}

#[test]
fn source_hooks_need_optionalhook() {
    let src = "\
def pytest_configure_node(node):
    pass


@pytest.hookimpl(optionalhook=True)
def pytest_testnodedown(node, error):
    pass


@pytest.hookimpl(
    tryfirst=True,
    optionalhook=True,
)
def pytest_testnodeready(node):
    pass


class Plugin:
    @pytest.hookimpl(tryfirst=True)
    def pytest_xdist_make_scheduler(self, config, log):
        pass


def pytest_configure(config):
    config.pluginmanager.register(Plugin())
";
    let f = scan(src, "conftest.py");
    let locs: Vec<&str> = f.iter().map(|f| f.location.as_str()).collect();
    assert_eq!(locs, ["conftest.py:1", "conftest.py:20"], "{f:?}");
    assert!(f[0].fix.contains("emulated"));
    assert!(f[1]
        .fix
        .contains("never calls `pytest_xdist_make_scheduler`"));
    assert!(f[1]
        .why
        .contains("unknown hook 'pytest_xdist_make_scheduler'"));
}

#[test]
fn source_optionalhook_false_still_blocks() {
    let src = "@pytest.hookimpl(optionalhook=False)\ndef pytest_configure_node(node):\n    pass\n";
    assert_eq!(scan(src, "conftest.py").len(), 1);
    let src = "@pytest.hookimpl(optionalhook = True)\ndef pytest_configure_node(node):\n    pass\n";
    assert!(scan(src, "conftest.py").is_empty());
}

#[test]
fn source_previous_body_is_not_the_decorator_block() {
    // No blank line between the functions: `optionalhook=True` in the
    // previous body (a string here) must not mark the hook optional.
    let src = "\
def helper():
    return dict(optionalhook=True)
@pytest.hookimpl(tryfirst=True)
def pytest_testnodedown(node, error):
    pass
";
    let f = scan(src, "conftest.py");
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].location, "conftest.py:4");
}

#[test]
fn source_project_declared_specs_are_not_findings() {
    // The e2e nodehooks fixture shape: specs via pytest_addhooks, then
    // plain implementations.
    let spec_src = "\
def pytest_addhooks(pluginmanager):
    class XdistSpecs:
        @pytest.hookspec
        def pytest_configure_node(self, node): ...

        @pytest.hookspec(firstresult=True)
        def pytest_testnodedown(self, node, error): ...

    pluginmanager.add_hookspecs(XdistSpecs)


class XDistHooks:
    def pytest_configure_node(self, node):
        pass

    def pytest_testnodedown(self, node, error):
        pass

    def pytest_testnodeready(self, node):
        pass
";
    let specs: BTreeSet<String> = hook_specs(spec_src).into_iter().collect();
    assert_eq!(
        specs,
        BTreeSet::from(["pytest_configure_node".into(), "pytest_testnodedown".into()])
    );
    let f = scan_source(spec_src, "conftest.py", &specs, false);
    // Only the hook the project did NOT declare remains.
    let texts: Vec<&str> = f.iter().map(|f| f.text.as_str()).collect();
    assert_eq!(texts, ["def pytest_testnodeready(self, node):"], "{f:?}");
}

#[test]
fn source_hooks_in_test_modules_are_inert() {
    let src = "def pytest_configure_node(node):\n    pass\n";
    assert!(scan_source(src, "tests/test_x.py", &BTreeSet::new(), true).is_empty());
}

#[test]
fn source_hasplugin_gate_is_a_behavior_change() {
    let src = "def pytest_configure(config):\n    if config.pluginmanager.hasplugin('xdist'):\n        pass\n";
    let f = scan(src, "conftest.py");
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].kind, "hasplugin_gate");
    assert!(!f[0].blocking);
}

#[test]
fn trial_counts_pass_to_skip_as_a_regression() {
    // Regression: a test that passed with pytest-xdist loaded and skipped
    // with it hidden (a fixture skipping on `has_plugin("xdist")`) read
    // as "none regressed", though the uninstall drops it from the run.
    let doc = |t: serde_json::Value| {
        let doc = serde_json::from_value(serde_json::json!({"tests": {"t.py::t": t}})).unwrap();
        crate::migrate::parse_outcomes(&doc, false)
    };
    let base = doc(serde_json::json!({"setup": "passed", "call": "passed"}));
    let hidden = doc(serde_json::json!({"setup": "skipped", "teardown": "passed"}));
    let r = trial_report(Some(&base), Some(&hidden), "");
    assert_eq!(r.regressions, ["t.py::t"]);
    // Skipped either way is no regression.
    assert!(trial_report(Some(&hidden), Some(&hidden), "")
        .regressions
        .is_empty());
}

#[test]
fn source_guarded_import_that_skips_is_a_behavior_change() {
    // Regression: a guarded `import xdist` whose except branch skips was
    // fine to the scan, and the trial can't see it (`-p no:xdist` leaves
    // xdist importable): after the uninstall the module silently skips.
    let src = "import pytest\n\
                   try:\n\
                   \x20   import xdist\n\
                   except ImportError:\n\
                   \x20   pytest.skip('needs pytest-xdist', allow_module_level=True)\n";
    let f = scan(src, "tests/test_x.py");
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].kind, "importorskip");
    assert!(!f[0].blocking);
    assert_eq!(f[0].location, "tests/test_x.py:5");
    // A guarded import that falls back instead of skipping stays fine.
    let fallback = "try:\n    import xdist\nexcept ImportError:\n    xdist = None\n";
    assert!(scan(fallback, "conftest.py").is_empty());
    // A skip under an unrelated import's guard is not about xdist.
    let other = "import pytest\ntry:\n    import numpy\nexcept ImportError:\n    \
                     pytest.skip('no numpy', allow_module_level=True)\nimport xdist.plugin  # noqa\n";
    assert!(
        scan(other, "t.py").iter().all(|f| f.kind != "importorskip"),
        "{:?}",
        scan(other, "t.py")
    );
}

#[test]
fn source_importorskip_xdist_is_a_behavior_change() {
    // Regression: `-p no:xdist` leaves xdist importable, so the trial
    // can't see this, and the scan missed it: after the uninstall the
    // whole module silently skips. Guarded by nothing, it is not an
    // `import` statement either.
    for src in [
        "import pytest\nxdist = pytest.importorskip(\"xdist\")\n",
        "import pytest\nsched = pytest.importorskip('xdist.scheduler')\n",
    ] {
        let f = scan(src, "tests/test_x.py");
        assert_eq!(f.len(), 1, "{src}: {f:?}");
        assert_eq!(f[0].kind, "importorskip");
        assert!(!f[0].blocking);
        assert_eq!(f[0].location, "tests/test_x.py:2");
    }
    // Another module's importorskip is not ours to report.
    assert!(scan(
        "import pytest\nx = pytest.importorskip('xdistlike')\n",
        "t.py"
    )
    .is_empty());
}

#[test]
fn plugin_source_reports_only_gates() {
    let src = "import xdist\nif config.pluginmanager.hasplugin(\"xdist\"):\n    x = 1\n";
    let f = scan_plugin_source(src, "pytest-sugar", "/site/pytest_sugar.py", false);
    assert_eq!(
        kinds(&f),
        BTreeMap::from([("plugin_gate", 1), ("plugin_import", 1)])
    );
    let gate = f.iter().find(|f| f.kind == "plugin_gate").unwrap();
    assert_eq!(gate.location, "pytest-sugar (/site/pytest_sugar.py:2)");
    assert!(!gate.blocking);
    // Outside the entry module the import is only a warning.
    assert!(f.iter().all(|f| !f.blocking));
}

#[test]
fn plugin_entry_module_top_level_import_blocks() {
    let src = "from xdist import get_xdist_worker_id\n";
    let f = scan_plugin_source(src, "pytest-foo", "/site/pytest_foo/plugin.py", true);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].kind, "plugin_import");
    assert!(f[0].blocking);
    assert!(f[0].why.contains("every run stops"));
}

#[test]
fn plugin_guarded_or_function_level_imports_are_left_alone() {
    let src = "\
try:
    import xdist
except ImportError:
    xdist = None


def pytest_configure(config):
    if config.pluginmanager.hasplugin('xdist'):
        from xdist import is_xdist_worker
";
    let f = scan_plugin_source(src, "pytest-foo", "/p.py", true);
    assert_eq!(kinds(&f), BTreeMap::from([("plugin_gate", 1)]), "{f:?}");
}

fn outcomes(entries: &[(&str, Phase)]) -> Outcomes {
    entries
        .iter()
        .map(|(id, phase)| {
            (
                id.to_string(),
                Rec {
                    phase: *phase,
                    wall: 0.0,
                    cpu: None,
                    resource: None,
                },
            )
        })
        .collect()
}

#[test]
fn trial_names_regressions_and_dropped_tests() {
    let base = outcomes(&[
        ("a", Phase::Pass),
        ("b", Phase::Pass),
        ("c", Phase::Fail),
        ("d", Phase::Pass),
    ]);
    let hidden = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail), ("c", Phase::Fail)]);
    let t = trial_report(Some(&base), Some(&hidden), "");
    assert!(t.started);
    assert_eq!(
        t.regressions,
        v(&["b", "d"]),
        "b fails, d is no longer collected"
    );
    assert_eq!(t.failed, 2);
    assert_eq!(t.tests, 3);
    assert!(!t.passed());
}

#[test]
fn confirmation_keeps_only_tests_that_fail_again() {
    // a passes on re-run (flaky), b fails again, c skips, d is gone.
    let rerun = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail), ("c", Phase::Skip)]);
    assert_eq!(
        still_failing(&v(&["a", "b", "c", "d"]), &rerun),
        v(&["b", "c", "d"])
    );
}

#[test]
fn trial_empty_run_after_usage_error_is_not_started() {
    let base = outcomes(&[("a", Phase::Pass)]);
    let err = "pytest.main(): error: unrecognized arguments: -n --dist\n";
    let t = trial_report(Some(&base), Some(&Outcomes::new()), err);
    assert!(!t.started);
    assert!(t.error.unwrap().contains("unrecognized arguments"));
    // No baseline, but pytest said so.
    assert!(!trial_report(None, Some(&Outcomes::new()), err).started);
    // pytest's own messages are uppercase or CamelCase.
    for err in [
        "ERROR: Missing required plugins: pytest-xdist\n",
        "PluginValidationError: unknown hook 'pytest_configure_node'\n",
    ] {
        assert!(
            !trial_report(None, Some(&Outcomes::new()), err).started,
            "{err}"
        );
    }
    // A genuinely empty selection with no error is a (vacuous) pass.
    assert!(trial_report(None, Some(&Outcomes::new()), "").passed());
}

#[test]
fn trial_without_baseline_counts_failures_only() {
    let hidden = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail)]);
    let t = trial_report(None, Some(&hidden), "");
    assert!(t.passed(), "no baseline, nothing to call a regression");
    assert!(!t.compared);
    assert_eq!(t.failed, 1);
}

#[test]
fn baseline_that_never_started_is_a_failure() {
    let err = "ERROR: usage: pytest [options]\npytest: error: unrecognized arguments: --foo\n";
    let empty = Outcomes::new();
    let ran = outcomes(&[("a", Phase::Pass)]);
    assert!(baseline_failure(true, None, "").is_some());
    let e = baseline_failure(true, Some(&empty), err).unwrap();
    assert!(e.contains("unrecognized arguments: --foo"));
    // An empty selection with no error, or a run with tests, is a baseline.
    assert!(baseline_failure(true, Some(&empty), "").is_none());
    assert!(baseline_failure(true, Some(&ran), err).is_none());
    // Not installed: there is no baseline to fail.
    assert!(baseline_failure(false, None, err).is_none());
}

#[test]
fn trial_with_failed_baseline_does_not_pass() {
    let hidden = outcomes(&[("a", Phase::Pass), ("b", Phase::Fail)]);
    let mut t = trial_report(None, Some(&hidden), "");
    t.baseline_error = Some("ERROR: unrecognized arguments: --foo".into());
    assert!(t.started && !t.passed());
    let (mut sink, cap) = Sink::captured();
    render_trial(&t, &mut sink);
    let out = cap.out();
    assert!(
        out.contains("did not start with pytest-xdist loaded"),
        "{out}"
    );
    assert!(out.contains("unrecognized arguments: --foo"), "{out}");
    assert!(!out.contains("isn't installed"), "{out}");
}

#[test]
fn trial_session_that_never_started_keeps_stderr_tail() {
    let err =
        "noise\n\nERROR: usage: pytest [options]\npytest: error: unrecognized arguments: -n\n";
    let t = trial_report(None, None, err);
    assert!(!t.started && !t.passed());
    let e = t.error.unwrap();
    assert!(e.contains("unrecognized arguments: -n"));
    assert_eq!(stderr_tail(err, 2).lines().count(), 2);
}

#[test]
fn doc_envelope_and_trial_shape() {
    let doc = XdistRemovalDoc {
        findings: scan_addopts(&v(&["-n", "4"]), "pytest.ini addopts", None),
        meta: MigrateMeta {
            kind: "xdist-removal-check".into(),
            runner: "rstest".into(),
            schema: 1,
        },
        ready: false,
        trial: None,
        xdist_version: Some("3.6.1".into()),
    };
    let j = serde_json::to_value(&doc).unwrap();
    assert_eq!(j["meta"]["kind"], "xdist-removal-check");
    assert_eq!(j["findings"][0]["location"], "pytest.ini addopts");
    assert!(j["trial"].is_null());
    let t = serde_json::to_value(TrialReport {
        started: true,
        ..TrialReport::default()
    })
    .unwrap();
    assert_eq!(
        t,
        serde_json::json!({
            "compared": false,
            "failed": 0,
            "flaky": [],
            "regressions": [],
            "started": true,
            "tests": 0
        })
    );
}
