"""Composite actions under .github/actions/ hold the toolchain pins the
workflows share, so the pin check must read them too."""

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import check_workflow_pins


def _repo(tmp_path, action):
    wf = tmp_path / ".github" / "workflows"
    wf.mkdir(parents=True)
    (wf / "ci.yml").write_text(
        "permissions:\n  contents: read\njobs:\n  x:\n    steps:\n"
        "      - uses: ./.github/actions/dev-setup\n"
    )
    act = tmp_path / ".github" / "actions" / "dev-setup"
    act.mkdir(parents=True)
    (act / "action.yml").write_text(action)
    return wf


def test_unpinned_uses_in_a_composite_action_fails(tmp_path, monkeypatch, capsys):
    wf = _repo(tmp_path, "runs:\n  steps:\n    - uses: actions/setup-python@v7\n")
    monkeypatch.setattr(sys, "argv", ["x", str(wf)])
    assert check_workflow_pins.main() == 1
    assert "dev-setup/action.yml:3: action not SHA-pinned" in capsys.readouterr().out


def test_pinned_composite_action_needs_no_permissions_block(tmp_path, monkeypatch):
    sha = "6d4fd22b20465ccc0f7354476588e8df7c9ca0e0"
    wf = _repo(tmp_path, f"runs:\n  steps:\n    - uses: actions/setup-python@{sha}\n")
    monkeypatch.setattr(sys, "argv", ["x", str(wf)])
    assert check_workflow_pins.main() == 0


def test_wheel_path_with_a_variable_in_a_script_fails(tmp_path, monkeypatch, capsys):
    """Scorecard drops words like `"$work"/wheel/*.whl`, so the install reads
    as unpinned; a literal path passes."""
    wf = _repo(tmp_path, "runs:\n")
    script = tmp_path / ".github" / "scripts" / "check.sh"
    script.parent.mkdir()
    monkeypatch.setattr(sys, "argv", ["x", str(wf)])

    script.write_text('pip install -q --no-deps "$work"/wheel/*.whl\n')
    assert check_workflow_pins.main() == 1
    assert "check.sh:1: unpinned pip package" in capsys.readouterr().out

    script.write_text("pip install -q --no-deps ../wheel/*.whl\n")
    assert check_workflow_pins.main() == 0
