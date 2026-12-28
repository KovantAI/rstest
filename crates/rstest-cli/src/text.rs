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

/// Strip the CR from every CRLF so a CRLF working tree and its LF blob hash equal
/// under git's autocrlf/text filters (the drift hashes must agree, but a real
/// content edit still changes the hash). Exotic clean/smudge filters just fall back.
pub(crate) fn normalize_newlines(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            i += 1; // drop the CR, keep the following LF
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Lowercase hex of raw bytes. Replaces the `{:x}` formatting `sha2` 0.11's
/// `Array` digest output no longer implements.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests;
