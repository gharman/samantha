//! Small helpers: time, identifiers, and Python-style formatting, so that the
//! messages read the same as those of the Python version.

use std::hash::{BuildHasher, Hasher};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

/// Lock a mutex and ignore poison: a panic on one of Samantha's threads must not
/// spread to the others.
pub(crate) fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Seconds since the epoch.
pub(crate) fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// (year, month, day, hour, minute, second, microsecond) in UTC.
fn utc(micros: u128) -> (i64, u32, u32, u32, u32, u32, u32) {
    let seconds = (micros / 1_000_000) as i64;
    let (days, rest) = (
        seconds.div_euclid(86_400),
        seconds.rem_euclid(86_400) as u32,
    );
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month,
        day,
        rest / 3_600,
        rest / 60 % 60,
        rest % 60,
        (micros % 1_000_000) as u32,
    )
}

fn micros() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros())
        .unwrap_or(0)
}

/// `2026-10-10T12:34:56.123456+00:00`
pub(crate) fn iso_now() -> String {
    let (y, mo, d, h, mi, s, us) = utc(micros());
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{us:06}+00:00")
}

/// `20261010T123456Z`
pub(crate) fn compact_now() -> String {
    let (y, mo, d, h, mi, s, _) = utc(micros());
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

/// Random hexadecimal identifier of `digits` characters (at most 16).
pub(crate) fn hex_id(digits: usize) -> String {
    // RandomState is seeded by the operating system and differs per instance.
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(micros());
    format!("{:016x}", hasher.finish())[..digits.min(16)].to_string()
}

/// Python's `repr()` of a string, for messages.
pub(crate) fn repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python's `{:g}` for the settings and durations that messages show.
pub(crate) fn short_number(value: f64) -> String {
    if !value.is_finite() || (value != 0.0 && !(1e-4..1e6).contains(&value.abs())) {
        return format!("{value:?}");
    }
    let digits = 5 - value.abs().max(1e-4).log10().floor() as i32;
    let text = format!("{value:.*}", digits.clamp(0, 12) as usize);
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

/// The first `limit` characters (never cuts inside a character).
pub(crate) fn clip(text: &str, limit: usize) -> &str {
    match text.char_indices().nth(limit) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// Call host code without letting its panic reach one of Samantha's threads.
pub(crate) fn guarded<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|payload| {
        let text = payload
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".into());
        format!("panicked: {text}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_civil() {
        assert_eq!(utc(0), (1970, 1, 1, 0, 0, 0, 0));
        assert_eq!(utc(1_709_210_096_000_007), (2024, 2, 29, 12, 34, 56, 7));
        assert_eq!(utc(1_798_761_599_000_000), (2026, 12, 31, 23, 59, 59, 0));
        assert!(iso_now().ends_with("+00:00"));
    }

    #[test]
    fn numbers_and_strings_read_as_in_python() {
        assert_eq!(short_number(600.0), "600");
        assert_eq!(short_number(0.25), "0.25");
        assert_eq!(short_number(29.5), "29.5");
        assert_eq!(repr("^too hard\\b"), "'^too hard\\\\b'");
        assert_eq!(repr("it's"), "\"it's\"");
        assert_eq!(clip("h\u{e9}llo", 2), "h\u{e9}");
        assert_eq!(hex_id(8).len(), 8);
        assert_ne!(hex_id(10), hex_id(10));
    }

    #[test]
    fn a_panic_becomes_an_error() {
        assert_eq!(guarded(|| 3), Ok(3));
        assert_eq!(
            guarded(|| panic!("no")),
            Err::<(), _>("panicked: no".into())
        );
    }
}
