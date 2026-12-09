//! Kleine Helfer ohne eigene Abhängigkeiten: Log, Zeit, Namen.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[macro_export]
macro_rules! log {
    ($($t:tt)*) => {{
        let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let s = d.as_secs();
        eprintln!("{:02}:{:02}:{:02}.{:03} UTC  {}", (s / 3600) % 24, (s / 60) % 60, s % 60, d.subsec_millis(), format!($($t)*));
    }};
}

/// f64 in einem AtomicU64
#[derive(Default)]
pub struct AtomicF64(AtomicU64);
impl AtomicF64 {
    pub fn set(&self, v: f64) {
        self.0.store(v.to_bits(), Relaxed)
    }
    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Relaxed))
    }
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

pub fn unix_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

/// Zeitpunkt (ms seit 1970) als ISO 8601 in UTC
pub fn iso(ms: i64) -> String {
    let (y, m, d) = civil_from_days(ms.div_euclid(86_400_000));
    let t = ms.rem_euclid(86_400_000);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", t / 3_600_000, (t / 60_000) % 60, (t / 1000) % 60, t % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn iso_time() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_796_253_378_123), "2026-12-02T23:16:18.123Z");
    }
}

/// Teil eines Namens: klein, nur a-z 0-9 _ - (wie in der Kreuzschiene)
pub fn teil(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .collect();
    let t = t.trim_matches('-').to_string();
    if t.is_empty() { "x".into() } else { t }
}

/// Für Dateinamen: Umlaute umschreiben, sonst wie teil(), höchstens 60 Zeichen
pub fn dateiteil(s: &str) -> String {
    let s = s.replace('ä', "ae").replace('ö', "oe").replace('ü', "ue").replace('Ä', "Ae").replace('Ö', "Oe").replace('Ü', "Ue").replace('ß', "ss");
    let t: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c.to_ascii_lowercase() } else { '_' }).collect();
    let mut t = t.split('_').filter(|x| !x.is_empty()).collect::<Vec<_>>().join("_");
    t.truncate(60);
    if t.is_empty() { "aufnahme".into() } else { t }
}

/// Wert als Text (Zahl oder Zeichenkette)
pub fn txt(v: Option<&serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}
