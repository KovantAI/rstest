# Plugins exercised by the corpus

This maps every pytest plugin that **actually loads** during a
compatibility-corpus (`corpus/` in the repo) run to the suite(s) that load it.
It is the runtime-evidence half of the
[top-100 plugin matrix](top-100-plugins.md): where that table classifies plugins
(all 100 verified: 99 `V` and 1 `V*`), this table records the ones a real suite
loads *and still meets the corpus parity floor under rstest*.

## What "exercised" means here, and doesn't

Each row means: the plugin registers a `pytest11` entry point in that suite's
venv, so it **loads into the vendored pytest core** during the run, and the suite
meets its parity floor (baseline `pytest` vs `rstest`, per-test outcome diff).
That is genuine runtime evidence the plugin **coexists** with rstest's pool.

It is **not** proof every plugin feature is verified:

- A suite may load a plugin without exercising its feature (e.g.
  `pytest-benchmark` measures under the pool only with a measuring flag, which
  the corpus never passes, so its measurement path is inert there; `pytest-codspeed` measures only when `--codspeed` or
  `CODSPEED_ENV` is set, which the corpus never does. When enabled, it prints
  each worker's results table; benchmark at `-n 0` for the steadiest numbers).
- Some suites run pinned below `-n auto` (`-n 0`, `-n 4`, `--collect lazy`); a
  plugin whose *only* corpus evidence is an `-n 0` suite carries **no parallel
  evidence**: flagged below.

Promoting a row to `V` in the [top-100 matrix](top-100-plugins.md) still needs a
targeted micro-suite that exercises the plugin's *feature* and diffs its
observable side effect. This table tells us **where that evidence already
exists** so the verification work starts from the strongest-covered plugins.

## Plugins by corpus coverage

Sorted by number of suites that load the plugin. All listed suites meet the
corpus parity floor under rstest.

| Plugin | # suites | Suites | Parallel evidence |
|---|---:|---|---|
| pytest-xdist | 9 | aiohttp, attrs, django-allauth, fastapi, langchain, pandas, pretix, rich, sqlalchemy | ✅ parallel (neutralized inside workers) |
| pytest-cov | 8 | aiohttp, arrow, fastapi, langchain, pretix, pydantic, python-dateutil, requests | ✅ parallel |
| anyio | 7 | anyio, fastapi, httpx, langchain, langgraph, starlette, urllib3 | ✅ parallel (fastapi/langchain/langgraph/starlette `-n auto`; httpx `-n 0`) |
| pytest-mock | 7 | aiohttp, anyio, arrow, langchain, langgraph, pretix, pydantic | ✅ parallel |
| hypothesis | 6 | anyio, attrs, packaging, pandas, pydantic, python-dateutil | ✅ parallel |
| pytest-asyncio | 6 | aiohttp, django-allauth, langchain, langgraph, pretix, structlog | ✅ parallel |
| pytest-timeout | 6 | aiohttp, anyio, fastapi, jinja2, urllib3, werkzeug | ✅ parallel |
| pytest-codspeed | 4 | aiohttp, fastapi, langchain, pydantic | ⚠️ loaded only (the corpus never passes `--codspeed`); when enabled it measures under the pool and prints each worker's results table |
| inline-snapshot | 2 | fastapi, pydantic | ✅ parallel (fastapi `-n auto`) |
| langsmith | 2 | langchain, langgraph | ✅ parallel |
| pytest-benchmark | 2 | langchain, pydantic | ⚠️ loaded only; measuring flags gated by e2e, not the corpus |
| pytest-django | 2 | django-allauth, pretix | ✅ parallel (pretix `-n auto`, django-allauth `-n 4`; [SQLite only](#what-pytest-djangos-evidence-covers)) |
| pytest-run-parallel | 2 | markupsafe, pydantic | ✅ parallel (markupsafe `-n auto`) |
| pytest-socket | 2 | langchain, urllib3 | ✅ parallel |
| pytest-sugar | 2 | fastapi, pretix | ⚠️ loaded only; paints at `-n 0`, use `--output bar` under the pool |
| syrupy | 2 | langchain, langgraph | ✅ parallel |
| Faker | 1 | pydantic | 🔶 `-n 0` only |
| langchain-tests | 1 | langchain | ✅ parallel |
| platformdirs | 1 | pretix | ✅ parallel |
| pytest-aiohttp | 1 | aiohttp | ✅ parallel |
| pytest-examples | 1 | pydantic | 🔶 `-n 0` only |
| pytest-httpbin | 1 | requests | ✅ parallel |
| pytest-memray | 1 | urllib3 | ✅ parallel (`-n 4`) |
| pytest-playwright | 1 | pretix | ⚠️ loaded only; pretix's browser tests fail in setup under both runners (they need `npm`, which the corpus doesn't install) |
| pytest-pretty | 1 | pydantic | 🔶 `-n 0` only |
| pytest-randomly | 1 | structlog | ✅ parallel (seed synced across workers) |
| pytest-recording | 1 | langchain | ✅ parallel |
| pytest-retry | 1 | langgraph | ✅ parallel (no xdist in the venv; [how](../concepts/xdist-hooks.md#numprocesses-visibility)) |
| time-machine | 1 | structlog | ✅ parallel |
| typeguard | 1 | tenacity | ✅ parallel |

**30 distinct plugin distributions across 24 suites.**

> `pytest-xdist`, `pytest-cov`, `pytest-timeout` register `pytest11` entry points
> but rstest **supersedes** them (native `-n`, `--cov`, `--timeout`); here they
> confirm *coexistence* (they load without breaking the run), not that you should
> run both: see the [top-100 matrix](top-100-plugins.md) "🟦 Native" rows.

## Weak / no evidence: needs a dedicated micro-suite

- **`-n 0`-only evidence** (no parallel data at all): `Faker`, `pytest-examples`,
  `pytest-pretty`; their sole corpus carrier (pydantic) runs at `-n 0`.
- **Loaded but feature inert or unreported under the pool**:
  `pytest-benchmark` (no measuring flag in the corpus), `pytest-codspeed`
  (inactive without `--codspeed`), `pytest-sugar` (terminal
  plugin, paints at `-n 0`; `--output bar` is the parallel equivalent). Coexistence is
  proven here; the measuring modes of pytest-benchmark and pytest-codspeed are
  covered by e2e gates, and only pytest-sugar's display needs `-n 0`.

## Suites with no plugins (core pytest only)

These 10 suites load no third-party `pytest11` plugin, so they exercise the
vendored core + fixtures/parametrize/marks only, not plugin compat: **click,
flask, freezegun, itsdangerous, jsonschema, marshmallow, more-itertools, pluggy,
trio, typer.**

## Promoted from `i` to `V`

These three were inferred until the corpus evidence below was confirmed; the
[top-100 matrix](top-100-plugins.md) now marks them `V`:

- **syrupy**: snapshot asserts under langchain + langgraph at `-n auto`.
- **pytest-recording**: VCR cassettes under langchain at `-n auto`.
- **pytest-retry**: rerun channel under langgraph at `-n auto`, whose venv
  has no pytest-xdist; the with-xdist path is covered by an e2e gate. How
  both work: [xdist hooks](../concepts/xdist-hooks.md#numprocesses-visibility).

`pytest-examples` and `pytest-pretty` have only the `-n 0` pydantic run here;
their `V` in the matrix comes from the
[plugin sweep](top-100-plugins.md#plugin-sweep), which runs each plugin's own
suite under the pool.

### What pytest-django's evidence covers

django-allauth and pretix, the two corpus suites that load pytest-django, both
test on SQLite (django-allauth configures `:memory:`; pretix defaults to the
`sqlite3` backend, whose Django test database is in memory). An in-memory
database is private to each process anyway, so these runs prove the plugin
loads and passes under the pool, but they do **not** exercise the
`test_<name>_gwN` database naming a server-backed database (Postgres, MySQL)
relies on, which is why the matrix marks it `V*`. Verify
that on your own suite, or with `rstest migrate-check`. The `django_db_clone`
gate does run pytest-django on Postgres under the pool, but with
[`shared-fixtures = ["django_db_setup"]`](../guides/parallel-safety.md#migrate-a-django-test-database-once),
which names each worker's copy itself.

## How this table was produced

For each prepared suite venv under `corpus/work/<suite>/venv`, enumerate the
`pytest11` entry-point group and record the owning distribution. The two
benchmark-only suites (sympy, scikit-learn) are not part of the 34-suite
parity corpus and are left out. Regenerate after
a `corpus/run.py --prepare` refresh; the inventory tracks whatever the pinned
suites currently install.
