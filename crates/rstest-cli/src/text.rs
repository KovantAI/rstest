//! Small string helpers shared across modules.

/// The test-file portion of a nodeid: everything before the first `::`
/// (`path/test_x.py::Class::test[param]` -> `path/test_x.py`). A nodeid with
/// no `::` is already a bare file path and is returned unchanged.
pub fn nodeid_file(nodeid: &str) -> &str {
    nodeid.split("::").next().unwrap_or(nodeid)
}

/// Plural suffix for a count: `1 rerun`, `0 reruns`, `2 reruns`.
pub(crate) fn plural<T: PartialEq + From<u8>>(n: T) -> &'static str {
    if n == T::from(1) {
        ""
    } else {
        "s"
    }
}

/// For serde's `skip_serializing_if`: leave a zero number out of the JSON.
pub(crate) fn is_zero<T: Default + PartialEq>(n: &T) -> bool {
    *n == T::default()
}

/// Drop Windows' `\\?\` extended-length prefix that `canonicalize` adds, so
/// the path stays usable by tools (pytest, editors) that don't accept it.
pub fn strip_verbatim(p: std::path::PathBuf) -> std::path::PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(rest.to_string())
    } else {
        p
    }
}

/// Truncate `s` in place to at most `max` bytes, cutting on a UTF-8 char
/// boundary. Plain `String::truncate(max)` panics when byte `max` splits a
/// multibyte char — routine in tracebacks / parametrize-id samples, which
/// carry arbitrary Unicode. This cuts at the largest boundary `<= max`
/// (never mid-char), so it can't panic; the result is at most `max` bytes.
pub fn truncate_on_boundary(s: &mut String, max: usize) {
    if s.len() <= max {
        return;
    }
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
}

/// pytest short options that take a value. In a cluster (`-rA`, `-ksmoke`,
/// `-pno:cov`) everything after one of these is its value, not more switches.
pub(crate) const SHORT_VALUE_FLAGS: &[char] = &['k', 'm', 'p', 'c', 'o', 'W', 'r', 'n'];

/// The short switches in one pytest argv token, the way argparse expands a
/// cluster: `-sv` -> `['s', 'v']`, `-xrA` -> `['x', 'r']` (`A` is `-r`'s value).
/// Empty for long options, a bare `-`, and positionals.
pub(crate) fn short_switches(arg: &str) -> Vec<char> {
    let Some(rest) = arg.strip_prefix('-') else {
        return Vec::new();
    };
    if rest.starts_with('-') {
        return Vec::new();
    }
    let mut out = Vec::new();
    for c in rest.chars() {
        out.push(c);
        if SHORT_VALUE_FLAGS.contains(&c) {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests;
