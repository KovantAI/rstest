# Security & supply chain

rstest ships a compiled Rust orchestrator binary plus a vendored pytest core
inside a Python wheel. That is a wider trust surface than a pure-Python package, so
this page states (in one place) how releases are built and signed, what the
runner does and does not do on your machine, and how the vendored pytest is
sourced and kept current. For the reporting process and the exact policy text,
[`SECURITY.md`](https://github.com/KovantAI/rstest/blob/main/SECURITY.md) in
the repository remains authoritative; this page mirrors and expands it.

## Reporting a vulnerability

**Do not open a public issue for a security vulnerability.** Report privately
through GitHub's [private vulnerability reporting][gh-advisory] on the
repository. Kovant AB aims to acknowledge a report within a few business days
and will coordinate a fix and disclosure timeline with you.

Include the rstest version (`rstest --version`), affected platform(s) and
Python version, a minimal reproduction, and the impact you observed. If the
issue originates in pytest itself, please also report it upstream to the
[pytest project][pytest-sec] so all users benefit.

[gh-advisory]: https://github.com/KovantAI/rstest/security/advisories/new
[pytest-sec]: https://github.com/pytest-dev/pytest/security

## Supported versions

rstest is alpha (0.x). Security fixes land on the **latest release** only;
there are no long-term-support branches yet. Upgrade to the newest version
before reporting.

## Release integrity

Every release is built and published by the
[release workflow](https://github.com/KovantAI/rstest/blob/main/.github/workflows/release.yml),
not from a maintainer's laptop. Two properties follow:

- **Signed build provenance (SLSA).** Each wheel and the source
  distribution (sdist) is signed with
  [GitHub artifact attestations][gh-attest] (Sigstore-backed, keyless via
  OIDC) at build time and the attestation is stored in GitHub's attestation
  store. You can verify any downloaded file was built by this repository's
  workflow: see [Verifying your install](#verifying-your-install) below.
- **Trusted Publishing to PyPI.** Wheels and the sdist are published via PyPI Trusted
  Publishing (OIDC): **no long-lived API tokens are stored** in the
  repository or CI. The publisher is scoped to this repo and workflow.

Wheels are built as per-platform binaries (manylinux, musllinux, macOS arm64,
Windows x86_64/arm64): each contains the compiled standalone `rstest`
executable (not a Python extension module; maturin `bindings = "bin"`), so
they are **not** pure-Python and are not bit-for-bit reproducible; provenance is
established by attestation, not by reproducible builds. GitHub releases from
`v0.14.0` on also carry a `SHA256SUMS` file; several older versions are on PyPI
without a published GitHub release.

On a platform without a wheel, pip compiles the sdist with your own Rust
toolchain, and cargo downloads the crates pinned in the sdist's `Cargo.lock`.
The attestation then covers the source, not the binary you built. Pass
`--only-binary rstest` to pip to refuse such a build.

[gh-attest]: https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations

## Vendored pytest

rstest ships an **unmodified, vendored copy of pytest** (currently **9.2.0**)
inside the `rstest_worker._vendor` package. It sits at pytest's usual
`pytest` / `_pytest` import paths so plugins keep class identity with the real
library. Provenance and the update procedure are documented in
[`python/VENDOR.md`](https://github.com/KovantAI/rstest/blob/main/python/VENDOR.md);
licensing is in [License](license.md#vendored-software). Key points:

- The vendored tree is copied **verbatim** from the pytest 9.2.0 PyPI wheel.
  Local modifications inside the vendored directories are forbidden by policy:
  rstest replaces orchestration, not pytest semantics.
- There is **one** vendored core, tracked forward. Adopting rstest adopts
  pytest 9's behavior regardless of the pytest version installed elsewhere in
  your environment; there is no older-core build.
- The vendored core's own runtime dependencies must exist in the target
  virtualenv: `pluggy>=1.6`, `iniconfig`, `packaging`, `pygments`, plus
  `exceptiongroup` and `tomli` on Python 3.10 and `colorama` on Windows
  (pytest's own conditional dependencies). rstest
  depends on the **real** pluggy by design.

### Handling pytest security fixes

When upstream pytest ships a security fix affecting the vendored code, an
rstest release with the re-vendored core is expected **within two weeks** of
the upstream release. Because the vendored tree is verbatim, re-vendoring is
mechanical; the two-week budget covers rerunning the compatibility battery,
not the patch itself.

**How new pytest releases are detected.** A scheduled workflow
([`pytest-upgrade-watch.yml`](https://github.com/KovantAI/rstest/blob/main/.github/workflows/pytest-upgrade-watch.yml))
runs **daily (07:00 UTC)** and compares the version vendored under
`python/rstest_worker/_vendor` against the latest pytest on PyPI. When PyPI is
ahead, it opens a deduplicated tracking issue (label `pytest-upgrade`) that
links the verbatim re-extract procedure in
[`python/VENDOR.md`](https://github.com/KovantAI/rstest/blob/main/python/VENDOR.md)
and requires the full e2e gate before merge. Because a pytest security fix
ships as a new PyPI release, it is surfaced by this watch within a day of
publication: the watch tracks *releases*, not an advisory feed directly, but
a security release is a release.

### Re-vendor history

**Why this table is short.** It records changes to the *vendored pytest*, not
rstest releases. pytest stayed on 9.1.1 from rstest 0.1.0 (2026-06-23) until
pytest 9.2.0 shipped (2026-10-27): a short table here means the core has been
stable, not that the docs are stale. For rstest's own release cadence
and per-version changes, see the
[CHANGELOG](https://github.com/KovantAI/rstest/blob/main/CHANGELOG.md).

Every vendored-pytest change, newest first, with the commit that re-extracted
the tree and the rstest release it shipped in:

| Vendored pytest | Change | PR / commit | rstest release |
|---|---|---|---|
| **9.2.0** | 9.1.1 → 9.2.0 | [`dc3bcbf`](https://github.com/KovantAI/rstest/commit/dc3bcbf) · [#206](https://github.com/KovantAI/rstest/pull/206) | 0.10.0 (2026-11-01) |
| 9.1.1 | 9.1.0 → 9.1.1 | [`54ed39d`](https://github.com/KovantAI/rstest/commit/54ed39d) · [#30](https://github.com/KovantAI/rstest/pull/30) | 0.1.0 (2026-06-23) |
| 9.1.0 | 9.0.3 → 9.1.0 | [`ab80f28`](https://github.com/KovantAI/rstest/commit/ab80f28) · [#30](https://github.com/KovantAI/rstest/pull/30) | 0.1.0 (2026-06-23) |
| 9.0.3 | initial vendored core | [`df7dcf1`](https://github.com/KovantAI/rstest/commit/df7dcf1) | 0.0.1 (2026-06-10) |

Both post-initial bumps landed together in [#30](https://github.com/KovantAI/rstest/pull/30)
and released in 0.1.0; see the
[CHANGELOG](https://github.com/KovantAI/rstest/blob/main/CHANGELOG.md) for the
release notes. Keep this table updated whenever the
[pytest-upgrade-watch](#handling-pytest-security-fixes) issue is actioned.

### Verifying the vendored copy is unmodified

The vendored tree is covered by an integrity manifest,
`rstest_worker/vendor.lock`, which pins the pytest version, the upstream
wheel's PyPI sha256 (the trust anchor), and a sha256 of every file under
`_vendor/`. The manifest ships in the wheel, so any installed copy can verify
itself. Two levels of check:

- **Offline integrity: anyone, anytime.** `rstest verify-vendor` rehashes
  the installed `_vendor/` tree and compares it to `vendor.lock`, catching a
  modified, corrupted, or partial vendored copy. It runs without contacting the
  network and exits non-zero on any drift:

    ```console
    $ rstest verify-vendor
    vendored pytest 9.2.0: 85 files verified against vendor.lock
    ```

- **Upstream provenance (CI).** The
  [`vendor.yml`](https://github.com/KovantAI/rstest/blob/main/.github/workflows/vendor.yml)
  workflow runs the offline check on every change and, in a separate job,
  downloads the pinned pytest wheel, asserts its sha256 against the manifest's
  trust anchor, and diffs the extracted tree against `_vendor/`, proving the
  vendored copy is byte-identical to upstream pytest, not merely internally
  consistent. This also reruns weekly to catch drift. The same provenance
  check is part of the re-vendor procedure in
  [`python/VENDOR.md`](https://github.com/KovantAI/rstest/blob/main/python/VENDOR.md).

The offline check answers "is my installed pytest core the one that shipped?";
the provenance check answers "is what shipped really upstream pytest?".

## Dependency auditing

**Rust dependencies** are audited in CI with
[cargo-deny](https://github.com/EmbarkStudios/cargo-deny), configured in
[`deny.toml`](https://github.com/KovantAI/rstest/blob/main/deny.toml):

- **Advisories**: RustSec vulnerabilities and yanked crates fail the check;
  the advisory database is fetched fresh each run.
- **Licenses**: an allow-list of permissive licenses (MIT, Apache-2.0,
  ISC, …); a dependency introducing a license outside the set fails.
- **Sources**: every crate must come from crates.io; an unknown registry or
  git source fails.

The Rust toolchain is pinned to an exact version in
[`rust-toolchain.toml`](https://github.com/KovantAI/rstest/blob/main/rust-toolchain.toml)
so local dev, pre-commit, and CI build with the same compiler.

**Python dependencies** are audited in CI with
[pip-audit](https://github.com/pypa/pip-audit) (the `pip-audit` job in
[`ci.yml`](https://github.com/KovantAI/rstest/blob/main/.github/workflows/ci.yml)):
the locked runtime dependency tree exported from `uv.lock` is checked against
the PyPI/OSV advisory feed on every push and pull request. Dev-only
dependencies are excluded: they are not part of the shipped artifact.

## What rstest runs on your machine

rstest orchestrates test execution; it does not sandbox your code. The trust
boundary is worth stating plainly:

- **Your test code and conftest run with your privileges**, in worker
  processes, exactly as under pytest. rstest schedules and isolates workers;
  it does not restrict what your tests can do.
- **The vendored pytest is on the import path** at `_pytest.*`. Within a
  worker, imports of pytest internals resolve to the vendored copy: see
  [Architecture](../concepts/architecture.md) for how the worker environment
  is assembled.

### No telemetry; no network access in a normal test run { #no-telemetry-network-only-when-you-ask-for-a-remote-cache }

**rstest collects no telemetry and has no analytics SDK.** By default it
opens no network connections: orchestrator and workers talk over
**anonymous pipes** created per worker (`pipe()` on Unix, `CreatePipe` on
Windows) carrying msgpack, never a socket and never a TCP/UDP connection to
a remote host.

These are the cases where rstest, or a CLI it starts, does reach the network:

| When | What talks to the network | Credentials |
|---|---|---|
| `--cache-remote` / `RSTEST_CACHE_REMOTE` with a remote URL | rstest itself, or the cloud CLI (next table) | `RSTEST_CACHE_REMOTE_TOKEN`, or the cloud CLI's own |
| `rstest replay --ci` | `gh`, to download the run's journal artifact | `gh`'s own |
| `rstest report --fleet` with a `gh:` or `gl:` source | `gh` or `glab`, to list and download history artifacts | the CLI's own |
| `rstest report` with **no local history**, in a GitHub or GitLab project with that CLI on `PATH` | the same, for the current repository, without a flag | the CLI's own |
| flaky-test and `--doctor` annotations on Buildkite | `buildkite-agent annotate` | the agent's own |

The shared cache is opt-in, and its transport depends on the URL:

| `--cache-remote` value | Network behavior |
|---|---|
| unset, a directory path, or `file://…` | none: plain filesystem reads and writes |
| `http(s)://…` | the orchestrator makes HTTP requests itself, via the `ureq` client compiled into the published wheels (Cargo feature `http-cache`, on by default); bearer token from `RSTEST_CACHE_REMOTE_TOKEN`. Use `https://`: over plain `http://` the token is sent in cleartext on every request |
| `s3://…` / `gs://…` | rstest spawns the `aws` / `gcloud` (or `gsutil`) CLI already on the runner, which talks to the cloud with your environment's credentials |

See [Caching: transports](../concepts/caching.md#transports) for the details.
If you need a binary with no HTTP client compiled in, build from source with
`cargo build --no-default-features`: `http(s)://` cache URLs are then
rejected with an error. (`s3://` / `gs://` still work in that build, because
they go through the external cloud CLIs; don't pass those URLs if the run
must stay offline.)

The network access rstest *does not* make is not the same as your run making
none. Unchanged from pytest, the following still reach the network, because
they are your code or your commands, not rstest's:

- **Your tests, fixtures, conftest, and plugins** run with your privileges and
  may do whatever I/O they always did.
- **The CI recipes** in the [CI quickstart](../guides/ci-quickstart.md) call
  `gh`, `aws s3`, or `actions/*` to move cache segments: those are steps in
  *your* pipeline, not rstest reaching out.
- **Installing** rstest (`pip`/`uv`) or tracking a git revision fetches over
  the network like any package install; that is your package manager, not the
  runner at test time.

### Shared cache is a trust boundary

A shared cache (`--cache-remote`, or the GitHub action's `cache-backend`)
feeds data from earlier runs into test selection, rerun policy, and shard
balancing. Whoever can push segments can make a later `--changed` run skip
tests or make `--reruns-only-known-flaky` or auto-quarantine (fed by the shared run
history) hide failures. Only trusted
default-branch runs should push; PR jobs (especially from forks) should pull
only. See [Caching: trust boundary](../concepts/caching.md#trust-boundary).

The credential is the real boundary, because your tests run with whatever the
job holds:

- **Tests can reach any credential the job holds.** rstest keeps
  `RSTEST_CACHE_REMOTE_TOKEN` out of the environment it gives workers and
  the pytest baseline `rstest try` runs, so the token doesn't show up in a
  test's `os.environ`. The rstest process itself still holds it, though,
  and a test running as the same user can read another process's
  environment (`/proc/<pid>/environ` on Linux, `ps eww` on macOS). Treat
  that as defense in depth: a job that runs untrusted code must hold a
  read-only token or none.
- **Cloud CLI credentials are not stripped.** For `s3://` / `gs://` remotes,
  the `aws` / `gcloud` credentials (`AWS_*` variables, an assumed OIDC role,
  `gcloud` config) are the job's own, and tests that talk to the cloud may
  need them. Give PR jobs a role or token that can only read the cache
  prefix.
- **The GitHub action writes the cache only from trusted runs.** With
  `cache-push: auto` (the default), the `remote` backend pushes only on
  `push`, `schedule` and `workflow_dispatch` runs of `warm-from-branch`,
  plus `merge_group`. The `actions-cache` backend never saves on
  `pull_request_target`, `issue_comment` or `workflow_run`, which write
  into the base branch's cache scope while possibly running PR code. The
  action also passes the token only to the rstest command, not to the rest
  of its run step.

### What a cache segment holds

`--cache-push` writes a segment, and so does the GitHub action: its
`upload-history` input (on by default) uploads one as a workflow artifact on
default-branch pushes, which anyone can download on a public repository. A
segment holds:

- test ids, outcomes, timings and fixture names;
- after a green run of the whole suite: the commit, the Python version, the
  installed packages with their versions, and the **values** of
  `PYTEST_ADDOPTS`, `PYTHONPATH`, `PYTHONHASHSEED`, `PYTHONWARNINGS`,
  `PYTHONUTF8`, `TZ`, `LANG` and `LC_ALL`;
- with `--cov-context=test`: source paths and which tests ran each line.

Don't put secrets in those variables. [Caching](../concepts/caching.md) lists
every file rstest keeps.

### Replay journals

A [replay journal](../guides/replay.md)
records the run's arguments, and `rstest replay` passes them on to pytest
as they are. They can include `-p <plugin>`, `-c <file>`, `-o <option>` or
`--rootdir`, which load code or change configuration on your machine.
They can also point `--basetemp` at a directory (pytest deletes and
recreates it), or write files with `--junitxml`, `--report-log` or
`--cov-report`. rstest prints the recorded arguments, with control
characters escaped, before the tests start. Replay doesn't pause for
confirmation, so for a journal you didn't produce, look at its `args`
field first (`python -m json.tool latest.json`).

- **Replay only journals from runs you trust.** A journal downloaded from a
  fork's CI run (for example as a PR artifact) is written by that fork's
  workflow and can carry any arguments.
- **Journals on public repositories are public.** Anyone who can download
  the workflow's artifacts can read the arguments, the test order and the
  nodeids in the journal. The journal records the pytest arguments given
  on the command line (the action's `args` input, for example), not
  `addopts` or `PYTEST_ADDOPTS`, so keep secrets out of those command-line
  arguments. Keep them out of `PYTEST_ADDOPTS` too: shared-cache segments
  [do record it](#what-a-cache-segment-holds). Shorten the artifact's `retention-days` if the order itself is
  sensitive.
- **Replaying a fork's failure runs the fork's code.** Checking out the
  failing commit and installing its dependencies runs its conftest,
  plugins and install hooks on your machine, whatever the journal says. Do
  that in a container or a throwaway environment, not on a machine with
  credentials you care about.

### GitHub action inputs

!!! note "Pin a release tag or a commit SHA"
    Every release tag of `KovantAI/rstest-action` (`v0.12.0` is the oldest) has
    the protections below. The action's old path,
    `KovantAI/rstest/.github/actions/rstest`, also has tags before `v0.8.0`,
    which paste some inputs straight into shell code and have no
    `warm-from-event` input: don't use those.

The composite action passes every input to its scripts through `env:`
variables, never by pasting `${{ }}` expressions into shell code, so an input
value can't inject commands. `args` is split with shell quoting rules but never
evaluated or glob-expanded. The exception is `install`, which is a shell
command by design: set it only to a command you wrote, never to
attacker-influenced context such as `github.head_ref` or a PR title.

With the artifact cache backend, the action warms only from a successful run
triggered by `warm-from-event` (default `push`) on `warm-from-branch`, so a
pull_request run, fork or not, can't seed the cache main reads. With the
`remote` and `actions-cache` backends, `cache-push: auto` (the default)
decides which events may write the cache: see
[Shared cache is a trust boundary](#shared-cache-is-a-trust-boundary).

## Verifying your install

Verify a downloaded wheel or sdist was built by this repository's release workflow:

```console
$ gh attestation verify rstest-*.whl --repo KovantAI/rstest      # or rstest-*.tar.gz
```

For fully pinned, reproducible installs, install with hashes from your
lockfile, e.g. pip:

```console
$ pip install --require-hashes -r requirements.txt
```

or pin an exact version (`pip install rstest==0.17.0`). See
[Installation](../getting-started/installation.md#verifying-a-downloaded-wheel)
for the `SHA256SUMS` file and building from source.

## SBOM

GitHub releases from `v0.14.0` on carry two CycloneDX Software Bills of
Materials, generated by the
[release workflow](https://github.com/KovantAI/rstest/blob/main/.github/workflows/release.yml)
and attached as release assets:

- **`sbom.python.cdx.json`**: the Python runtime dependencies a user installs
  alongside the wheel (inventoried from a clean install of the built wheel).
- **`sbom.rust.cdx.json`**: the Rust crate graph compiled into the
  orchestrator (via `cargo cyclonedx`).

Both are listed in the release's `SHA256SUMS`. One component is **not**
captured by either SBOM: the vendored pytest lives *inside* the wheel rather
than as a declared dependency, so tools don't see it. Its version (9.2.0) and
that core's own runtime deps are documented under
[Vendored pytest](#vendored-pytest) and in
[`python/VENDOR.md`](https://github.com/KovantAI/rstest/blob/main/python/VENDOR.md).

## Governance

rstest is maintained by Kovant AB under a dual
[Apache-2.0 / MIT license](license.md). It is alpha (0.x) software on a single
vendored pytest core tracked forward; weigh that maturity against your risk
tolerance for a dependency on the CI critical path.
