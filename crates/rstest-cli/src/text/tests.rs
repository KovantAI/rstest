use super::{is_zero, nodeid_file, plural, truncate_on_boundary};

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
