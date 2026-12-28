use super::refuse_matrix_flags;
use clap::Parser;

fn cli(extra: &[&str]) -> crate::cli::Cli {
    let mut argv = vec!["rstest", "--python", "3.10,3.12"];
    argv.extend_from_slice(extra);
    crate::cli::Cli::parse_from(argv)
}

#[test]
fn refuses_flags_a_child_cannot_honor_and_allows_shard() {
    assert!(refuse_matrix_flags(&cli(&[])).is_ok());
    assert!(refuse_matrix_flags(&cli(&["--shard", "1/2"])).is_ok());
    for (argv, want) in [
        (&["--output", "json"][..], "--output json/tap"),
        (&["--output", "tap"][..], "--output json/tap"),
        (&["--watch"][..], "--watch"),
        (&["--debug"][..], "--debug"),
        (&["--cache-push"][..], "--cache-pull/--cache-push"),
        (&["--since-green"][..], "--since-green"),
        (&["--budget", "5m"][..], "--budget"),
    ] {
        let err = refuse_matrix_flags(&cli(argv)).unwrap_err().to_string();
        assert!(err.starts_with(want), "{argv:?}: {err}");
        assert!(err.contains("with a --python list"), "{err}");
    }
}
