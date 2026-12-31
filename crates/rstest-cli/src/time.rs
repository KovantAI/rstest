//! Wall-clock epoch helpers, and durations as text. `SystemTime::now().duration_since(UNIX_EPOCH)`
//! only errors if the clock is before 1970; every caller treats that as 0, so
//! centralize the pattern rather than repeat the `.map(..).unwrap_or(0)` dance.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

/// Seconds since the Unix epoch (0 if the clock predates it).
pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Nanoseconds since the Unix epoch (0 if the clock predates it). Used where a
/// high-resolution, monotonic-enough token is wanted (run uids, tmp names,
/// shuffle seeds).
pub fn now_epoch_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Days from the Unix epoch to a proleptic Gregorian date (UTC).
pub(crate) fn epoch_day(year: i64, month: i64, day: i64) -> i64 {
    // Years start in March, so a leap day is the last day of its year.
    let (y, m) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day
        - 719_469
}

/// Render an epoch as a coarse "Nd ago" / "Nh ago" relative to `now`. A future
/// or zeroed epoch (clock skew) reads as "just now" rather than a negative age.
pub(crate) fn ago(epoch: u64, now: u64) -> String {
    let secs = now.saturating_sub(epoch);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 60 * 60 {
        format!("{}m ago", secs / 60)
    } else if secs < 24 * 60 * 60 {
        format!("{}h ago", secs / (60 * 60))
    } else {
        format!("{}d ago", secs / (24 * 60 * 60))
    }
}

/// Parse a duration: a bare integer is seconds; a trailing `s`/`m`/`h`/`d`/`w`
/// scales it. Used by `cache-compact --max-age` and `--deadline`.
pub(crate) fn parse_duration_secs(s: &str) -> Result<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: u64 = num.parse().with_context(|| {
        format!("invalid duration {s:?} (expected a number, optional s/m/h/d/w)")
    })?;
    let mult = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        "w" => 7 * 24 * 60 * 60,
        other => anyhow::bail!("invalid duration unit {other:?} in {s:?} (use s/m/h/d/w)"),
    };
    Ok(n.saturating_mul(mult))
}

#[cfg(test)]
mod tests;
