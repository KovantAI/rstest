use std::cell::RefCell;
use std::path::Path;

use super::*;
use crate::remote::cli::CliOutput;

/// A fake `gh`: `artifacts` answers the listing; a download writes
/// `latest.json` (holding `payload`) into the `-D` dir. Every call is kept.
pub(crate) struct FakeGh {
    pub artifacts: Vec<&'static str>,
    pub payload: Vec<u8>,
    /// File the fake download writes the payload to.
    pub payload_name: &'static str,
    /// Further files holding the same payload.
    pub more_files: Vec<&'static str>,
    pub fail_list: bool,
    pub calls: RefCell<Vec<Vec<String>>>,
}

impl FakeGh {
    pub fn new(artifacts: &[&'static str]) -> Self {
        FakeGh {
            artifacts: artifacts.to_vec(),
            payload: b"{}".to_vec(),
            payload_name: "latest.json",
            more_files: vec![],
            fail_list: false,
            calls: RefCell::new(Vec::new()),
        }
    }
}

impl CommandRunner for FakeGh {
    fn run(&self, program: &str, args: &[String], _: Option<&[u8]>) -> Result<CliOutput> {
        assert_eq!(program, "gh");
        self.calls.borrow_mut().push(args.to_vec());
        let ok = |stdout: Vec<u8>| CliOutput {
            success: true,
            stdout,
            stderr: String::new(),
        };
        if args[0] == "api" {
            if self.fail_list {
                return Ok(CliOutput {
                    success: false,
                    stdout: vec![],
                    stderr: "HTTP 404: Not Found\n".into(),
                });
            }
            return Ok(ok(self.artifacts.join("\n").into_bytes()));
        }
        let dir = &args[args.iter().position(|a| a == "-D").unwrap() + 1];
        std::fs::create_dir_all(dir).unwrap();
        for name in self.more_files.iter().chain([&self.payload_name]) {
            std::fs::write(Path::new(dir).join(name), &self.payload).unwrap();
        }
        Ok(ok(vec![]))
    }
    fn program_exists(&self, program: &str) -> bool {
        program == "gh"
    }
}

#[test]
fn parse_run_takes_an_id_or_a_run_url() {
    let id = |s: &str| parse_run(s).unwrap();
    assert_eq!(
        id(" 123 "),
        Run {
            repo: None,
            id: "123".into()
        }
    );
    for url in [
        "https://github.com/o/r/actions/runs/123",
        "https://github.com/o/r/actions/runs/123/job/456",
        "https://github.com/o/r/actions/runs/123/attempts/2",
        "https://github.com/o/r/actions/runs/123?pr=9",
        "github.com/o/r/actions/runs/123",
    ] {
        assert_eq!(
            id(url),
            Run {
                repo: Some("o/r".into()),
                id: "123".into()
            },
            "{url}"
        );
    }
    for bad in [
        "",
        "12a",
        "https://github.com/o/r/pull/5",
        "https://github.com/o/r/actions/runs/",
        "https://gitlab.com/o/r/actions/runs/1",
    ] {
        assert!(parse_run(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn list_and_download_scope_to_the_url_repo_or_the_checkout() {
    let gh = FakeGh::new(&["a", "b"]);
    let url = parse_run("https://github.com/o/r/actions/runs/7").unwrap();
    assert_eq!(list_artifacts(&gh, &url).unwrap(), ["a", "b"]);
    let dest = std::env::temp_dir().join(format!("rstest-gh-{}", std::process::id()));
    download_artifact(&gh, &url, "a", &dest).unwrap();
    // A bare id leaves the repo to gh: the `{owner}/{repo}` placeholder, no -R.
    let bare = parse_run("7").unwrap();
    list_artifacts(&gh, &bare).unwrap();
    download_artifact(&gh, &bare, "a", &dest).unwrap();
    let calls = gh.calls.borrow();
    assert!(calls[0].contains(&"repos/o/r/actions/runs/7/artifacts".to_string()));
    assert!(calls[0].contains(&"--paginate".to_string()));
    assert_eq!(calls[1][calls[1].len() - 2..], ["-R", "o/r"]);
    assert!(calls[2].contains(&"repos/{owner}/{repo}/actions/runs/7/artifacts".to_string()));
    assert!(!calls[3].contains(&"-R".to_string()));
    let _ = std::fs::remove_dir_all(&dest);
}

#[test]
fn a_failed_listing_or_missing_gh_is_an_error() {
    let mut gh = FakeGh::new(&[]);
    gh.fail_list = true;
    let err = list_artifacts(&gh, &parse_run("7").unwrap()).unwrap_err();
    assert!(format!("{err}").contains("HTTP 404"), "{err}");

    struct NoGh;
    impl CommandRunner for NoGh {
        fn run(&self, _: &str, _: &[String], _: Option<&[u8]>) -> Result<CliOutput> {
            unreachable!("no spawn without gh")
        }
        fn program_exists(&self, _: &str) -> bool {
            false
        }
    }
    let err = list_artifacts(&NoGh, &parse_run("7").unwrap()).unwrap_err();
    assert!(format!("{err}").contains("`gh` CLI"), "{err}");
}
