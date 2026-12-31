use super::*;

#[test]
fn parse_duration_secs_units_and_errors() {
    assert_eq!(parse_duration_secs("45").unwrap(), 45); // bare = seconds
    assert_eq!(parse_duration_secs("30s").unwrap(), 30);
    assert_eq!(parse_duration_secs("5m").unwrap(), 300);
    assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
    assert_eq!(parse_duration_secs("30d").unwrap(), 30 * 86400);
    assert_eq!(parse_duration_secs("1w").unwrap(), 7 * 86400);
    assert!(parse_duration_secs("10y").is_err()); // unknown unit
    assert!(parse_duration_secs("abc").is_err()); // no number
}

#[test]
fn ago_buckets() {
    let now = 100 * 24 * 60 * 60;
    assert_eq!(ago(now, now), "just now");
    assert_eq!(ago(now - 120, now), "2m ago");
    assert_eq!(ago(now - 3 * 60 * 60, now), "3h ago");
    assert_eq!(ago(now - 5 * 24 * 60 * 60, now), "5d ago");
    // Future epoch (skew) never goes negative.
    assert_eq!(ago(now + 999, now), "just now");
}

#[test]
fn ago_bucket_boundaries() {
    let now = 100 * 24 * 60 * 60;
    assert_eq!(ago(now - 59, now), "just now");
    assert_eq!(ago(now - 60, now), "1m ago");
    assert_eq!(ago(now - (60 * 60 - 1), now), "59m ago");
    assert_eq!(ago(now - 60 * 60, now), "1h ago");
    assert_eq!(ago(now - (24 * 60 * 60 - 1), now), "23h ago");
    assert_eq!(ago(now - 24 * 60 * 60, now), "1d ago");
    // A zeroed epoch is a real (huge) age, not a panic.
    assert_eq!(ago(0, now), "100d ago");
}

#[test]
fn epoch_day_counts_from_1970_across_leap_years() {
    use super::epoch_day;
    assert_eq!(epoch_day(1970, 1, 1), 0);
    assert_eq!(epoch_day(1969, 12, 31), -1);
    assert_eq!(epoch_day(2000, 3, 1), 11_017);
    assert_eq!(epoch_day(2028, 3, 1) - epoch_day(2028, 2, 28), 2); // leap
    assert_eq!(epoch_day(2100, 3, 1) - epoch_day(2100, 2, 28), 1); // not leap
    assert_eq!(epoch_day(2027, 1, 1) - epoch_day(2026, 12, 31), 1);
}
