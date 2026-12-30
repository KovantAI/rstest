# Installation

Install rstest from PyPI with pip:

```console
$ pip install rstest
```

Or add it as a dev dependency with your project tool:

```console
$ uv add --dev rstest           # uv
$ poetry add --group dev rstest # Poetry
$ pdm add -dG test rstest       # PDM
```

Install rstest into the **same environment as your test dependencies**:
workers run your tests in that interpreter (see
[Which Python does rstest use?](#which-python-does-rstest-use)). A
`pipx` or `uv tool` install is not a substitute
([why](#tool-install)).

## Verify your install

From your project root, with one test file (`test_ok.py`) present:

```console
$ rstest --version
rstest 0.17.0
$ rstest --co -q   # list tests without running them
test_ok.py::test_ok

1 test collected in 0.00s
```

In an empty folder the same `rstest --co -q` prints `no tests collected` and
exits with code 5. That is expected: the install works, there is just nothing
to run yet.

To uninstall, run `pip uninstall rstest` (or your tool's `remove`) and
delete `.rstest_cache/`.

## Requirements

- Python **3.10 or newer** in the environment whose tests you run. This
  matches the supported CPython line: 3.9 reached end-of-life in October
  2025 and no longer receives security fixes, so rstest tracks 3.10+.
- macOS on Apple silicon (arm64), Linux, or Windows. On a platform without a
  wheel, Intel (x86_64) Macs included, `pip install rstest` compiles the
  source distribution, which needs [Rust 1.91 or newer](#from-source). Intel
  Macs are not tested in CI. Windows (x86_64 and arm64) is gated in CI on every commit;
  install notes, platform differences and validation level are in
  [Running on Windows](../guides/windows.md#install).

rstest installs its own runtime dependencies (`msgpack`, `pluggy`,
`iniconfig`, `packaging`, `pygments`, plus `exceptiongroup` and `tomli` on
Python 3.10 and `colorama` on Windows). It does **not** require pytest to be
installed (it is not a dependency, so installing rstest never installs or
upgrades pytest), and it does not conflict with an installed pytest either: the
vendored pytest core lives inside the `rstest_worker` package and never
touches your `pytest` installation. The exceptions are
[`rstest try`](../reference/cli-commands.md#try),
[`rstest evaluate`](../reference/cli-commands.md#evaluate) and
[`rstest plugin-check`](../reference/cli-commands.md#plugin-check): they run a
plain-pytest baseline, so they need `python -m pytest` to work in the project
environment.

The wheel ships a single `rstest` binary (the Rust orchestrator), the
`rstest_worker` Python package, and the vendored pytest core.

First run erroring? See [Troubleshooting](../reference/troubleshooting.md):
it covers the common install/first-run failures (no usable interpreter or a
missing worker shim, rstest picking the wrong Python, `rstest: command not
found`, and import errors from a Python older than 3.10).

## Your suite runs on pytest 9

Adopting rstest adopts pytest 9. Tests always run on the vendored pytest core
(currently 9.2.0), whatever pytest version your project or its plugins pin,
and there is no older-core build. A plugin's `pytest<9` install pin is inert
at runtime: the plugin loads into the vendored core and must support pytest 9
itself ([Plugin versions vs the vendored core](../concepts/compatibility.md#plugin-versions-vs-the-vendored-core)).

pytest 9 is a cleanup major: it removes APIs that already warned throughout
8.x. A suite that is warning-clean on a recent pytest 8.x is almost always
already pytest-9-clean. If it isn't, clear the deprecations first, the same
upgrade you would owe pytest anyway.

!!! note "Still on pytest 8?"
    Your installed pytest does not need upgrading to install rstest. Your
    suite does need to pass on pytest 9, which is what rstest runs. Check it
    first on your current pytest 8.x:

    ```console
    $ python -m pytest -W error::pytest.PytestDeprecationWarning
    ```

    Each failure is a deprecated API to fix. A clean run is not the whole
    check: a few pytest 9 behavior changes raise no warning, so finish with
    the short list and the `rstest -n 0` backstop in
    [Upgrading to pytest 9](../guides/upgrade-to-pytest9.md#the-method).

## A global `rstest` command (pipx, uv tool) { #tool-install }

<span id="binary-vs-worker-runtime-for-tool-scoped-installs"></span>
`uv tool install rstest`, `pipx install rstest` or `uvx rstest` gives you an
`rstest` command on your PATH, so you can type `rstest` in any project
without activating its virtualenv or prefixing `uv run`. That is all it
adds. It can't run your tests on its own: the command finds your project's
interpreter ([Which Python does rstest use?](#which-python-does-rstest-use)),
and the workers it starts there import the `rstest_worker` package and its
dependencies (listed [above](#requirements)) from your project environment.
If the project's virtualenv lacks rstest, the run stops with
[an error naming that venv](../reference/troubleshooting.md#found-venvbinpython-but-rstest-is-not-installed-in-it).

So install rstest into the project environment in any case. That install
already provides the `rstest` command, which makes a tool install optional.

## From a wheel or git

For an air-gapped install, download rstest together with its
[dependencies](#requirements) on a connected machine with the same OS,
architecture and Python version, then install from that folder:

```console
$ pip download rstest==0.17.0 -d wheels/        # connected machine
$ pip install --no-index --find-links wheels/ rstest
$ uv pip install --no-index --find-links wheels/ rstest   # or with uv
```

The rstest wheel alone is not enough offline: installing it still resolves
its dependencies from an index. With an index or an internal mirror in reach,
a downloaded release wheel installs directly:

```console
$ pip install rstest-*.whl
$ uv pip install rstest-*.whl          # or: uv add --dev ./rstest-*.whl
```

To track an unreleased revision, install straight from git (needs network):

```console
$ uv add --dev "rstest @ git+https://github.com/KovantAI/rstest"
```

## Verifying a downloaded wheel

Release wheels and the source distribution are signed with [GitHub artifact attestations] (Sigstore-backed
build provenance). Verify that a file was built by this
repository's release workflow:

```console
$ gh attestation verify rstest-*.whl --repo KovantAI/rstest      # or rstest-*.tar.gz
```

GitHub releases from `v0.14.0` on also carry a `SHA256SUMS` file. Several older
versions are on PyPI without a published GitHub release.

[GitHub artifact attestations]: https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations

## From source

Building needs [Rust](https://rustup.rs) 1.91 or newer. pip compiles the
source distribution by itself where no wheel fits your platform. To compile
it anywhere:

```console
$ pip install --no-binary rstest rstest
```

To fail instead of compiling when there is no wheel, pass
`--only-binary rstest`.

For unreleased code, build a wheel from git with [maturin]:

```console
$ git clone https://github.com/KovantAI/rstest
$ cd rstest
$ uvx maturin build --release
$ pip install target/wheels/rstest-*.whl
```

[maturin]: https://github.com/PyO3/maturin

## Which Python does rstest use?

Workers run in the interpreter of your project's environment, discovered in
this order:

1. [`--python`](../reference/cli.md#-python-path-or-version) on the command
   line: a path or a version request (`3.12`, `>=3.12,<3.13`, `pypy@3.10`)
2. `$VIRTUAL_ENV` (an activated virtualenv)
3. a `.venv` found walking up from the working directory
4. versioned `python` / `pythonX.Y` names on `PATH`
5. on Windows, installs behind the `py` launcher
6. uv-managed interpreters, as a fallback for version requests the above
   can't satisfy

A `.python-version` file sets the *version* that filters those candidates; it
doesn't name an interpreter directly. It is a soft pin: a usable virtualenv
(`$VIRTUAL_ENV` or the project's `.venv`) wins over it, with a warning when
the versions differ, so a stale pin never rejects the project's own
environment.

When `$VIRTUAL_ENV` (or a `PATH` interpreter) wins over a project `.venv` and
the run then fails on an import (`ModuleNotFoundError`), rstest prints a hint
naming both environments. It stays quiet otherwise: running in a tox or nox
environment while a `.venv` also exists is a normal setup.

Install rstest into the same environment as your project's test
dependencies, exactly as you would pytest. If rstest finds the project's
virtualenv but rstest isn't installed in it, it stops with an error naming
that venv rather than running your tests with some other interpreter that
lacks your dependencies (see
[Troubleshooting](../reference/troubleshooting.md#found-venvbinpython-but-rstest-is-not-installed-in-it)).
Pass `--python` to choose a different interpreter on purpose.
