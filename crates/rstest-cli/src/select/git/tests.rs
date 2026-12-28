use super::{
    changed_files_from_git, changed_line_ranges, changed_new_lines, detect_ci_base, nonempty,
    parse_diff_hunks, parse_hunk_new_range, parse_hunk_old_range, suspects, CiBase, FileChange,
};
use crate::test_env::{self, Held};
use std::path::{Path, PathBuf};

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Takes the held lock: it spawns `git`, which resolves through PATH that
/// a sibling test may be shimming.
fn init_repo(_held: &Held, name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("rstest-git-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    git(&d, &["init", "-q"]);
    git(&d, &["config", "user.email", "t@example.com"]);
    git(&d, &["config", "user.name", "t"]);
    git(&d, &["config", "commit.gpgsign", "false"]);
    d
}

fn write(dir: &Path, rel: &str, body: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

#[test]
fn ci_base_priority_and_gitlab_target_branch() {
    let held = test_env::lock();
    let keys = [
        "GITHUB_BASE_REF",
        "CI_MERGE_REQUEST_DIFF_BASE_SHA",
        "CI_MERGE_REQUEST_TARGET_BRANCH_NAME",
        "BUILDKITE_PULL_REQUEST_BASE_BRANCH",
    ];
    // Declared first, so dropped last: restores the real CI env after the
    // per-step guards below have unwound.
    let _cleared: Vec<_> = keys
        .iter()
        .map(|k| test_env::remove_var(&held, k))
        .collect();

    // Nothing set off-CI.
    assert!(detect_ci_base().is_none());

    // GitLab MR without the exact SHA falls to the target-branch name.
    let _branch = test_env::set_var(&held, "CI_MERGE_REQUEST_TARGET_BRANCH_NAME", "main");
    assert_eq!(
        detect_ci_base(),
        Some(CiBase::Branch {
            name: "main".into(),
            env: "CI_MERGE_REQUEST_TARGET_BRANCH_NAME",
        })
    );

    // The exact diff-base SHA wins over the branch name.
    let _sha = test_env::set_var(&held, "CI_MERGE_REQUEST_DIFF_BASE_SHA", "abc123");
    assert!(matches!(detect_ci_base(), Some(CiBase::Sha { .. })));

    // GITHUB_BASE_REF has top priority.
    let _gh = test_env::set_var(&held, "GITHUB_BASE_REF", "trunk");
    assert_eq!(
        detect_ci_base(),
        Some(CiBase::Branch {
            name: "trunk".into(),
            env: "GITHUB_BASE_REF",
        })
    );
}

#[test]
fn nonempty_rejects_empty_and_literal_false() {
    let held = test_env::lock();
    let key = "RSTEST_TEST_NONEMPTY";
    let _g = test_env::set_var(&held, key, "");
    assert_eq!(nonempty(key), None);
    let _g = test_env::set_var(&held, key, "false");
    assert_eq!(nonempty(key), None);
    let _g = test_env::set_var(&held, key, "main");
    assert_eq!(nonempty(key).as_deref(), Some("main"));
}

#[test]
fn changed_files_bails_on_unknown_rev() {
    let held = test_env::lock();
    let repo = init_repo(&held, "files-bail");
    write(&repo, "a.py", "x = 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let _cwd = test_env::set_cwd(&held, &repo);
    let err = changed_files_from_git(Path::new("."), Some("no-such-ref-xyz")).unwrap_err();
    assert!(err.to_string().contains("git diff"), "{err}");
}

#[test]
fn changed_line_ranges_bails_on_unknown_rev() {
    let held = test_env::lock();
    let repo = init_repo(&held, "lines-bail");
    write(&repo, "a.py", "x = 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let _cwd = test_env::set_cwd(&held, &repo);
    let err = changed_line_ranges(Path::new("."), Some("no-such-ref-xyz")).unwrap_err();
    assert!(err.to_string().contains("git diff -U0"), "{err}");
}

/// Absolute path to the real `git`, resolved once. Takes the held lock so
/// the first lookup can't see a sibling test's shim on PATH and mistake it
/// for git.
#[cfg(unix)]
fn real_git(_held: &Held) -> PathBuf {
    static REAL: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    REAL.get_or_init(|| {
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            let cand = dir.join("git");
            if cand.is_file() {
                return cand;
            }
        }
        panic!("no git on PATH");
    })
    .clone()
}

/// A `bin/` dir holding a `git` shim that exits non-zero for any invocation
/// whose argv contains `fail_arg`, and otherwise execs the real git. Used to
/// force a SPECIFIC git subcommand to fail while its siblings still succeed.
#[cfg(unix)]
fn shim_git(held: &Held, dir: &Path, fail_arg: &str) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let git = bin.join("git");
    let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = \"{fail_arg}\" ]; then\n    echo \"shim: forced failure on {fail_arg}\" >&2\n    exit 1\n  fi\ndone\nexec \"{real}\" \"$@\"\n",
            real = real_git(held).display(),
        );
    crate::test_env::write_executable(&git, &script);
    bin
}

#[cfg(unix)]
#[test]
fn bails_when_ls_files_fails_after_diff_succeeds() {
    let held = test_env::lock();
    let repo = init_repo(&held, "lsfiles-fail");
    write(&repo, "a.py", "x = 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let _cwd = test_env::set_cwd(&held, &repo);
    let bin = shim_git(&held, &repo, "ls-files");
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let _path = test_env::set_var(&held, "PATH", &path);

    // diff succeeds (real git), ls-files is forced to fail.
    let e1 = changed_files_from_git(Path::new("."), None).unwrap_err();
    // both diffs succeed, ls-files (the 3rd command) is forced to fail.
    let e2 = changed_line_ranges(Path::new("."), None).unwrap_err();

    assert!(e1.to_string().contains("git ls-files --others"), "{e1}");
    assert!(e2.to_string().contains("git ls-files --others"), "{e2}");
}

#[cfg(unix)]
#[test]
fn changed_line_ranges_bails_when_name_only_diff_fails() {
    let held = test_env::lock();
    let repo = init_repo(&held, "nameonly-fail");
    write(&repo, "a.py", "x = 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let _cwd = test_env::set_cwd(&held, &repo);
    let bin = shim_git(&held, &repo, "--name-only");
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let _path = test_env::set_var(&held, "PATH", &path);

    // diff -U0 succeeds; the follow-up `diff --name-only` is forced to fail.
    let err = changed_line_ranges(Path::new("."), None).unwrap_err();

    assert!(err.to_string().contains("git diff --name-only"), "{err}");
}

#[test]
fn changed_files_and_ranges_over_a_real_repo() {
    let held = test_env::lock();
    let repo = init_repo(&held, "real");
    write(&repo, "a.py", "def a():\n    return 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    // Modify a tracked file, add an untracked one, plus artifacts that must
    // be filtered out (is_selectable_path).
    write(&repo, "a.py", "def a():\n    return 2\n");
    write(&repo, "b.py", "def b():\n    return 3\n");
    write(&repo, ".coverage", "junk\n");
    write(&repo, "htmlcov/index.html", "<html>\n");

    let _cwd = test_env::set_cwd(&held, &repo);

    let files = changed_files_from_git(Path::new("."), None).unwrap();
    assert!(files.contains(&PathBuf::from("a.py")), "{files:?}");
    assert!(files.contains(&PathBuf::from("b.py")), "{files:?}");
    assert!(!files.contains(&PathBuf::from(".coverage")), "{files:?}");
    assert!(!files.iter().any(|f| f.starts_with("htmlcov")), "{files:?}");

    let ranges = changed_line_ranges(Path::new("."), None).unwrap();
    // Tracked modification: an old-side range recorded.
    let a = ranges.get(Path::new("a.py")).expect("a.py present");
    assert!(!a.old_ranges.is_empty(), "{a:?}");
    // Untracked file: all-new code, no old-side lines.
    let b = ranges.get(Path::new("b.py")).expect("b.py present");
    assert!(b.has_new_code && b.old_ranges.is_empty(), "{b:?}");
    assert!(!ranges.contains_key(Path::new(".coverage")), "{ranges:?}");
}

/// R30: the parsed diff must not depend on the user's git config. A
/// mnemonic `w/` prefix, forced color or an external diff tool used to
/// yield no hunks, so `--cov-diff-fail-under` scored nothing.
#[cfg(unix)]
#[test]
fn diff_parsing_ignores_user_git_config() {
    let held = test_env::lock();
    let repo = init_repo(&held, "hostile-config");
    write(&repo, "a.py", "a = 1\nb = 2\nc = 3\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    write(&repo, "a.py", "a = 1\nb = 20\nc = 3\n");
    git(&repo, &["config", "diff.mnemonicPrefix", "true"]);
    git(&repo, &["config", "color.ui", "always"]);
    git(&repo, &["config", "diff.external", "echo"]);
    let _cwd = test_env::set_cwd(&held, &repo);

    let ranges = changed_line_ranges(Path::new("."), None).unwrap();
    let a = ranges.get(Path::new("a.py")).expect("a.py present");
    assert_eq!(a.old_ranges, [(2, 2)], "{ranges:?}");
    let lines = changed_new_lines(None).unwrap();
    assert_eq!(lines.get(Path::new("a.py")), Some(&vec![2u32]), "{lines:?}");
    let files = changed_files_from_git(Path::new("."), None).unwrap();
    assert_eq!(files, [PathBuf::from("a.py")], "{files:?}");
}

#[test]
fn changed_paths_are_relative_to_dir_not_the_cwd() {
    // Started from a subdirectory: paths must still be relative to (and
    // cover all of) the project dir, not the cwd subtree. A project below
    // the git toplevel (monorepo child) sees only its own subtree.
    let held = test_env::lock();
    let repo = init_repo(&held, "subdir");
    write(&repo, "q/mod.py", "x = 1\n");
    write(&repo, "tests/test_q.py", "import q.mod\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    write(&repo, "q/mod.py", "x = 2\n");
    write(&repo, "q/new.py", "y = 1\n");
    let _cwd = test_env::set_cwd(&held, &repo.join("tests"));

    let want = vec![PathBuf::from("q/mod.py"), PathBuf::from("q/new.py")];
    assert_eq!(changed_files_from_git(&repo, None).unwrap(), want);
    let ranges = changed_line_ranges(&repo, None).unwrap();
    assert_eq!(ranges.keys().cloned().collect::<Vec<_>>(), want);

    let sub = vec![PathBuf::from("mod.py"), PathBuf::from("new.py")];
    assert_eq!(changed_files_from_git(&repo.join("q"), None).unwrap(), sub);
    let ranges = changed_line_ranges(&repo.join("q"), None).unwrap();
    assert_eq!(ranges.keys().cloned().collect::<Vec<_>>(), sub);
    assert!(changed_files_from_git(&repo.join("tests"), None)
        .unwrap()
        .is_empty());
}

#[test]
fn a_staged_rename_lists_the_old_path_too() {
    // With rename detection the old path vanishes from the diff, and with
    // it every importer of the old module. Both sides must be listed.
    let held = test_env::lock();
    let repo = init_repo(&held, "rename");
    write(&repo, "pkg/gone.py", "def h():\n    return 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    git(&repo, &["mv", "pkg/gone.py", "pkg/moved.py"]);
    let _cwd = test_env::set_cwd(&held, &repo);

    let files = changed_files_from_git(Path::new("."), None).unwrap();
    assert!(files.contains(&PathBuf::from("pkg/gone.py")), "{files:?}");
    assert!(files.contains(&PathBuf::from("pkg/moved.py")), "{files:?}");
    let ranges = changed_line_ranges(Path::new("."), None).unwrap();
    let old = ranges.get(Path::new("pkg/gone.py")).expect("old side");
    assert!(old.has_new_code, "{old:?}");
    let new = ranges.get(Path::new("pkg/moved.py")).expect("new side");
    assert!(new.has_new_code, "{new:?}");
}

#[test]
fn changed_new_lines_bails_on_unknown_rev() {
    let held = test_env::lock();
    let repo = init_repo(&held, "newlines-bail");
    write(&repo, "a.py", "x = 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let _cwd = test_env::set_cwd(&held, &repo);
    let err = changed_new_lines(Some("no-such-ref-xyz")).unwrap_err();
    assert!(err.to_string().contains("git diff -U0"), "{err}");
}

#[test]
fn changed_new_lines_over_a_real_repo() {
    let held = test_env::lock();
    let repo = init_repo(&held, "newlines-real");
    write(&repo, "a.py", "a = 1\nb = 2\nc = 3\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    // Modify line 2 (b) and append a new line 4 (d).
    write(&repo, "a.py", "a = 1\nb = 20\nc = 3\nd = 4\n");
    // A brand-new file, staged so `git diff HEAD` reports it (untracked
    // files never appear in `git diff`).
    write(&repo, "b.py", "e = 5\nf = 6\n");
    git(&repo, &["add", "b.py"]);

    let _cwd = test_env::set_cwd(&held, &repo);

    let map = changed_new_lines(None).unwrap();
    // Modified file: new-side line 2 (changed) and line 4 (added).
    assert_eq!(map.get(Path::new("a.py")), Some(&vec![2u32, 4]), "{map:?}");
    // New file: every line is new-side.
    assert_eq!(map.get(Path::new("b.py")), Some(&vec![1u32, 2]), "{map:?}");
}

#[test]
fn changed_new_lines_empty_when_nothing_changed() {
    let held = test_env::lock();
    let repo = init_repo(&held, "newlines-empty");
    write(&repo, "a.py", "x = 1\n");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let _cwd = test_env::set_cwd(&held, &repo);
    assert!(changed_new_lines(None).unwrap().is_empty());
}

#[test]
fn hunk_old_range_parsing() {
    // modification: old lines 1..2 changed
    assert_eq!(parse_hunk_old_range("@@ -1,2 +3,4 @@"), Some(Some((1, 2))));
    // single old line (no count)
    assert_eq!(
        parse_hunk_old_range("@@ -5 +5 @@ def foo():"),
        Some(Some((5, 5)))
    );
    // pure insertion (-a,0): no old-side lines
    assert_eq!(parse_hunk_old_range("@@ -0,0 +1,3 @@"), Some(None));
    // deletion: old lines 10..12 removed
    assert_eq!(
        parse_hunk_old_range("@@ -10,3 +9,0 @@"),
        Some(Some((10, 12)))
    );
}

#[test]
fn parse_hunk_new_range_reads_added_lines() {
    // `+c,d` -> (start=c, count=d).
    assert_eq!(parse_hunk_new_range("@@ -1,2 +3,4 @@"), Some((3, 4)));
    // `+c` with no count -> single line.
    assert_eq!(parse_hunk_new_range("@@ -5 +5 @@ def foo():"), Some((5, 1)));
    // Pure deletion `+c,0` -> no new-side lines.
    assert_eq!(parse_hunk_new_range("@@ -10,3 +9,0 @@"), None);
    // A brand-new file's hunk (`-0,0 +1,3`).
    assert_eq!(parse_hunk_new_range("@@ -0,0 +1,3 @@"), Some((1, 3)));
}

#[test]
fn diff_hunks_use_old_side_and_flag_insertions() {
    // Line 2 modified (old-side (2,2)); two lines inserted after b (-10,0
    // => pure insertion => has_new_code, no old range).
    let diff = "\
diff --git a/pkg/mod.py b/pkg/mod.py
index e69..abc 100644
--- a/pkg/mod.py
+++ b/pkg/mod.py
@@ -2 +2 @@ def a():
-    return 1
+    return 2
@@ -10,0 +11,2 @@ def b():
+    x = 1
+    return x
";
    let hunks = parse_diff_hunks(diff);
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].0, "pkg/mod.py");
    assert_eq!(
        hunks[0].1,
        FileChange {
            old_ranges: vec![(2, 2)],
            has_new_code: true
        }
    );
}

#[test]
fn diff_hunks_deletions_kept_dev_null_dropped() {
    let diff = "\
diff --git a/gone.py b/gone.py
--- a/gone.py
+++ /dev/null
@@ -1,3 +0,0 @@
-a
-b
-c
diff --git a/keep.py b/keep.py
--- a/keep.py
+++ b/keep.py
@@ -5,2 +5,0 @@
-old
-lines
";
    // gone.py -> /dev/null is dropped; keep.py deleted old lines 5..6, which
    // had coverage, so it's kept for an old-side index lookup.
    let hunks = parse_diff_hunks(diff);
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].0, "keep.py");
    assert_eq!(
        hunks[0].1,
        FileChange {
            old_ranges: vec![(5, 6)],
            has_new_code: false
        }
    );
}

#[test]
fn diff_hunks_unparseable_header_is_ignored() {
    // A malformed `@@` header (no `-old` token) parses to None and is
    // silently ignored - the file is still tracked, just with no old range.
    // The trailing real hunk proves parsing recovers afterwards.
    let diff = "\
diff --git a/pkg/mod.py b/pkg/mod.py
--- a/pkg/mod.py
+++ b/pkg/mod.py
@@ +3 @@ garbage header
@@ -7,2 +7,2 @@ def f():
-old
+new
";
    let hunks = parse_diff_hunks(diff);
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].0, "pkg/mod.py");
    // Only the well-formed second hunk contributed an old-side range.
    assert_eq!(hunks[0].1.old_ranges, vec![(7, 8)]);
}

#[test]
fn diff_hunks_content_line_starting_with_plusplus_is_not_a_header() {
    // Source line "++x" (e.g. a C-ish idiom, or literal text) shows up as
    // "+++x" under -U0. Inside a hunk body it must NOT be read as a "+++ "
    // file header - the file stays pkg/mod.py, its one old line is recorded.
    let diff = "\
diff --git a/pkg/mod.py b/pkg/mod.py
--- a/pkg/mod.py
+++ b/pkg/mod.py
@@ -3 +3,2 @@ def f():
-    old
+++ not_a_file
+    new
";
    let hunks = parse_diff_hunks(diff);
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].0, "pkg/mod.py");
    assert_eq!(
        hunks[0].1,
        FileChange {
            old_ranges: vec![(3, 3)],
            has_new_code: false
        }
    );
}

#[test]
fn suspects_parse_git_log_and_tolerate_git_errors() {
    let git = |args: &[&str]| -> anyhow::Result<String> {
        assert_eq!(args, ["log", "--format=%h%x1f%an%x1f%s", "aaa..bbb"]);
        Ok("bbb\x1fAda\x1ffix: a \x1f in subject\nccc\x1fBo\x1finit\n".into())
    };
    let cs = suspects("aaa", "bbb", git).unwrap();
    assert_eq!(cs.len(), 2);
    // A dirty run's commit still resolves.
    assert_eq!(suspects("aaa-dirty", "bbb-dirty", git).unwrap().len(), 2);
    assert_eq!((cs[0].sha.as_str(), cs[0].author.as_str()), ("bbb", "Ada"));
    assert_eq!(cs[0].subject, "fix: a \x1f in subject");
    assert_eq!(cs[1].subject, "init");
    // Unknown commit (shallow clone, CI-only sha): None, not an error.
    assert!(suspects("a", "b", |_| anyhow::bail!("bad revision")).is_none());
    // Same commit: an empty range.
    assert!(suspects("a", "a", |_| Ok(String::new()))
        .unwrap()
        .is_empty());
}
