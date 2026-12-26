"""A just-finalized artifact can be missing from the run's artifact listing for
a moment, so the smoke job's journal download must retry, but not forever."""

import os
import subprocess
import textwrap
from pathlib import Path

import pytest

SMOKE = Path(__file__).parents[1] / "workflows" / "action-smoke.yml"


def _script():
    text = SMOKE.read_text(encoding="utf-8")
    _, found, rest = text.partition("- name: download the journal\n")
    assert found, "the replay-upload job has no retrying download step"
    lines = rest.partition("        run: |\n")[2].splitlines()
    end = next(i for i, ln in enumerate(lines) if ln and not ln.startswith(" " * 10))
    return textwrap.dedent("\n".join(lines[:end]))


@pytest.mark.parametrize(("misses", "ok"), [(0, True), (2, True), (99, False)])
def test_journal_download_retries_a_late_artifact(tmp_path, misses, ok):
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
