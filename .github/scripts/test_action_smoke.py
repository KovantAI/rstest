"""Regression tests for the action smoke workflow and the action it runs."""

import os
import subprocess
import textwrap
from pathlib import Path

import pytest

SMOKE = Path(__file__).parents[1] / "workflows" / "action-smoke.yml"
ACTION = Path(__file__).parents[1] / "actions" / "rstest" / "action.yml"


def _script():
    text = SMOKE.read_text(encoding="utf-8")
    _, found, rest = text.partition("- name: download the journal\n")
    assert found, "the replay-upload job has no retrying download step"
    lines = rest.partition("        run: |\n")[2].splitlines()
    end = next(i for i, ln in enumerate(lines) if ln and not ln.startswith(" " * 10))
    return textwrap.dedent("\n".join(lines[:end]))


@pytest.mark.parametrize(("misses", "ok"), [(0, True), (2, True), (99, False)])
def test_journal_download_retries_a_late_artifact(tmp_path, misses, ok):
    """A just-finalized artifact can be missing from the run's artifact listing
    for a moment, so the download must retry, but not forever."""
    fakes = {
        "gh": f'echo "$@" >> calls\n[ "$(wc -l < calls)" -gt {misses} ]\n',
        "sleep": "exit 0\n",
    }
    for name, body in fakes.items():
        (tmp_path / name).write_text("#!/bin/sh\n" + body)
        (tmp_path / name).chmod(0o755)
    env = {
        "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}",
        "GITHUB_RUN_ID": "1",
        "GITHUB_REPOSITORY": "o/r",
    }
    proc = subprocess.run(["bash", "-e", "-c", _script()], cwd=tmp_path, env=env, timeout=30)
    calls = (tmp_path / "calls").read_text().splitlines()
    assert (proc.returncode == 0) is ok
    assert "rstest-replay-replay-upload" in calls[0]
    if ok:
        assert len(calls) == misses + 1


def test_uploads_from_dot_dirs_include_hidden_files():
    """upload-artifact skips dot-directories by default, uploading nothing."""
    steps = ACTION.read_text(encoding="utf-8").split("\n    - name: ")
    hidden = [
        s
        for s in steps
        if "uses: actions/upload-artifact@" in s
        and "/."
        in s.partition("\n        path: ")[2].partition("\n        include-hidden-files")[0]
    ]
    assert {s.splitlines()[0] for s in hidden} >= {"Push cache segment", "Upload replay journal"}
    bad = [s.splitlines()[0] for s in hidden if "\n        include-hidden-files: true" not in s]
    assert not bad, f"these steps upload nothing: {bad}"


def test_replay_upload_covers_a_failing_stress_round():
    """`rstest replay --ci` replays stress.json when the artifact has one. A
    sharded run journals nothing else, so shards upload too, each by its name."""
    step = ACTION.read_text(encoding="utf-8").partition("- name: Upload replay journal\n")[2]
    step = step.partition("\n    - name: ")[0]
    for name in ("latest.json", "stress.json"):
        assert f"/.rstest_cache/replay/{name}\n" in step
    assert "inputs.shard == ''" not in step
    assert "format('-shard-{0}', inputs.shard)" in step


def test_cold_start_job_does_not_warm_from_main():
    """Runs on main upload segments, so warming from main is not a cold start."""
    job = SMOKE.read_text(encoding="utf-8").partition("\n  artifact-backend:\n")[2]
    step = job.partition("        id: cold\n")[2].partition("\n      - ")[0]
    branch = step.partition("warm-from-branch: ")[2].partition("\n")[0]
    assert branch not in ("", "main")
