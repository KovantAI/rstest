use super::super::{Outcomes, Phase, Rec};
use super::*;

fn rec(phase: Phase) -> Rec {
    Rec {
        phase,
        wall: 0.0,
        cpu: None,
        resource: None,
    }
}

#[test]
fn partition_splits_by_verdict_kind() {
    let verdicts = vec![
        ("z.py::iso".to_string(), Verdict::Isolation),
        ("a.py::order".to_string(), Verdict::OrderDependency),
        ("m.py::wall".to_string(), Verdict::WallClock),
        ("f.py::flake".to_string(), Verdict::IntrinsicFlake),
        ("b.py::bug".to_string(), Verdict::NotParallel),
        ("q.py::gone".to_string(), Verdict::Inconclusive),
        ("r.py::race".to_string(), Verdict::Race),
    ];
    let Buckets {
        serial,
        order,
        intrinsic,
        inconclusive,
        preexisting,
        ..
    } = partition(&verdicts);
    // serial-fixable sorted by nodeid.
    assert_eq!(
        serial.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        ["m.py::wall", "r.py::race", "z.py::iso"]
    );
    // Order-dependent tests need their file kept together (loadfile);
    // serial would run them apart from the siblings they depend on.
    assert_eq!(order, ["a.py::order"]);
    assert_eq!(intrinsic, ["f.py::flake"]);
    // Inconclusive is never a serial candidate: there is no evidence it
    // passes serially.
    assert_eq!(inconclusive, ["q.py::gone"]);
    assert_eq!(preexisting, 1);
}

#[test]
fn serial_conftest_block_is_pasteable() {
    let block = serial_conftest_block(&["tests/test_a.py::test_x".to_string()]);
    assert!(block.contains("import pytest"));
    assert!(block.contains("\"tests/test_a.py::test_x\","));
    assert!(block.contains("item.add_marker(pytest.mark.serial)"));
    assert!(block.contains("if item.nodeid in _RSTEST_SERIAL:"));
    // Top-level statements start at column 0 so the block is valid Python
    // when pasted or written to a file verbatim.
    assert!(block.starts_with("import pytest\n"));
    assert!(block.contains("\n_RSTEST_SERIAL = {\n"));
    assert!(block.contains("\ndef pytest_collection_modifyitems(items):\n"));
}

#[test]
fn serial_conftest_block_quotes_nodeids_as_python_literals() {
    // Rust `{:?}` would write the combining accent as `\u{301}` and the
    // bell as `\u{7}`, both invalid Python escapes.
    let block = serial_conftest_block(&["t.py::test[e\u{301}\"q\\\u{7}]".to_string()]);
    assert!(!block.contains("\\u{"));
    assert!(block.contains("    \"t.py::test[e\u{301}\\\"q\\\\\\u0007]\",\n"));
}

#[test]
fn indent_pads_non_empty_lines_only() {
    assert_eq!(indent("a\n\n  b\n", "    "), "    a\n\n      b");
}

#[test]
fn merge_worst_keeps_a_failure_from_any_run() {
    let mut acc = Outcomes::new();
    merge_worst(&mut acc, [("t".to_string(), rec(Phase::Pass))].into());
    // A later run's failure overrides the earlier pass (probabilistic flake).
    merge_worst(&mut acc, [("t".to_string(), rec(Phase::Fail))].into());
    assert!(matches!(acc["t"].phase, Phase::Fail));
    // A pass never downgrades an existing failure.
    merge_worst(&mut acc, [("t".to_string(), rec(Phase::Pass))].into());
    assert!(matches!(acc["t"].phase, Phase::Fail));
}

#[test]
fn audit_doc_has_versioned_envelope_and_fix_list() {
    let b = Buckets {
        serial: vec![("a.py::iso".to_string(), Verdict::Isolation)],
        order: vec!["o.py::order".to_string()],
        intrinsic: vec!["f.py::flake".to_string()],
        inconclusive: vec!["q.py::gone".to_string()],
        preexisting: 2,
        resources: Default::default(),
    };
    let doc = serde_json::to_value(audit_doc(10, &b)).unwrap();
    assert_eq!(doc["ran"], true);
    assert_eq!(doc["inconclusive"][0], "q.py::gone");
    assert_eq!(doc["order_dependent"][0], "o.py::order");
    assert_eq!(doc["meta"]["kind"], "audit");
    assert_eq!(doc["meta"]["schema"], 1);
    assert_eq!(doc["parallel_safe"], false);
    assert_eq!(doc["tests"], 10);
    assert_eq!(doc["serial_candidates"][0]["nodeid"], "a.py::iso");
    assert_eq!(
        doc["serial_candidates"][0]["verdict"],
        Verdict::Isolation.title()
    );
    assert_eq!(doc["intrinsic_flakes"][0], "f.py::flake");
    assert_eq!(doc["preexisting_failures"], 2);
    assert!(doc["serial_conftest"]
        .as_str()
        .unwrap()
        .contains("a.py::iso"));
}

#[test]
fn inconclusive_alone_is_not_parallel_safe() {
    let b = partition(&[("q.py::gone".to_string(), Verdict::Inconclusive)]);
    assert!(!b.parallel_safe());
}

#[test]
fn order_dependency_fails_the_gate_but_is_not_a_serial_candidate() {
    let b = partition(&[("o.py::order".to_string(), Verdict::OrderDependency)]);
    assert!(b.serial.is_empty());
    assert!(!b.parallel_safe());
}

fn ids(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}_{i}.py::t")).collect()
}

fn render(tests: usize, b: &Buckets) -> (i32, String) {
    let (mut sink, cap) = Sink::captured();
    let code = report(tests, b, &mut sink);
    (code, cap.out())
}

#[test]
fn report_names_the_shared_resource_and_its_fixture() {
    let mut b = partition(&[
        ("a.py::server".to_string(), Verdict::Isolation),
        ("a.py::other".to_string(), Verdict::Isolation),
    ]);
    b.resources
        .insert("a.py::server".into(), crate::migrate::Resource::Port);
    let (code, out) = render(2, &b);
    assert_eq!(code, 1);
    let hint = crate::migrate::Resource::Port.hint();
    assert!(
        out.contains(&format!(
            "    a.py::server   [ISOLATION / CO-LOCATION]\n      CAUSE: {hint}"
        )),
        "{out}"
    );
    assert!(
        !out.contains("a.py::other   [ISOLATION / CO-LOCATION]\n      CAUSE"),
        "{out}"
    );
    // Listed once among the underlying fixes.
    assert_eq!(out.matches(&format!("    {hint}\n")).count(), 1, "{out}");
    // The JSON fix-list carries the specific fix for that test only.
    let doc = serde_json::to_value(audit_doc(2, &b)).unwrap();
    let fixes: Vec<&str> = doc["serial_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["fix"].as_str().unwrap())
        .collect();
    assert_eq!(fixes, [Verdict::Isolation.advice().1, hint]);
}

#[test]
fn report_parallel_safe_exits_zero_and_notes_preexisting() {
    let b = partition(&[("b.py::bug".to_string(), Verdict::NotParallel)]);
    let (code, out) = render(3, &b);
    assert_eq!(code, 0);
    // Of 3 audited tests 1 fails at -n 0: "all 2 that pass there", not 3.
    assert!(out.contains("parallel-safe: all 2 tests"), "{out}");
    assert!(out.contains("1 test(s) already fail at -n 0"), "{out}");
    assert!(!out.contains("not listed"), "{out}");
}

#[test]
fn report_serial_candidates_print_fix_list_and_one_fix_per_verdict() {
    let b = partition(&[
        ("z.py::iso".to_string(), Verdict::Isolation),
        ("y.py::iso".to_string(), Verdict::Isolation),
        ("m.py::wall".to_string(), Verdict::WallClock),
    ]);
    let (code, out) = render(5, &b);
    assert_eq!(code, 1);
    assert!(
        out.contains("3 test(s) pass serially but fail in parallel"),
        "{out}"
    );
    assert!(
        out.contains("    z.py::iso   [ISOLATION / CO-LOCATION]"),
        "{out}"
    );
    assert!(
        out.contains("    m.py::wall   [WALL-CLOCK / LOAD-SENSITIVE]"),
        "{out}"
    );
    // The conftest block is indented for the terminal.
    assert!(out.contains("    _RSTEST_SERIAL = {\n"), "{out}");
    assert!(
        out.contains("already defines pytest_collection_modifyitems"),
        "{out}"
    );
    assert!(out.contains("Serial is a STOPGAP"), "{out}");
    // Two isolation tests, but the fix for that verdict prints once.
    let iso_fix = format!(
        "    {}: {}",
        Verdict::Isolation.title(),
        Verdict::Isolation.advice().1
    );
    assert_eq!(out.matches(&iso_fix).count(), 1, "{out}");
    assert!(out.contains(&format!(
        "    {}: {}",
        Verdict::WallClock.title(),
        Verdict::WallClock.advice().1
    )));
    assert!(!out.contains("ORDER DEPENDENCY"), "{out}");
    assert!(!out.contains("INCONCLUSIVE"), "{out}");
}

#[test]
fn report_truncates_long_order_and_inconclusive_lists() {
    let b = Buckets {
        serial: Vec::new(),
        order: ids("o", 9),
        intrinsic: Vec::new(),
        inconclusive: ids("q", 10),
        preexisting: 2,
        resources: Default::default(),
    };
    let (code, out) = render(30, &b);
    assert_eq!(code, 1);
    assert!(out.contains("9 test(s) have an ORDER DEPENDENCY:"), "{out}");
    assert!(out.contains("    o_7.py::t\n"), "{out}");
    assert!(!out.contains("o_8.py::t"), "{out}");
    assert!(out.contains("    … and 1 more"), "{out}");
    assert!(out.contains(&format!("  Fix: {}", Verdict::OrderDependency.advice().1)));
    assert!(out.contains("10 test(s) are INCONCLUSIVE"), "{out}");
    assert!(out.contains("    q_7.py::t\n"), "{out}");
    assert!(!out.contains("q_8.py::t"), "{out}");
    assert!(out.contains("    … and 2 more"), "{out}");
    assert!(out.contains(&format!("  Fix: {}", Verdict::Inconclusive.advice().1)));
    assert!(out.contains("2 test(s) already fail at -n 0") && out.contains("not listed"));
    // No serial candidates: no fix-list.
    assert!(!out.contains("_RSTEST_SERIAL"), "{out}");
}

#[test]
fn report_short_lists_have_no_more_tail() {
    let b = Buckets {
        serial: Vec::new(),
        order: ids("o", 8),
        intrinsic: ids("f", 8),
        inconclusive: ids("q", 8),
        preexisting: 0,
        resources: Default::default(),
    };
    let (code, out) = render(24, &b);
    assert_eq!(code, 1);
    assert!(out.contains("o_7.py::t") && out.contains("f_7.py::t") && out.contains("q_7.py::t"));
    assert!(!out.contains("more"), "{out}");
    assert!(!out.contains("pre-existing"), "{out}");
}

#[test]
fn not_run_doc_says_it_did_not_run() {
    let doc = serde_json::to_value(not_run_doc()).unwrap();
    assert_eq!(doc["meta"]["kind"], "audit");
    assert_eq!(doc["ran"], false);
    assert_eq!(doc["parallel_safe"], false);
}
