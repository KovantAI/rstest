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


def test_release_cargo_step_must_name_its_toolchain(tmp_path):
    release = Path(__file__).parents[1] / "workflows" / "release.yml"
    assert check_workflow_pins.check_release_toolchain(release) == []

    # The v0.18.0 workflow: the same file without the override.
    old = tmp_path / "release.yml"
    old.write_text(release.read_text().replace("RUSTUP_TOOLCHAIN: stable", ""))
    errors = check_workflow_pins.check_release_toolchain(old)
    assert len(errors) == 1
    assert "rust SBOM" in errors[0]
