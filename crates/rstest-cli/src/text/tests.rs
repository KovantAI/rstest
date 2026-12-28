use super::{hex_encode, is_zero, nodeid_file, normalize_newlines, plural, truncate_on_boundary};

#[test]
fn nodeid_file_strips_at_first_colons() {
    assert_eq!(
        nodeid_file("tests/test_x.py::TestC::test_m[a::b]"),
        "tests/test_x.py"
    );
    assert_eq!(nodeid_file("tests/test_x.py"), "tests/test_x.py");
    assert_eq!(nodeid_file(""), "");
}

#[test]
fn shorter_than_max_untouched() {
    let mut s = "hello".to_string();
    truncate_on_boundary(&mut s, 20_000);
    assert_eq!(s, "hello");
}

#[test]
fn ascii_cuts_exactly() {
    let mut s = "abcdef".to_string();
    truncate_on_boundary(&mut s, 3);
    assert_eq!(s, "abc");
}

#[test]
fn multibyte_at_boundary_does_not_panic() {
    // "é" is 2 bytes (0xC3 0xA9). Cutting at byte 1 would split it.
    let mut s = "aé".to_string(); // bytes: a(1) + é(2) = 3
    truncate_on_boundary(&mut s, 2); // byte 2 is mid-'é'
    assert_eq!(s, "a"); // backs up to the boundary at byte 1
    assert!(s.len() <= 2);
}

#[test]
fn cut_on_exact_boundary_keeps_char() {
    let mut s = "aé".to_string();
    truncate_on_boundary(&mut s, 3); // exactly the full string
    assert_eq!(s, "aé");
}

#[test]
fn multibyte_first_char_over_limit_yields_empty() {
    let mut s = "€xyz".to_string(); // '€' is 3 bytes
    truncate_on_boundary(&mut s, 2); // no boundary in (0,2] except 0
    assert_eq!(s, "");
}

#[test]
fn plural_suffix_except_for_one() {
    assert_eq!(plural(0u32), "s");
    assert_eq!(plural(1u32), "");
    assert_eq!(plural(2i64), "s");
}

#[test]
fn is_zero_for_ints_and_floats() {
    assert!(is_zero(&0u32));
    assert!(!is_zero(&1u64));
    assert!(is_zero(&0.0f64));
    assert!(is_zero(&-0.0f64));
    assert!(!is_zero(&0.1f64));
}

#[test]
fn newline_normalization_makes_crlf_and_lf_hash_equal() {
    // The whole point: CRLF working tree and LF blob must normalize equal.
    assert_eq!(normalize_newlines(b"a\r\nb\r\n"), b"a\nb\n");
    assert_eq!(normalize_newlines(b"a\nb\n"), b"a\nb\n");
    // A lone CR (old-Mac, or mid-line) is NOT a line ending git rewrites,
    // so it is preserved - only CR immediately before LF is dropped.
    assert_eq!(normalize_newlines(b"a\rb"), b"a\rb");
    assert_eq!(normalize_newlines(b"trailing\r"), b"trailing\r");
    // Content difference still survives normalization.
    assert_ne!(normalize_newlines(b"x\r\n"), normalize_newlines(b"y\r\n"));
}

#[test]
fn hex_encode_pads_and_orders() {
    assert_eq!(hex_encode(&[]), "");
    assert_eq!(hex_encode(&[0x00]), "00");
    assert_eq!(hex_encode(&[0x0f]), "0f");
    assert_eq!(hex_encode(&[0xff]), "ff");
    assert_eq!(hex_encode(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
}

#[test]
fn hex_encode_matches_sha256_empty() {
    // Known SHA-256 of the empty input — guards the digest→hex path.
    let mut h = <sha2::Sha256 as sha2::Digest>::new();
    sha2::Digest::update(&mut h, b"");
    assert_eq!(
        hex_encode(&sha2::Digest::finalize(h)),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}
