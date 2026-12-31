#!/usr/bin/env bash
# Install an rstest sdist the way a user on a platform without a wheel does,
# and run it. Used by ci.yml and release.yml.
#
# Usage: .github/scripts/check_sdist.sh target/wheels/rstest-*.tar.gz
set -euo pipefail

if [ $# -ne 1 ] || [ ! -f "$1" ]; then
  echo "usage: $0 <one sdist .tar.gz>" >&2
  exit 2
fi
sdist="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
repo="$(cd "$(dirname "$0")/../.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# Runtime deps come hash-pinned from uv.lock; `pip check` below confirms they
# satisfy what the sdist declares.
(cd "$repo" && uv export -q --frozen --no-dev --no-emit-project -o "$work/requirements.txt")

# rust-toolchain.toml is not in the sdist, so users compile with their own
# Rust. Build with the oldest one Cargo.toml promises.
msrv="$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' "$repo/Cargo.toml")"
rustup toolchain install "$msrv" --profile minimal
export RUSTUP_TOOLCHAIN="$msrv"

# Everything from here runs outside the checkout, so the repo can't stand in
# for a file missing from the sdist.
mkdir "$work/suite"
cd "$work/suite"
python3 -m venv "$work/venv"
export VIRTUAL_ENV="$work/venv" PATH="$work/venv/bin:$PATH"
pip install -q --require-hashes -r "$work/requirements.txt"
pip wheel -q --no-deps -w "$work/wheel" "$sdist"
# Literal path (cwd is $work/suite): Scorecard reads a variable here as unpinned.
pip install -q --no-deps ../wheel/*.whl
pip check

printf 'def test_one():\n    assert 1\n\n\ndef test_two():\n    assert 2\n' > test_smoke.py
rstest test_smoke.py -n 2
# The skills are compiled in from plugins/, outside the crate.
rstest install-skills
test -n "$(find . -name SKILL.md)"
