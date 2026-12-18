# MCP server

`rstest mcp` serves rstest to a coding agent over the
[Model Context Protocol](https://modelcontextprotocol.io). The agent calls
`run`, `explain`, `flaky`, `bisect` and `replay` as tools and gets JSON back,
so it never has to parse terminal output.

It pairs with the [agent skills](agent-skills.md): the tools give the agent
structured results, and the skills tell it which tool to reach for and what to
do with the answer.

## Connect it

**Claude Code plugin.** Installing the `rstest` plugin (see
[Agent skills](agent-skills.md#option-2-the-claude-code-plugin)) registers the
server too. Nothing else to do.

**Claude Code, by hand:**

```bash
claude mcp add rstest -- rstest mcp
```

**Any other MCP client** that launches stdio servers:

```json
{
  "mcpServers": {
    "rstest": { "command": "rstest", "args": ["mcp"] }
  }
}
```

`rstest` must be on the agent's `PATH`, in the environment your tests run in
(the project's virtualenv, for example). The server runs every tool in the
directory the agent starts it in, normally the project root, and picks the
interpreter the same way a plain `rstest` run there would.

## Tools

| Tool | Arguments | Same as |
|------|-----------|---------|
| `run` | `paths`, `keyword`, `marker`, `last_failed`, `changed`, `workers`, `doctor` (all optional) | `rstest [paths] -k -m --lf --changed -n --doctor-json` |
| `explain` | `nodeid` | [`rstest explain <nodeid> --json`](../reference/cli-commands.md#explain) |
| `flaky` | `top` (default 20, 0 for all) | [`rstest flaky --json`](../reference/cli-commands.md#flaky) |
| `bisect` | `nodeid` | [`rstest bisect <nodeid> --bisect-json`](../reference/cli-commands.md#bisect-nodeid) |
| `replay` | `run_id` or `journal` (both optional) | [`rstest replay`](../reference/cli-commands.md#replay) |

`changed` takes `true` (uncommitted changes) or a git revision. `workers`
takes a count, `0` for one byte-exact pytest process, or `"auto"` (the
default).

`explain` and `flaky` read only the caches: they run no tests and need no
interpreter. `bisect` runs the suite many times, so expect it to take a while.

### What `run` returns

`run` and `replay` return a cut-down [report JSON](../reference/report-json.md)
document, with only what an agent acts on:

```json
{
  "exitstatus": 1,
  "counts": { "passed": 41, "failed": 2, "errors": 0, "skipped": 1, "...": 0 },
  "duration_seconds": 3.2,
  "failures": [
    { "nodeid": "tests/test_api.py::test_login", "when": ["call"], "line": 18,
      "longrepr": "assert 401 == 200\n..." }
  ],
  "failure_groups": [ { "exception": "KeyError", "message": "'db'", "at": "conftest.py:9",
                        "count": 2, "nodeids": ["..."] } ],
  "collect_errors": ["tests/test_broken.py"],
  "collect_error_reprs": { "tests/test_broken.py": "ImportError: ..." }
}
```

- Passing tests are not listed. `counts` has the totals.
- `line` is 1-based, ready for an editor.
- `longrepr` is the failure text pytest prints. Only the first 20 failures
  carry it, and a `note` says so when there are more: run those tests again by
  path to see the rest.
- `failure_groups`, `collect_errors`, `collect_error_reprs`, `flaky` and
  `quarantined` appear only when they have entries.
- With `doctor: true`, a `doctor` key holds the
  [doctor report](../reference/report-json.md#doctor-json).

Failing tests are a normal result, not an error: read `exitstatus` (see
[Exit codes](../reference/exit-codes.md)). A tool reports an error (`isError`)
only when rstest could not do its job at all, for example a missing replay
journal or no usable interpreter. The message ends with rstest's own stderr.

`bisect` returns the [bisect JSON](../reference/output-schemas.md#bisect) as it is,
and `explain` and `flaky` return their `--json` documents.

## Cancelling

When the agent cancels a call, rstest stops the run (SIGTERM on Linux and
macOS, so the workers shut down cleanly) and sends no reply for it. Closing the
server stops whatever is still running.

## Safety

The server runs your tests, so it can do anything your test suite can. It adds
nothing beyond that: every tool builds its command line from typed arguments,
and a nodeid, path, expression or revision that starts with `-` is refused, so
an argument can't add flags to the run.

## Limits

- One working directory per server. For a [monorepo](monorepo.md), start it at
  the root you would run `rstest` from.
- No progress updates during a long run: the result arrives when the run ends.
- `audit`, `migrate-check`, `try`, `since-green` and `--shuffle` have no tool
  yet. The agent runs them in a shell.
