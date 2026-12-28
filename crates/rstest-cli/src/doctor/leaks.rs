//! Thread and fd leaks: finding them in a run and marking the expected ones.
//! Shared by the doctor report and the `--fail-on-leak` gate.

use crate::reporting::report::{Leak, Run};

impl Leak {
    /// The nodeid, or `[module fixture] tests::server` for a fixture leak,
    /// with `(xleaked, <why>)` appended for an expected one.
    pub fn label(&self) -> String {
        let label = match &self.scope {
            Some(scope) => format!("[{scope} fixture] {}", self.nodeid),
            None => self.nodeid.clone(),
        };
        match &self.allowed {
            Some(why) => format!("{label}  (xleaked, {why})"),
            None => label,
        }
    }
}

/// `xfail: <reason>`, or the bare `xfail` when it gave none.
fn why(kind: &str, reason: Option<&str>) -> String {
    match reason {
        Some(r) if !r.is_empty() => format!("{kind}: {r}"),
        _ => kind.to_string(),
    }
}

/// Marks the leaks an `xleak` pattern (`--xleak`, `[tool.rstest] xleak`)
/// matches as expected, unless an xfail or marker already explained them.
/// A test matches on its nodeid, a fixture on `baseid::name`; `*` matches any
/// run of characters, `?` one.
pub fn apply_xleak_patterns(leaks: &mut [Leak], patterns: &[String]) {
    for l in leaks.iter_mut().filter(|l| l.allowed.is_none()) {
        if let Some(p) = patterns
            .iter()
            .find(|p| crate::collect::glob_match(p, &l.nodeid))
        {
            l.allowed = Some(format!("xleak pattern: {p}"));
        }
    }
}

/// Tests marked `@pytest.mark.xleak` that leaked nothing: the marker is stale
/// and can go (an XPASS for leaks). Sorted by nodeid.
pub fn stale_xleaks(run: &Run) -> Vec<String> {
    run.tests()
        .iter()
        .filter(|(_, e)| {
            e.xleak.is_some() && e.thread_delta.unwrap_or(0) <= 0 && e.fd_delta.unwrap_or(0) <= 0
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Tests that leaked threads/fds (created by the test, still open after its
/// teardown) and wide fixtures that leaked past their scope end, worst first.
/// A resource the test opened and never released — its own teardown included.
/// Empty unless leak-check instrumentation ran. Shared by the doctor report and
/// the `--fail-on-leak` gate. An xfailed test's leak is expected (`allowed`):
/// it usually raised before its own cleanup ran. An xpassed one is not. So is
/// one an `@pytest.mark.xleak` covers (the worker checked its caps).
pub fn detect_leaks(run: &Run) -> Vec<Leak> {
    let mut leaks: Vec<Leak> = run
        .tests()
        .iter()
        .filter_map(|(id, e)| {
            let threads = e.thread_delta.unwrap_or(0).max(0);
            let fds = e.fd_delta.unwrap_or(0).max(0);
            (threads > 0 || fds > 0).then(|| Leak {
                nodeid: id.clone(),
                scope: None,
                threads,
                fds,
                allowed: if e.outcome() == "xfailed" {
                    Some(why("xfail", e.xfail_reason.as_deref()))
                } else {
                    e.xleak.as_deref().map(|r| why("xleak", Some(r)))
                },
            })
        })
        .collect();
    leaks.extend(
        run.fixture_leaks
            .iter()
            .map(|((fixture, scope), &(threads, fds))| Leak {
                nodeid: fixture.clone(),
                scope: Some(scope.clone()),
                threads,
                fds,
                allowed: None,
            }),
    );
    // Worst first: total leaked resources, then threads, then name for stability.
    leaks.sort_by(|a, b| {
        (b.threads + b.fds)
            .cmp(&(a.threads + a.fds))
            .then(b.threads.cmp(&a.threads))
            .then(a.nodeid.cmp(&b.nodeid))
    });
    leaks
}

#[cfg(test)]
mod tests;
