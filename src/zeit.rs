//! Ortszeit über die C-Bibliothek (TZ=Europe/Berlin im Container, tzdata im Image).
//! Dateinamen, Zeitpläne und die Suche arbeiten in Ortszeit, Bus-Meldungen in UTC.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ort {
    pub j: i32,
    pub mo: u32,
    pub t: u32,
    pub h: u32,
    pub mi: u32,
    pub s: u32,
    /// 1 = Montag … 7 = Sonntag
    pub wtag: u32,
    /// Abstand zu UTC in Sekunden
    pub off_s: i64,
}

impl Ort {
    pub fn datum(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.j, self.mo, self.t)
    }
    pub fn uhr(&self) -> String {
        format!("{:02}:{:02}:{:02}", self.h, self.mi, self.s)
    }
    /// 2026-12-04T14:32:10+01:00
    pub fn iso(&self) -> String {
        let o = self.off_s.abs();
        format!("{}T{}{}{:02}:{:02}", self.datum(), self.uhr(), if self.off_s < 0 { '-' } else { '+' }, o / 3600, (o / 60) % 60)
    }
    pub fn sek_im_tag(&self) -> u32 {
        self.h * 3600 + self.mi * 60 + self.s
    }
}

pub fn ort(ms: i64) -> Ort {
    let t: libc::time_t = ms.div_euclid(1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    Ort {
        j: tm.tm_year + 1900,
        mo: (tm.tm_mon + 1) as u32,
        t: tm.tm_mday as u32,
        h: tm.tm_hour as u32,
        mi: tm.tm_min as u32,
        s: tm.tm_sec.min(59) as u32,
        wtag: if tm.tm_wday == 0 { 7 } else { tm.tm_wday as u32 },
        off_s: tm.tm_gmtoff as i64,
    }
}

/// Ortszeit → ms seit 1970 (bei der Zeitumstellung nimmt mktime die passende Seite)
pub fn ms_aus(j: i32, mo: u32, t: u32, h: u32, mi: u32, s: u32) -> i64 {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = j - 1900;
    tm.tm_mon = mo as i32 - 1;
    tm.tm_mday = t as i32;
    tm.tm_hour = h as i32;
    tm.tm_min = mi as i32;
    tm.tm_sec = s as i32;
    tm.tm_isdst = -1;
    unsafe { libc::mktime(&mut tm) as i64 * 1000 }
}

/// Beginn des Ortstages
pub fn tagesbeginn(ms: i64) -> i64 {
    let o = ort(ms);
    ms_aus(o.j, o.mo, o.t, 0, 0, 0)
}

/// "2026-12-04" → (j, mo, t)
pub fn datum_lesen(s: &str) -> Option<(i32, u32, u32)> {
    let mut p = s.trim().splitn(3, '-');
    let j = p.next()?.parse().ok()?;
    let mo = p.next()?.parse().ok().filter(|m| (1..=12).contains(m))?;
    let t = p.next()?.parse().ok().filter(|t| (1..=31).contains(t))?;
    Some((j, mo, t))
}

/// "14:32" oder "14:32:10" → Sekunden im Tag
pub fn uhr_lesen(s: &str) -> Option<u32> {
    let p: Vec<&str> = s.trim().split(':').collect();
    if p.len() < 2 || p.len() > 3 {
        return None;
    }
    let h: u32 = p[0].parse().ok().filter(|h| *h <= 24)?;
    let m: u32 = p[1].parse().ok().filter(|m| *m < 60)?;
    let s: u32 = if p.len() == 3 { p[2].parse().ok().filter(|s| *s < 60)? } else { 0 };
    let v = h * 3600 + m * 60 + s;
    (v <= 86_400).then_some(v)
}

/// "2026-12-04T14:32:10" (Ortszeit) oder ISO mit Z/Versatz → ms
pub fn zeitpunkt_lesen(s: &str) -> Option<i64> {
    let s = s.trim();
    let (d, rest) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let (j, mo, t) = datum_lesen(d)?;
    // Versatz oder Z am Ende?
    let (uhr, off): (&str, Option<i64>) = if let Some(u) = rest.strip_suffix('Z') {
        (u, Some(0))
    } else if let Some(i) = rest.rfind(['+', '-']).filter(|i| *i >= 5) {
        let o = &rest[i + 1..];
        let (oh, om) = o.split_once(':').unwrap_or((o, "0"));
        let v = oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60;
        (&rest[..i], Some(if &rest[i..i + 1] == "-" { -v } else { v }))
    } else {
        (rest, None)
    };
    let (uhr, ms_teil) = match uhr.split_once('.') {
        Some((u, f)) => (u, f.get(..3.min(f.len())).and_then(|f| format!("{f:0<3}").parse::<i64>().ok()).unwrap_or(0)),
        None => (uhr, 0),
    };
    let sek = uhr_lesen(uhr)?;
    let (h, mi, se) = (sek / 3600, (sek / 60) % 60, sek % 60);
    Some(match off {
        None => ms_aus(j, mo, t, h, mi, se) + ms_teil,
        Some(o) => {
            let tage = tage_seit_1970(j, mo, t);
            (tage * 86_400 + sek as i64 - o) * 1000 + ms_teil
        }
    })
}

fn tage_seit_1970(j: i32, mo: u32, t: u32) -> i64 {
    let (y, m) = if mo <= 2 { (j as i64 - 1, mo as i64 + 9) } else { (j as i64, mo as i64 - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + t as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ortszeit() {
        std::env::set_var("TZ", "Europe/Berlin");
        unsafe { tzset() };
        // 2026-12-04 14:32:10 MEZ = 13:32:10 UTC
        let ms = zeitpunkt_lesen("2026-12-04T14:32:10").unwrap();
        assert_eq!(crate::util::iso(ms), "2026-12-04T13:32:10.000Z");
        let o = ort(ms);
        assert_eq!((o.datum(), o.uhr(), o.wtag, o.off_s), ("2026-12-04".to_string(), "14:32:10".to_string(), 5, 3600));
        assert_eq!(o.iso(), "2026-12-04T14:32:10+01:00");
        assert_eq!(zeitpunkt_lesen("2026-12-04T13:32:10Z"), Some(ms));
        assert_eq!(zeitpunkt_lesen("2026-12-04T14:32:10.000+01:00"), Some(ms));
        assert_eq!(tagesbeginn(ms), zeitpunkt_lesen("2026-12-04T00:00:00").unwrap());
        assert_eq!(uhr_lesen("06:00"), Some(21_600));
        assert_eq!(uhr_lesen("24:00"), Some(86_400));
        assert_eq!(uhr_lesen("25:00"), None);
        // Sommerzeit
        assert_eq!(ort(zeitpunkt_lesen("2026-07-01T12:00:00Z").unwrap()).h, 14);
    }
    extern "C" {
        fn tzset();
    }
}
