use super::{
    build_run_meta, validate_regress_ratio, warn_cov_only_in_addopts, warn_doctor_gate_passthrough,
    write_run_reports, GateVerdicts,
};
use crate::reporting::report::Run;
use std::time::Instant;

fn utf8(buf: Vec<u8>) -> String {
    String::from_utf8(buf).unwrap()
}

/// Each gate on its own, so the fold is checked per field.
fn each_breach() -> Vec<(&'static str, GateVerdicts)> {
    let none = GateVerdicts::default();
    vec![
        (
            "coverage",
            GateVerdicts {
                coverage: true,
                ..none
            },
        ),
        (
            "diff_coverage",
            GateVerdicts {
                diff_coverage: true,
                ..none
            },
        ),
        (
            "doctor",
            GateVerdicts {
                doctor: true,
                ..none
            },
        ),
        (
            "leaks",
            GateVerdicts {
                leaks: true,
                ..none
            },
        ),
        (
            "durations_regress",
            GateVerdicts {
                durations_regress: true,
                ..none
            },
        ),
        (
            "stress",
            GateVerdicts {
                stress: true,
                ..none
            },
        ),
    ]
}

#[test]
fn build_run_meta_passes_through_fields() {
    let m = build_run_meta(Instant::now(), 7, 1_700_000_000, 4);
    assert_eq!(m.exitstatus, 7);
    assert_eq!(m.workers, 4);
    assert_eq!(m.started_at_epoch, 1_700_000_000);
    assert!(m.duration_seconds >= 0.0);
    assert!(!m.argv.is_empty());
}

#[test]
fn write_run_reports_writes_requested_formats_only() {
    let run = Run::default();
    let meta = build_run_meta(Instant::now(), 0, 1_700_000_000, 2);
    let base = std::env::temp_dir().join(format!("rstest-reports-{}", std::process::id()));
    let xml = base.with_extension("xml");
    let html = base.with_extension("html");

    // Neither requested => no files, no error.
    write_run_reports(None, None, &run, 1.0, &meta, &mut Default::default()).unwrap();
    assert!(!xml.exists() && !html.exists());

    // Both requested => both written.
    write_run_reports(
        Some(&xml),
        Some(&html),
        &run,
        1.0,
        &meta,
        &mut Default::default(),
    )
    .unwrap();
    assert!(xml.exists(), "junit report not written");
    assert!(html.exists(), "html report not written");

    let _ = std::fs::remove_file(&xml);
    let _ = std::fs::remove_file(&html);
}

#[test]
fn warn_cov_only_in_addopts_fires_only_in_the_pool_without_cli_cov() {
    let warns = |cli, eff, pooled| {
        let mut buf = Vec::new();
        warn_cov_only_in_addopts(&mut buf, cli, eff, pooled);
        !buf.is_empty()
    };
    assert!(warns(false, true, true));
    // --cov on the command line: rstest combines and reports.
    assert!(!warns(true, true, true));
    // In-process session: pytest-cov reports on its own.
    assert!(!warns(false, true, false));
    assert!(!warns(false, false, true));
}

#[test]
fn warn_doctor_gate_passthrough_fires_only_when_gated_and_passthrough() {
    // Gate set + passthrough: the one case that warns.
    let mut buf = Vec::new();
    warn_doctor_gate_passthrough(&mut buf, false, true);
    assert!(utf8(buf).contains("--doctor-fail-on is ignored under -s/--pdb/--co"));
    // No gate, or not passthrough => silent.
    let mut buf = Vec::new();
    warn_doctor_gate_passthrough(&mut buf, true, true);
    assert!(buf.is_empty());
    let mut buf = Vec::new();
    warn_doctor_gate_passthrough(&mut buf, false, false);
    assert!(buf.is_empty());
}

#[test]
fn validate_regress_ratio_requires_greater_than_one() {
    assert!(validate_regress_ratio(1.5).is_ok());
    // 1.0 and below are rejected (a regression must be strictly slower).
    assert!(validate_regress_ratio(1.0).is_err());
    assert!(validate_regress_ratio(0.5).is_err());
    let err = validate_regress_ratio(0.9).unwrap_err().to_string();
    assert!(err.contains("must be > 1.0"), "got {err}");
}

#[test]
fn gate_verdicts_each_breach_turns_a_green_run_red() {
    for (name, v) in each_breach() {
        assert_eq!(v.exit_code(0), 1, "{name}");
    }
}

#[test]
fn gate_verdicts_never_rewrite_a_red_run() {
    // Failed tests, interrupted, internal error, usage error, nothing
    // collected, and anything else non-zero pass through as they were.
    let all = GateVerdicts {
        coverage: true,
        diff_coverage: true,
        doctor: true,
        leaks: true,
        durations_regress: true,
        stress: true,
    };
    for base in [1, 2, 3, 4, 5, 137, -1] {
        assert_eq!(all.exit_code(base), base, "all breached, base {base}");
        assert_eq!(
            GateVerdicts::default().exit_code(base),
            base,
            "none, base {base}"
        );
        for (name, v) in each_breach() {
            assert_eq!(v.exit_code(base), base, "{name}, base {base}");
        }
    }
    assert_eq!(all.exit_code(0), 1);
}

#[test]
fn gate_verdicts_without_a_breach_keep_a_green_run() {
    assert_eq!(GateVerdicts::default().exit_code(0), 0);
}
