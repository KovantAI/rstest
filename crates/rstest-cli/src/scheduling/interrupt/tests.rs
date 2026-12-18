use super::*;

#[test]
fn names_the_two_caught_signals() {
    assert_eq!(name(libc::SIGINT), "SIGINT");
    assert_eq!(name(libc::SIGTERM), "SIGTERM");
    assert_eq!(name(99), "signal 99");
}
