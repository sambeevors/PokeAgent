use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use serde_json::Value;

/// Wall-clock time in milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Milliseconds since the epoch for a system timestamp (a file's mtime).
pub fn system_time_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Parse a timestamp string the way session logs write them: ISO 8601 with an
/// offset (`2026-04-15T10:00:00.123Z`). A date-time with no offset is local
/// time, and a bare date is midnight UTC.
pub fn parse_timestamp_str(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }
    if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        return Local
            .from_local_datetime(&naive)
            .earliest()
            .map(|dt| dt.timestamp_millis());
    }
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    None
}

/// Parse a JSON `timestamp` field: an ISO string, or epoch milliseconds.
/// `None` when absent or unreadable.
pub fn parse_timestamp(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::String(s) => parse_timestamp_str(s),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_iso_timestamps() {
        assert_eq!(parse_timestamp_str("1970-01-01T00:00:01Z"), Some(1_000));
        assert_eq!(
            parse_timestamp_str("2026-04-15T10:00:00.250Z"),
            Some(1_776_247_200_250)
        );
        assert_eq!(
            parse_timestamp_str("2026-04-15T12:00:00+02:00"),
            Some(1_776_247_200_000)
        );
        assert_eq!(parse_timestamp_str("2026-04-15"), Some(1_776_211_200_000));
        assert_eq!(parse_timestamp_str("not a date"), None);
    }
}
