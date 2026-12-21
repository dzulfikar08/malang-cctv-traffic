//! ISO-8601 timestamps in WIB (UTC+7, no DST), e.g. 2026-12-21T21:23:28+07:00.

use std::time::{SystemTime, UNIX_EPOCH};

/// Days since 1970-01-01 -> (year, month, day). Howard Hinnant's algorithm.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

pub fn fmt_wib(unix: i64) -> String {
    let t = unix + 7 * 3600;
    let (y, m, d) = civil(t.div_euclid(86_400));
    let s = t.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+07:00", s / 3600, s / 60 % 60, s % 60)
}

pub fn now_wib() -> String {
    fmt_wib(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_instant() {
        // 2026-12-21T14:23:28Z
        assert_eq!(super::fmt_wib(1_797_863_008), "2026-12-21T21:23:28+07:00");
        assert_eq!(super::fmt_wib(0), "1970-01-01T07:00:00+07:00");
    }
}
