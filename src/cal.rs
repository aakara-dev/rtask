//! Calendar maths without a date crate. Days are counted from 1970-01-01
//! (day 0).
//!
//! Local time: the system zone file (`/etc/localtime`, TZif) is read
//! directly, because the C library's `tzset()` costs ~0.3-0.5ms per process
//! on macOS, a fifth of a whole `rtask list`. Anything the reader is not
//! sure about (a `TZ` variable, leap-second files, DST rules past the
//! file's last listed transition, i.e. ~2037) goes to `localtime_r`.

use std::sync::{Once, OnceLock};

// POSIX; not bound by the libc crate.
unsafe extern "C" {
    fn tzset();
}
use std::time::{SystemTime, UNIX_EPOCH};

/// Days since 1970-01-01 for a proleptic Gregorian date. `d` may run past the
/// end of the month (or be below 1); the result rolls over like SQLite's.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    // Howard Hinnant's algorithm, with the day added at the end so it can
    // overflow the month.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468 + (d - 1)
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// 0 = Sunday ... 6 = Saturday (SQLite's `weekday N` numbering).
pub fn weekday(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

/// `days` plus `n` calendar months, SQLite style: the day of month is kept
/// and overflows forward (Jan 31 + 1 month = Mar 3 in a common year).
pub fn add_months(days: i64, n: i64) -> i64 {
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + n;
    days_from_civil(total.div_euclid(12), total.rem_euclid(12) + 1, d)
}

/// Parses `YYYY-MM-DD`, rejecting dates that don't exist (2026-02-30).
pub fn parse_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (
        s[0..4].parse().ok()?,
        s[5..7].parse().ok()?,
        s[8..10].parse().ok()?,
    );
    if !(1..=12).contains(&m) || d < 1 {
        return None;
    }
    let days = days_from_civil(y, m, d);
    (civil_from_days(days) == (y, m, d)).then_some(days)
}

pub fn fmt_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The system zone as listed transitions: `offsets[types[i]]` applies from
/// `times[i]` until the next one.
struct Zone {
    times: Vec<i64>,
    types: Vec<u8>,
    /// UTC offsets in seconds, by local-time type.
    offsets: Vec<i32>,
    /// Offset after the last transition, when it is fixed (no DST rule).
    tail: Option<i32>,
}

impl Zone {
    fn offset(&self, ts: i64) -> Option<i32> {
        let i = self.times.partition_point(|&t| t <= ts);
        if i == self.times.len() {
            // After the last transition (or there are none): the footer rule.
            return self.tail;
        }
        let ty = if i == 0 { 0 } else { self.types[i - 1] };
        self.offsets.get(usize::from(ty)).copied()
    }

    /// Parses a TZif file (RFC 8536), version 2 or later. None for anything
    /// it doesn't handle; the caller then uses libc.
    fn parse(b: &[u8]) -> Option<Self> {
        let be32 = |at: usize| -> Option<usize> {
            Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
        };
        let counts = |at: usize| -> Option<[usize; 6]> {
            if b.get(at..at + 4)? != b"TZif" {
                return None;
            }
            Some([
                be32(at + 20)?,
                be32(at + 24)?,
                be32(at + 28)?,
                be32(at + 32)?,
                be32(at + 36)?,
                be32(at + 40)?,
            ])
        };
        if *b.get(4)? < b'2' {
            return None;
        }
        // Skip the 32-bit block to the 64-bit one.
        let [isut, isstd, leap, time, typ, chr] = counts(0)?;
        let v2 = 44 + time * 5 + typ * 6 + chr + leap * 8 + isstd + isut;
        let [isut, isstd, leap, time, typ, chr] = counts(v2)?;
        if leap > 0 {
            return None; // "right/" zones count leap seconds
        }
        let mut at = v2 + 44;
        let times = (0..time)
            .map(|i| {
                let o = at + i * 8;
                Some(i64::from_be_bytes(b.get(o..o + 8)?.try_into().ok()?))
            })
            .collect::<Option<Vec<_>>>()?;
        at += time * 8;
        let types = b.get(at..at + time)?.to_vec();
        at += time;
        let offsets = (0..typ)
            .map(|i| {
                let o = at + i * 6;
                Some(i32::from_be_bytes(b.get(o..o + 4)?.try_into().ok()?))
            })
            .collect::<Option<Vec<_>>>()?;
        at += typ * 6 + chr + isstd + isut;
        if types.iter().any(|&t| usize::from(t) >= offsets.len()) || offsets.is_empty() {
            return None;
        }
        let footer = b.get(at..)?.strip_prefix(b"\n")?;
        let footer = std::str::from_utf8(footer).ok()?.trim_end_matches('\n');
        let tail = if footer.is_empty() {
            // No rule: the last type stays in force.
            Some(offsets[usize::from(*types.last().unwrap_or(&0))])
        } else {
            fixed_posix_offset(footer)
        };
        Some(Self {
            times,
            types,
            offsets,
            tail,
        })
    }
}

/// UTC offset of a POSIX TZ string with no DST part (`IST-5:30`,
/// `<+0530>-5:30`, `UTC0`). None if it has a DST rule or doesn't parse.
fn fixed_posix_offset(s: &str) -> Option<i32> {
    let rest = if let Some(r) = s.strip_prefix('<') {
        &r[r.find('>')? + 1..]
    } else {
        let n = s.find(|c: char| !c.is_ascii_alphabetic())?;
        if n < 3 {
            return None;
        }
        &s[n..]
    };
    let (sign, rest) = match rest.as_bytes().first()? {
        b'-' => (-1, &rest[1..]),
        b'+' => (1, &rest[1..]),
        _ => (1, rest),
    };
    let mut secs = 0i32;
    let mut parts = 0;
    for (i, p) in rest.split(':').enumerate() {
        if i > 2 || p.is_empty() || p.len() > 3 || !p.bytes().all(|c| c.is_ascii_digit()) {
            return None; // includes anything with a DST name or rule
        }
        secs += p.parse::<i32>().ok()? * [3600, 60, 1][i];
        parts += 1;
    }
    // POSIX offsets are west-positive; UTC offsets east-positive.
    (parts > 0).then_some(-sign * secs)
}

fn system_zone() -> Option<&'static Zone> {
    static ZONE: OnceLock<Option<Zone>> = OnceLock::new();
    ZONE.get_or_init(|| {
        if std::env::var_os("TZ").is_some() {
            return None;
        }
        Zone::parse(&std::fs::read("/etc/localtime").ok()?)
    })
    .as_ref()
}

/// Local (days, hour, minute) for a Unix timestamp.
pub fn local(ts: i64) -> (i64, i64, i64) {
    if let Some(off) = system_zone().and_then(|z| z.offset(ts)) {
        let t = ts + i64::from(off);
        let secs = t.rem_euclid(86_400);
        return (t.div_euclid(86_400), secs / 3600, secs / 60 % 60);
    }
    libc_local(ts)
}

fn libc_local(ts: i64) -> (i64, i64, i64) {
    static TZ: Once = Once::new();
    // localtime_r is not required to read TZ itself; tzset does, once.
    TZ.call_once(|| unsafe { tzset() });
    // The libc crate marks time_t deprecated on musl because it changes to
    // 64-bit on 32-bit targets; every target we build is 64-bit already.
    #[allow(deprecated)]
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        let days = ts.div_euclid(86_400);
        let secs = ts.rem_euclid(86_400);
        return (days, secs / 3600, secs / 60 % 60);
    }
    let days = days_from_civil(
        i64::from(tm.tm_year) + 1900,
        i64::from(tm.tm_mon) + 1,
        i64::from(tm.tm_mday),
    );
    (days, i64::from(tm.tm_hour), i64::from(tm.tm_min))
}

pub fn today() -> i64 {
    local(now()).0
}

/// `YYYY-MM-DD HH:MM` in local time.
pub fn fmt_local(ts: i64) -> String {
    let (days, h, m) = local(ts);
    format!("{} {h:02}:{m:02}", fmt_date(days))
}

/// RFC 3339 UTC: `YYYY-MM-DDTHH:MM:SSZ`.
pub fn fmt_utc(ts: i64) -> String {
    let secs = ts.rem_euclid(86_400);
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        fmt_date(ts.div_euclid(86_400)),
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> i64 {
        parse_date(s).unwrap()
    }

    #[test]
    fn civil_roundtrip() {
        assert_eq!(d("1970-01-01"), 0);
        assert_eq!(fmt_date(d("2024-02-29")), "2024-02-29");
        for z in -800_000..800_000 {
            let (y, m, dd) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, dd), z);
        }
        for bad in [
            "2026-02-29",
            "2026-02-30",
            "2026-13-01",
            "2026-00-10",
            "2026-1-01",
        ] {
            assert!(parse_date(bad).is_none(), "{bad}");
        }
    }

    /// Expected values from SQLite's `date()` (the previous implementation).
    #[test]
    fn matches_sqlite() {
        assert_eq!(fmt_date(add_months(d("2026-01-31"), 1)), "2026-03-03");
        assert_eq!(fmt_date(add_months(d("2024-01-31"), 1)), "2024-03-02");
        assert_eq!(fmt_date(add_months(d("2026-11-30"), 3)), "2027-03-02");
        assert_eq!(fmt_date(add_months(d("2026-12-31"), 2)), "2027-03-03");
        assert_eq!(fmt_date(add_months(d("2024-02-29"), 12)), "2025-03-01");
        assert_eq!(fmt_date(add_months(d("2026-12-14"), -1)), "2026-11-14");
        assert_eq!(weekday(d("2026-12-14")), 1, "a Monday");
        assert_eq!(weekday(d("2026-12-20")), 0, "a Sunday");
    }

    fn zone(name: &str) -> Option<Zone> {
        let b = std::fs::read(format!("/usr/share/zoneinfo/{name}")).ok()?;
        Some(Zone::parse(&b).expect(name))
    }

    #[test]
    fn zone_files() {
        let at = |date: &str, h: i64| (d(date) * 24 + h) * 3600;
        let Some(ny) = zone("America/New_York") else {
            return; // no tzdata on this machine
        };
        assert_eq!(ny.offset(at("2026-01-15", 12)), Some(-5 * 3600));
        assert_eq!(ny.offset(at("2026-07-01", 12)), Some(-4 * 3600));
        // DST starts 2026-03-08 at 02:00 EST = 07:00 UTC.
        assert_eq!(ny.offset(at("2026-03-08", 7) - 1), Some(-5 * 3600));
        assert_eq!(ny.offset(at("2026-03-08", 7)), Some(-4 * 3600));
        // Past the listed transitions a DST rule applies: hand it to libc.
        assert_eq!(ny.offset(at("2045-07-01", 12)), None);

        let kol = zone("Asia/Kolkata").unwrap();
        assert_eq!(kol.offset(at("2026-12-14", 0)), Some(19_800));
        assert_eq!(kol.offset(at("2090-01-01", 0)), Some(19_800));

        let lh = zone("Australia/Lord_Howe").unwrap();
        assert_eq!(lh.offset(at("2026-01-15", 0)), Some(11 * 3600));
        assert_eq!(lh.offset(at("2026-07-15", 0)), Some(10 * 3600 + 1800));
        let lon = zone("Europe/London").unwrap();
        assert_eq!(lon.offset(at("2026-07-01", 12)), Some(3600));
        assert_eq!(lon.offset(at("2026-12-01", 12)), Some(0));
        assert_eq!(zone("UTC").unwrap().offset(at("2030-01-01", 0)), Some(0));
    }

    #[test]
    fn posix_fixed_offsets() {
        assert_eq!(fixed_posix_offset("IST-5:30"), Some(19_800));
        assert_eq!(fixed_posix_offset("<+0545>-5:45"), Some(20_700));
        assert_eq!(fixed_posix_offset("<-03>3"), Some(-3 * 3600));
        assert_eq!(fixed_posix_offset("UTC0"), Some(0));
        assert_eq!(fixed_posix_offset("EST5EDT,M3.2.0,M11.1.0"), None);
        assert_eq!(fixed_posix_offset("GMT0BST,M3.5.0/1,M10.5.0"), None);
        assert_eq!(fixed_posix_offset("X1"), None);
    }

    /// The fast path must agree with the C library for this machine's zone.
    #[test]
    fn matches_libc_for_system_zone() {
        let start = d("1971-01-01") * 86_400;
        let end = d("2036-12-31") * 86_400;
        let mut ts = start;
        while ts < end {
            assert_eq!(local(ts), libc_local(ts), "at {ts}");
            ts += 25_013; // ~7h, coprime with a day
        }
    }

    /// Run with `TZ=Area/City cargo test` to check the reader against libc
    /// for that zone (libc honours TZ; the reader is fed the same file).
    #[test]
    fn matches_libc_for_tz_env() {
        let Ok(name) = std::env::var("TZ") else {
            return;
        };
        let Some(z) = zone(name.trim_start_matches(':')) else {
            return;
        };
        let (mut ts, end) = (d("1971-01-01") * 86_400, d("2060-12-31") * 86_400);
        let mut checked = 0;
        while ts < end {
            if let Some(off) = z.offset(ts) {
                let t = ts + i64::from(off);
                let fast = (
                    t.div_euclid(86_400),
                    t.rem_euclid(86_400) / 3600,
                    t.rem_euclid(3600) / 60,
                );
                assert_eq!(fast, libc_local(ts), "{name} at {ts}");
                checked += 1;
            }
            ts += 25_013;
        }
        assert!(checked > 50_000, "{checked}");
    }

    #[test]
    fn utc_format() {
        assert_eq!(fmt_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(fmt_utc(1_797_234_492), "2026-12-14T07:48:12Z");
    }
}
