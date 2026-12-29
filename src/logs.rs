use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

/// Daily log files older than this are deleted.
const KEEP_DAYS: i64 = 30;

/// Held while writing. The value is the day of the last clean-up.
static LOG_WRITE_LOCK: Mutex<i64> = Mutex::new(0);
static REGISTERED_SECRETS: OnceLock<RwLock<Vec<String>>> = OnceLock::new();

/// Register a runtime credential for exact-value redaction. Values are kept in
/// memory only and never written to disk.
pub fn register_secret(value: &str) {
    let value = value.trim();
    if value.len() < 4 {
        return;
    }
    let secrets = REGISTERED_SECRETS.get_or_init(|| RwLock::new(Vec::new()));
    if let Ok(mut values) = secrets.write() {
        if !values.iter().any(|known| known == value) {
            values.push(value.to_string());
        }
    }
}

pub fn append(message: &str) {
    let message = redact(message).replace(['\r', '\n'], " ");
    let mut cleaned = LOG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = ensure_logs_dir();
    let now = crate::app::unix_now();
    let today = (now / 86_400) as i64;
    if *cleaned != today {
        *cleaned = today;
        remove_old_logs(&dir, today);
    }
    let path = dir.join(format!("{}.log", day_stamp(today)));
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{}  {}", timestamp(now), message);
    }
}

fn redact(message: &str) -> String {
    let mut output = message.to_string();
    if let Some(secrets) = REGISTERED_SECRETS.get() {
        if let Ok(values) = secrets.read() {
            for secret in values.iter() {
                output = output.replace(secret, "[REDACTED]");
            }
        }
    }
    for key in [
        "device_token",
        "poll_token",
        "s3_secret_key",
        "secret_access_key",
        "s3_access_key",
        "authorization",
        "x-amz-security-token",
        "password",
    ] {
        output = redact_named_value(&output, key);
    }
    output
}

fn redact_named_value(input: &str, key: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) =
        find_ascii_case_insensitive(&input.as_bytes()[cursor..], key.as_bytes())
    {
        let key_start = cursor + relative;
        let key_end = key_start + key.len();
        output.push_str(&input[cursor..key_end]);
        let bytes = input.as_bytes();
        let mut separator = key_end;
        while separator < bytes.len() && matches!(bytes[separator], b'"' | b'\'' | b' ' | b'\t') {
            separator += 1;
        }
        if separator >= bytes.len() || !matches!(bytes[separator], b':' | b'=') {
            cursor = key_end;
            continue;
        }
        separator += 1;
        while separator < bytes.len() && matches!(bytes[separator], b' ' | b'\t') {
            separator += 1;
        }
        output.push_str(&input[key_end..separator]);
        let quote = bytes
            .get(separator)
            .copied()
            .filter(|b| *b == b'"' || *b == b'\'');
        if quote.is_some() {
            output.push(bytes[separator] as char);
            separator += 1;
        }
        output.push_str("[REDACTED]");
        let mut value_end = separator;
        while value_end < bytes.len() {
            let byte = bytes[value_end];
            if quote.map_or(matches!(byte, b',' | b' ' | b'\t' | b'}'), |q| byte == q) {
                break;
            }
            value_end += 1;
        }
        cursor = value_end;
    }
    output.push_str(&input[cursor..]);
    output
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| {
        window
            .iter()
            .zip(needle)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

pub fn ensure_logs_dir() -> PathBuf {
    let dir = logs_dir();
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Logs live in the app data folder on every system, never beside the
/// executable (on macOS that would break the app signature).
fn logs_dir() -> PathBuf {
    crate::paths::app_support_dir().join("logs")
}

/// Delete the daily files from more than `KEEP_DAYS` ago. Other files stay.
fn remove_old_logs(dir: &Path, today: i64) {
    let oldest = day_stamp(today - KEEP_DAYS);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(day) = name.to_str().and_then(|name| name.strip_suffix(".log")) else {
            continue;
        };
        let is_day = day.len() == 10
            && day.bytes().enumerate().all(|(i, b)| match i {
                4 | 7 => b == b'-',
                _ => b.is_ascii_digit(),
            });
        if is_day && day < oldest.as_str() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn day_stamp(days: i64) -> String {
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

fn timestamp(secs: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

/// Days since 1970-01-01 for a date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The other way round.
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_convert_both_ways() {
        assert_eq!(day_stamp(0), "1970-01-01");
        for days in [-1, 11_016, 11_017, 20_816] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y.into(), m.into(), d.into()), days);
        }
    }

    #[test]
    fn only_old_daily_logs_are_deleted() {
        let dir = std::env::temp_dir().join(format!("bst-logs-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let today = days_from_civil(2026, 3, 31);
        for name in ["2026-02-28.log", "2026-03-01.log", "2026-03-31.log", "notes.log", "2020-01-01.txt"] {
            fs::write(dir.join(name), "x").unwrap();
        }
        remove_old_logs(&dir, today);
        let mut left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["2020-01-01.txt", "2026-03-01.log", "2026-03-31.log", "notes.log"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacts_structured_and_registered_credentials() {
        register_secret("literal-secret-123");
        let line = redact(r#"device_token=abc s3_secret_key: \"def\", note=literal-secret-123"#);
        assert!(!line.contains("abc"));
        assert!(!line.contains("def"));
        assert!(!line.contains("literal-secret-123"));
        assert!(line.contains("note="));
    }

    #[test]
    fn leaves_non_secret_fields_intact() {
        assert_eq!(
            redact_named_value("status=approved remote_folder=Customer", "device_token"),
            "status=approved remote_folder=Customer"
        );
    }
}
