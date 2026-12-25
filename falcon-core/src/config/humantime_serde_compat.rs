use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub(super) fn serialize<S: Serializer>(value: &Duration, ser: S) -> Result<S::Ok, S::Error> {
    let ms = value.as_millis();
    if ms.is_multiple_of(1_000) {
        format!("{}s", ms / 1_000).serialize(ser)
    } else {
        format!("{ms}ms").serialize(ser)
    }
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Duration, D::Error> {
    use serde::de::Error;
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Str(String),
        Number(u64),
    }
    match Repr::deserialize(de)? {
        Repr::Number(secs) => Ok(Duration::from_secs(secs)),
        Repr::Str(s) => parse(&s).map_err(D::Error::custom),
    }
}

fn parse(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if let Some(rest) = s.strip_suffix("ms") {
        return rest
            .trim()
            .parse::<u64>()
            .map(Duration::from_millis)
            .map_err(|e| format!("invalid milliseconds in {s:?}: {e}"));
    }
    if let Some(rest) = s.strip_suffix('s') {
        return rest
            .trim()
            .parse::<u64>()
            .map(Duration::from_secs)
            .map_err(|e| format!("invalid seconds in {s:?}: {e}"));
    }
    if let Some(rest) = s.strip_suffix('m') {
        return rest
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("invalid minutes in {s:?}: {e}"))
            .and_then(|m| checked_secs(m, 60, s))
            .map(Duration::from_secs);
    }
    if let Some(rest) = s.strip_suffix('h') {
        return rest
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("invalid hours in {s:?}: {e}"))
            .and_then(|h| checked_secs(h, 3_600, s))
            .map(Duration::from_secs);
    }
    if let Some(rest) = s.strip_suffix('d') {
        return rest
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("invalid days in {s:?}: {e}"))
            .and_then(|d| checked_secs(d, 86_400, s))
            .map(Duration::from_secs);
    }
    // Fall back to plain integer seconds.
    s.parse::<u64>()
        .map(Duration::from_secs)
        .map_err(|e| format!("invalid duration {s:?}: {e}"))
}

/// `value * unit_secs` with overflow reported as a malformed-duration
/// error (the same path as any other unparseable string) rather than an
/// arithmetic panic/wrap.
fn checked_secs(value: u64, unit_secs: u64, input: &str) -> Result<u64, String> {
    value
        .checked_mul(unit_secs)
        .ok_or_else(|| format!("duration {input:?} overflows the representable range"))
}
