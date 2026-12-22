//! The `--python` / `.python-version` grammar: parse a value into either a
//! concrete interpreter path or a version-and-implementation request, and match
//! a probed interpreter against a request.

use std::path::{Path, PathBuf};

use super::probe::Probe;

/// What a `--python` value or `.python-version` entry resolves to: either a
/// concrete interpreter path (authoritative - probed, never fallen back from)
/// or a version/implementation request matched against discovered candidates.
#[derive(Debug, PartialEq)]
pub(super) enum PyArg {
    Path(PathBuf),
    Request(Request),
}

/// A version-and-implementation request, e.g. `>=3.12,<3.13`, `pypy@3.10`,
/// `3.13t`. All constraints are ANDed.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct Request {
    /// `cpython`, `pypy`, ... matched case-insensitively. None = any.
    implementation: Option<String>,
    /// Free-threaded build required (the `t` suffix, e.g. `3.13t`).
    freethreaded: bool,
    constraints: Vec<Constraint>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Ge,
    Le,
    Gt,
    Lt,
}

/// A single version constraint at the precision the user wrote: `3` pins only
/// major, `3.12` major+minor, `3.12.4` all three.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Constraint {
    op: Op,
    major: u8,
    minor: Option<u8>,
    micro: Option<u8>,
}

impl Constraint {
    fn matches(&self, v: (u8, u8, u8)) -> bool {
        let target = (self.major, self.minor.unwrap_or(0), self.micro.unwrap_or(0));
        match self.op {
            // Equality compares only the components the user specified, so a
            // bare `3.12` matches any 3.12.x.
            Op::Eq => {
                v.0 == self.major
                    && self.minor.is_none_or(|m| v.1 == m)
                    && self.micro.is_none_or(|m| v.2 == m)
            }
            Op::Ge => v >= target,
            Op::Le => v <= target,
            Op::Gt => v > target,
            Op::Lt => v < target,
        }
    }
}

impl std::fmt::Display for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(i) = &self.implementation {
            write!(f, "{i}@")?;
        }
        let parts: Vec<String> = self
            .constraints
            .iter()
            .map(|c| {
                let op = match c.op {
                    Op::Eq => "",
                    Op::Ge => ">=",
                    Op::Le => "<=",
                    Op::Gt => ">",
                    Op::Lt => "<",
                };
                let mut s = format!("{op}{}", c.major);
                if let Some(m) = c.minor {
                    s.push_str(&format!(".{m}"));
                }
                if let Some(m) = c.micro {
                    s.push_str(&format!(".{m}"));
                }
                s
            })
            .collect();
        write!(f, "{}", parts.join(","))?;
        if self.freethreaded {
            write!(f, "t")?;
        }
        Ok(())
    }
}

/// Does a probed interpreter satisfy a request?
pub(super) fn matches(p: &Probe, r: &Request) -> bool {
    if let Some(want) = &r.implementation {
        if !p.implementation.eq_ignore_ascii_case(want) {
            return false;
        }
    }
    if r.freethreaded && !p.freethreaded {
        return false;
    }
    r.constraints.iter().all(|c| c.matches(p.version))
}

/// Interpret a `--python` / `.python-version` value. An existing path is taken
/// verbatim; otherwise we try to parse a version request; failing that we still
/// treat it as a path so the probe step produces a clear "not runnable" error.
pub(super) fn parse_pyarg(s: &str) -> PyArg {
    let s = s.trim();
    if Path::new(s).exists() {
        return PyArg::Path(PathBuf::from(s));
    }
    match parse_request(s) {
        Some(r) => PyArg::Request(r),
        None => PyArg::Path(PathBuf::from(s)),
    }
}

/// A `--python` list naming several interpreters (`3.10,3.12,3.13t`): one
/// entry per comma-separated token. `None` for anything that already meant
/// one interpreter: an existing path, a single token, or a range
/// (`>=3.12,<3.13`: any token with an operator). The only inputs whose meaning
/// changes are lists of plain versions, which ANDed to an impossible request.
pub(crate) fn split_matrix(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    if Path::new(s).exists() || s.contains(['<', '>', '=', '!', '~']) {
        return None;
    }
    let tokens: Vec<String> = s.split(',').map(|t| t.trim().to_string()).collect();
    (tokens.len() >= 2 && tokens.iter().all(|t| !t.is_empty())).then_some(tokens)
}

/// `sys.implementation.name` values accepted as a bare request (no `@`).
const BARE_IMPLEMENTATIONS: &[&str] = &["cpython", "pypy", "graalpy"];

/// Parse `[impl@]constraints[t]`, e.g. `pypy@>=3.10,<3.12`, `3.13t`, `3`.
/// None when the version portion isn't numeric (so the caller can fall back to
/// treating the whole string as a path).
fn parse_request(s: &str) -> Option<Request> {
    let mut req = Request::default();
    let ver_part = match s.split_once('@') {
        Some((impl_, rest)) => {
            req.implementation = Some(impl_.to_ascii_lowercase());
            rest
        }
        // A known implementation name with no '@' is a bare request (`pypy`).
        // Any other word (`python3`, `python3.12`) is a command looked up on
        // PATH, so it falls through to the path branch.
        None if BARE_IMPLEMENTATIONS
            .iter()
            .any(|i| s.eq_ignore_ascii_case(i)) =>
        {
            req.implementation = Some(s.to_ascii_lowercase());
            ""
        }
        None => s,
    };

    let ver_part = match ver_part.strip_suffix('t') {
        // `t` is the free-threaded marker only after a digit (`3.13t`), not a
        // stray trailing letter.
        Some(head) if head.chars().last().is_some_and(|c| c.is_ascii_digit()) => {
            req.freethreaded = true;
            head
        }
        _ => ver_part,
    };

    if !ver_part.is_empty() {
        for tok in ver_part.split(',') {
            req.constraints.push(parse_constraint(tok)?);
        }
    }

    // Reject an empty request (no impl, no constraints): that's not a spec.
    if req.implementation.is_none() && req.constraints.is_empty() {
        return None;
    }
    Some(req)
}

fn parse_constraint(tok: &str) -> Option<Constraint> {
    let tok = tok.trim();
    let (op, rest) = if let Some(r) = tok.strip_prefix(">=") {
        (Op::Ge, r)
    } else if let Some(r) = tok.strip_prefix("<=") {
        (Op::Le, r)
    } else if let Some(r) = tok.strip_prefix("==") {
        (Op::Eq, r)
    } else if let Some(r) = tok.strip_prefix('>') {
        (Op::Gt, r)
    } else if let Some(r) = tok.strip_prefix('<') {
        (Op::Lt, r)
    } else {
        (Op::Eq, tok)
    };
    let mut nums = rest.split('.');
    let major = nums.next()?.parse().ok()?;
    let minor = nums.next().map(|s| s.parse()).transpose().ok()?;
    let micro = nums.next().map(|s| s.parse()).transpose().ok()?;
    if nums.next().is_some() {
        return None; // too many components
    }
    Some(Constraint {
        op,
        major,
        minor,
        micro,
    })
}

#[cfg(test)]
mod tests;
