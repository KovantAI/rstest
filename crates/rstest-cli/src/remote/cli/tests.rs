use super::super::pull;
use super::*;
use crate::reporting::sink::Sink;

#[test]
fn real_runner_spawn_failure_is_an_err() {
    // A program that can't resolve => spawn fails => Err (reserved for the
    // spawn itself, distinct from a non-zero exit).
    let r = RealRunner;
    let bogus = "rstest-definitely-not-a-real-binary-xyz".to_string();
    assert!(r.run(&bogus, &[], None).is_err());
}

#[test]
fn real_runner_program_exists_probes_path() {
    // Walks every PATH entry (and, on Windows, every PATHEXT suffix) and
    // finds no match for a bogus name. Avoids mutating the process-global
    // PATH, which would race the rest of the parallel suite.
    let r = RealRunner;
    assert!(
        !r.program_exists("rstest-definitely-not-a-real-binary-xyz"),
        "a missing program must not resolve"
    );
}

#[test]
fn program_extensions_bare_name_on_unix() {
    // Non-Windows: a single empty suffix, so `aws` probes exactly `aws`.
    let exts = program_extensions();
    assert!(exts.contains(&String::new()));
    #[cfg(not(windows))]
    assert_eq!(exts.len(), 1);
}

// ---- CliTransport (s3:// / gs://) --------------------------------------

use std::cell::RefCell;

/// A stubbed cloud CLI: `programs` are the binaries that "exist"; `handler`
/// maps each (program, args, stdin) to a canned `CliOutput`; `calls`
/// records every invocation for assertions.
type StubHandler = Box<dyn Fn(&str, &[String], Option<&[u8]>) -> CliOutput>;
type StubCall = (String, Vec<String>, Option<Vec<u8>>);
struct StubRunner {
    programs: Vec<String>,
    handler: StubHandler,
    calls: RefCell<Vec<StubCall>>,
}
impl StubRunner {
    fn new(
        programs: &[&str],
        handler: impl Fn(&str, &[String], Option<&[u8]>) -> CliOutput + 'static,
    ) -> Box<Self> {
        Box::new(StubRunner {
            programs: programs.iter().map(|s| s.to_string()).collect(),
            handler: Box::new(handler),
            calls: RefCell::new(Vec::new()),
        })
    }
}
impl CommandRunner for StubRunner {
    fn run(&self, program: &str, args: &[String], stdin: Option<&[u8]>) -> Result<CliOutput> {
        self.calls
            .borrow_mut()
            .push((program.into(), args.to_vec(), stdin.map(|b| b.to_vec())));
        Ok((self.handler)(program, args, stdin))
    }
    fn program_exists(&self, program: &str) -> bool {
        self.programs.iter().any(|p| p == program)
    }
}
fn ok_out(stdout: &[u8]) -> CliOutput {
    CliOutput {
        success: true,
        stdout: stdout.to_vec(),
        stderr: String::new(),
    }
}
fn err_out(stderr: &str) -> CliOutput {
    CliOutput {
        success: false,
        stdout: Vec::new(),
        stderr: stderr.into(),
    }
}

#[test]
fn pull_fails_on_transport_error_but_skips_missing_and_corrupt() {
    // A listed segment's read outcome drives pull: a transport/auth error
    // must fail the pull (no silent partial baseline); a `None` (pruned by a
    // concurrent compaction mid-pull) or a corrupt blob is skipped.
    enum Mode {
        Err,
        None,
        Corrupt,
    }
    struct Stub(Mode);
    impl Transport for Stub {
        fn list_segment_ids(&self) -> Result<Vec<String>> {
            Ok(vec!["s1".into()])
        }
        fn read_segment(&self, _id: &str) -> Result<Option<Vec<u8>>> {
            match self.0 {
                Mode::Err => anyhow::bail!("boom-network"),
                Mode::None => Ok(None),
                Mode::Corrupt => Ok(Some(b"{ not json".to_vec())),
            }
        }
        fn read_base(&self) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn write_segment(&self, _: &str, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn write_base(&self, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn delete_segment(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }
    assert!(pull(&Stub(Mode::Err), &mut Sink::captured().0).is_err());
    assert!(pull(&Stub(Mode::None), &mut Sink::captured().0).is_ok());
    assert!(pull(&Stub(Mode::Corrupt), &mut Sink::captured().0).is_ok());
}

#[test]
fn not_found_detection_ignores_connectivity_and_auth() {
    // Genuine object-absent messages across the three CLIs.
    assert!(looks_like_not_found(
        "fatal error: An error occurred (NoSuchKey)"
    ));
    assert!(looks_like_not_found("CommandException: No URLs matched"));
    assert!(looks_like_not_found("the object does not exist"));
    // Connectivity / auth / permission failures are NOT "missing object",
    // even when the text happens to contain a not-found-ish phrase.
    assert!(!looks_like_not_found(
        "Could not connect to the endpoint URL"
    ));
    assert!(!looks_like_not_found("Unable to locate credentials"));
    assert!(!looks_like_not_found("An error occurred (AccessDenied)"));
    assert!(!looks_like_not_found(
        "could not resolve host: bucket not found"
    ));
}

#[test]
fn cli_aws_list_parses_ls_columns() {
    // `aws s3 ls` prints date/time/size/name columns; only seg-*.json
    // basenames survive the filter.
    let out = "2024-01-01 12:00:00        42 seg-run1-1of2.json\n\
                   2024-01-01 12:00:01        42 seg-run1-2of2.json\n\
                                              PRE nested/\n";
    let t = CliTransport::for_remote_with(
        "s3://bucket/prefix",
        StubRunner::new(&["aws"], move |_p, args, _| {
            assert_eq!(args, &["s3", "ls", "s3://bucket/prefix/segments/"]);
            ok_out(out.as_bytes())
        }),
    )
    .unwrap();
    let mut ids = t.list_segment_ids().unwrap();
    ids.sort();
    assert_eq!(ids, vec!["run1-1of2".to_string(), "run1-2of2".to_string()]);
}

#[test]
fn cli_gcloud_list_parses_full_urls() {
    let out = "gs://bucket/p/segments/seg-a.json\n\
                   gs://bucket/p/segments/seg-b.json\n";
    let t = CliTransport::for_remote_with(
        "gs://bucket/p/",
        StubRunner::new(&["gcloud"], move |p, args, _| {
            assert_eq!(p, "gcloud");
            assert_eq!(args, &["storage", "ls", "gs://bucket/p/segments/"]);
            ok_out(out.as_bytes())
        }),
    )
    .unwrap();
    let mut ids = t.list_segment_ids().unwrap();
    ids.sort();
    assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn cli_list_empty_prefix_is_not_an_error() {
    // aws `s3 ls` of an absent prefix: non-zero exit, empty stderr.
    let t = CliTransport::for_remote_with(
        "s3://bucket/p",
        StubRunner::new(&["aws"], |_, _, _| err_out("")),
    )
    .unwrap();
    assert!(t.list_segment_ids().unwrap().is_empty());
}

#[test]
fn cli_list_real_error_surfaces() {
    let t = CliTransport::for_remote_with(
        "s3://bucket/p",
        StubRunner::new(&["aws"], |_, _, _| {
            err_out("An error occurred (AccessDenied) when calling ListObjects")
        }),
    )
    .unwrap();
    assert!(t.list_segment_ids().is_err());
}

#[test]
fn cli_read_base_missing_is_none() {
    let t = CliTransport::for_remote_with(
        "s3://bucket/p",
        StubRunner::new(&["aws"], |_, _, _| {
            err_out("fatal error: An error occurred (NoSuchKey)")
        }),
    )
    .unwrap();
    assert_eq!(t.read_base().unwrap(), None);
}

#[test]
fn cli_read_base_real_error_surfaces() {
    let t = CliTransport::for_remote_with(
        "s3://bucket/p",
        StubRunner::new(&["aws"], |_, _, _| err_out("Unable to locate credentials")),
    )
    .unwrap();
    assert!(t.read_base().is_err());
}

#[test]
fn cli_write_segment_feeds_stdin_and_builds_url() {
    let t = CliTransport::for_remote_with(
        "s3://bucket/p",
        StubRunner::new(&["aws"], |_, args, stdin| {
            assert_eq!(
                args,
                &["s3", "cp", "-", "s3://bucket/p/segments/seg-x.json"]
            );
            assert_eq!(stdin, Some(b"payload".as_ref()));
            ok_out(b"")
        }),
    )
    .unwrap();
    t.write_segment("x", b"payload").unwrap();
}

#[test]
fn cli_gs_prefers_gcloud_then_falls_back_to_gsutil() {
    // gcloud present -> gcloud; only gsutil present -> gsutil verbs (no
    // "storage" subcommand); neither -> a clear error.
    let g = CliTransport::for_remote_with(
        "gs://b/p",
        StubRunner::new(&["gcloud", "gsutil"], |_, _, _| ok_out(b"")),
    )
    .unwrap();
    assert_eq!(g.program(), "gcloud");

    let s = CliTransport::for_remote_with(
        "gs://b/p",
        StubRunner::new(&["gsutil"], |_, args, _| {
            assert_eq!(args, &["cat", "gs://b/p/base.json"]);
            err_out("no url matched")
        }),
    )
    .unwrap();
    assert_eq!(s.program(), "gsutil");
    assert_eq!(s.read_base().unwrap(), None);

    assert!(
        CliTransport::for_remote_with("gs://b/p", StubRunner::new(&[], |_, _, _| ok_out(b"")))
            .is_err()
    );
}

#[test]
fn cli_delete_tolerates_missing() {
    let t = CliTransport::for_remote_with(
        "s3://b/p",
        StubRunner::new(&["aws"], |_, args, _| {
            assert_eq!(args, &["s3", "rm", "s3://b/p/segments/seg-x.json"]);
            err_out("delete failed: does not exist")
        }),
    )
    .unwrap();
    assert!(t.delete_segment("x").is_ok());
}

// ---- RealRunner (real subprocess) --------------------------------------

#[test]
fn program_extensions_include_bare_name() {
    // Every platform tries the bare name; Windows also tries PATHEXT
    // suffixes so `aws` matches `aws.exe` / `gcloud.cmd`.
    let exts = program_extensions();
    assert!(exts.iter().any(|e| e.is_empty()), "bare name always tried");
    if cfg!(windows) {
        assert!(exts.len() > 1, "windows adds PATHEXT candidates");
    } else {
        assert_eq!(exts, vec![String::new()]);
    }
}

#[cfg(unix)]
#[test]
fn real_runner_runs_program_feeds_stdin_and_probes_path() {
    // Resolves programs through PATH, which a sibling test may be shimming.
    let _held = crate::test_env::lock();
    let r = RealRunner;
    // program_exists: a shell is always on PATH, a nonsense name is not.
    assert!(r.program_exists("sh"));
    assert!(!r.program_exists("rstest-no-such-binary-xyz"));
    // `cat` echoes stdin to stdout (exercises the stdin-piped branch).
    let out = r.run("cat", &[], Some(b"hello")).unwrap();
    assert!(out.success);
    assert_eq!(out.stdout, b"hello");
    // A missing program is an Err from the spawn itself.
    assert!(r.run("rstest-no-such-binary-xyz", &[], None).is_err());
}

// ---- CliTransport construction + gcloud/gsutil verbs -------------------

#[test]
fn cli_for_remote_wrapper_and_construction_errors() {
    // for_remote wraps RealRunner; result depends on whether `aws` is on
    // PATH, but either way the wrapper body runs.
    let _ = CliTransport::for_remote("s3://bucket/p");
    // s3:// without the aws CLI => a clear error.
    assert!(
        CliTransport::for_remote_with("s3://b/p", StubRunner::new(&[], |_, _, _| ok_out(b"")))
            .is_err()
    );
    // A scheme CliTransport doesn't handle => defensive bail.
    assert!(CliTransport::for_remote_with(
        "ftp://x",
        StubRunner::new(&["aws"], |_, _, _| ok_out(b""))
    )
    .is_err());
}

#[test]
fn cli_gcloud_read_write_delete_verbs() {
    let t = CliTransport::for_remote_with(
        "gs://b/p",
        StubRunner::new(&["gcloud"], |_, args, _| {
            match args.get(1).map(String::as_str) {
                Some("cat") => ok_out(b"{}"),
                Some("cp") | Some("rm") => ok_out(b""),
                _ => err_out("unexpected"),
            }
        }),
    )
    .unwrap();
    // storage cat -> Found -> Some / read_segment bytes.
    assert_eq!(t.read_base().unwrap(), Some(b"{}".to_vec()));
    assert_eq!(t.read_segment("x").unwrap(), Some(b"{}".to_vec()));
    // storage cp - <url> for both base and segment.
    t.write_base(b"{}").unwrap();
    t.write_segment("x", b"data").unwrap();
    // storage rm <url>.
    t.delete_segment("x").unwrap();
}

#[test]
fn cli_read_segment_missing_is_none() {
    // A not-found stderr maps a read to Missing -> Ok(None), so a puller can
    // tell a segment pruned mid-pull from a real transport error.
    let t = CliTransport::for_remote_with(
        "gs://b/p",
        StubRunner::new(&["gcloud"], |_, _, _| err_out("not found")),
    )
    .unwrap();
    assert_eq!(t.read_segment("gone").unwrap(), None);
    // A real (non not-found) failure is still an error.
    let hard = CliTransport::for_remote_with(
        "gs://b/p",
        StubRunner::new(&["gcloud"], |_, _, _| {
            err_out("Unable to locate credentials")
        }),
    )
    .unwrap();
    assert!(hard.read_segment("gone").is_err());
}

#[test]
fn cli_gsutil_list_write_delete_verbs() {
    let t = CliTransport::for_remote_with(
        "gs://b/p",
        StubRunner::new(&["gsutil"], |_, args, _| {
            match args.first().map(String::as_str) {
                Some("ls") => ok_out(b"gs://b/p/segments/seg-z.json\n"),
                Some("cp") | Some("rm") => ok_out(b""),
                _ => err_out("unexpected"),
            }
        }),
    )
    .unwrap();
    assert_eq!(t.program(), "gsutil");
    assert_eq!(t.list_segment_ids().unwrap(), vec!["z".to_string()]);
    t.write_segment("z", b"d").unwrap();
    t.delete_segment("z").unwrap();
}

#[test]
fn cli_write_and_delete_failures_surface() {
    // A real (non not-found) failure on write or delete is an error.
    let t = CliTransport::for_remote_with(
        "s3://b/p",
        StubRunner::new(&["aws"], |_, _, _| {
            err_out("An error occurred (AccessDenied)")
        }),
    )
    .unwrap();
    assert!(t.write_segment("x", b"d").is_err());
    assert!(t.delete_segment("x").is_err());
}
