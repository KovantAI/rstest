//! Guards for the interpreter probe the end-to-end tests share
//! (`tests/common`), and for the CI wiring that keeps those tests running.
//! They used to skip silently whenever PYTHONPATH was unset or CI ran
//! `cargo test` before installing pytest, so a regression there would hide
//! every test behind it.

use std::path::Path;

mod common;

#[test]
fn worker_dir_is_the_repo_python_package_root() {
    assert!(
        common::worker_dir().join("rstest_worker").is_dir(),
        "{} has no rstest_worker",
        common::worker_dir().display()
    );
}

#[test]
fn probe_puts_the_worker_dir_first_and_keeps_existing_entries() {
    let worker = common::worker_dir();
    let alone: Vec<_> = std::env::split_paths(&common::pythonpath_with_worker(None)).collect();
    assert_eq!(alone, vec![worker.clone()]);

    let existing = std::env::join_paths(["/a", "/b"]).unwrap();
    let joined: Vec<_> =
        std::env::split_paths(&common::pythonpath_with_worker(Some(existing))).collect();
    assert_eq!(joined, vec![worker, "/a".into(), "/b".into()]);
}

#[test]
fn probe_imports_the_worker_without_an_ambient_pythonpath() {
    // The regression: `import rstest_worker` failed unless the caller had
    // set PYTHONPATH, so the interrupt and replay tests skipped in CI.
    let Some(py) = common::python("pytest, msgpack") else {
        return;
    };
    assert!(common::importable_with(&py, "pytest, rstest_worker", None));
}

#[test]
#[cfg(windows)]
fn the_e2e_tests_skip_on_windows_even_with_pytest_installed() {
    // The regression: once CI installed pytest before `cargo test`, the
    // runner's `python3` passed the probe and the POSIX-only bisect tests ran
    // (and failed) on Windows.
    assert_eq!(common::pytest_env("pytest"), None);
    assert_eq!(common::python("pytest"), None);
}

#[test]
fn a_missing_python_skips_when_not_required() {
    assert_eq!(common::skip_or_fail::<()>(false, "no python"), None);
}

#[test]
#[should_panic(expected = "RSTEST_TEST_REQUIRE=1 but no python")]
fn a_missing_python_fails_when_required() {
    let _: Option<()> = common::skip_or_fail(true, "no python");
}

/// `text` with CRLF line endings folded to LF: a Windows checkout gets
/// `ci.yml` with CRLF, and the step markers below are LF-only.
fn lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// The text of the named step in `workflow`, from its `- name:` line to the
/// next step.
fn step<'a>(workflow: &'a str, name: &str) -> (usize, &'a str) {
    let marker = format!("- name: {name}\n");
    let start = workflow
        .find(&marker)
        .unwrap_or_else(|| panic!("ci.yml has no step `{name}`"));
    let rest = &workflow[start + marker.len()..];
    let end = rest.find("\n      - ").unwrap_or(rest.len());
    (start, &rest[..end])
}

#[test]
fn step_finds_a_step_in_a_crlf_checkout() {
    // The regression: on Windows git checks `ci.yml` out with CRLF, so the
    // `- name: X\n` marker never matched and the CI-contract test panicked.
    let crlf =
        "steps:\r\n      - name: a\r\n        run: x\r\n      - name: b\r\n        run: y\r\n";
    let workflow = lf(crlf);
    let (_, a) = step(&workflow, "a");
    assert_eq!(a, "        run: x");
}

#[test]
fn ci_installs_python_deps_before_cargo_test_and_requires_them() {
    let ci = lf(&std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/ci.yml"),
    )
    .expect("read ci.yml"));

    // The shared dev-setup action installs the dev group (pytest, msgpack)
    // when asked to.
    let action = lf(&std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/actions/dev-setup/action.yml"),
    )
    .expect("read dev-setup/action.yml"));
    let (_, install) = step(&action, "install python dev deps");
    assert!(install.contains("--only-group dev"), "{install}");
    assert!(
        install.contains("if: inputs.dev-deps == 'true'"),
        "{install}"
    );

    // Rust tests job: dev-setup with the dev group runs before `cargo test`,
    // which then refuses to skip on Linux and macOS.
    let rust = job(&ci, "rust-tests");
    dev_setup_with_deps_before(rust, "cargo test");
    let test = step(rust, "cargo test").1;
    assert!(
        test.contains("RSTEST_TEST_REQUIRE: ${{ matrix.os != 'windows-latest' && '1' || '' }}"),
        "{test}"
    );

    // Coverage job: same contract for its instrumented `cargo test`.
    let coverage = job(&ci, "coverage");
    dev_setup_with_deps_before(coverage, "collect rust unit coverage");
    let cov = step(coverage, "collect rust unit coverage").1;
    assert!(cov.contains("RSTEST_TEST_REQUIRE: \"1\""), "{cov}");
}

/// The text of the job keyed `name` in `workflow`, up to the next job.
fn job<'a>(workflow: &'a str, name: &str) -> &'a str {
    let marker = format!("\n  {name}:\n");
    let start = workflow
        .find(&marker)
        .unwrap_or_else(|| panic!("ci.yml has no job `{name}`"))
        + marker.len();
    let rest = &workflow[start..];
    let end = rest
        .match_indices("\n  ")
        .find(|(i, _)| !rest[i + 3..].starts_with(' '))
        .map_or(rest.len(), |(i, _)| i);
    &rest[..end]
}

/// Asserts `job` runs dev-setup with `dev-deps: "true"` before step `name`.
fn dev_setup_with_deps_before(job: &str, name: &str) {
    let setup_at = job
        .find("- uses: ./.github/actions/dev-setup\n")
        .expect("job does not use dev-setup");
    let (step_at, _) = step(job, name);
    assert!(setup_at < step_at, "deps must be installed before {name}");
    assert!(
        job[setup_at..step_at].contains("dev-deps: \"true\""),
        "dev-setup before {name} does not install the dev group"
    );
}

#[test]
fn ci_type_checks_the_worker_with_the_packages_its_tests_import() {
    // The regression: the worker imports pytest-order lazily, and the unit
    // test step installed it but the ty step did not, so ty failed with
    // `unresolved-import` (and flagged a `ty: ignore` as unused).
    let ci = lf(&std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/ci.yml"),
    )
    .expect("read ci.yml"));
    let (_, ty) = step(&ci, "ty (type check worker)");
    let (_, tests) = step(&ci, "worker unit tests (with coverage)");
    let pins = tests
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|w| w[0] == "--with")
        .map(|w| w[1].to_string())
        .collect::<Vec<_>>();
    assert!(
        pins.iter().any(|p| p.starts_with("pytest-order==")),
        "{tests}"
    );
    for pin in pins.iter().filter(|p| !p.starts_with("pytest-cov==")) {
        assert!(
            ty.contains(&format!("--with {pin} ")),
            "ty step lacks {pin}: {ty}"
        );
    }
}
