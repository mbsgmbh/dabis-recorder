//! Grundeinstellungen über Umgebungsvariablen (config/recorder.env).
//! Regeln für Mitschnitte stehen in DATEN_DIR/regeln.json und werden von der Oberfläche geschrieben.

use std::env;
use std::net::SocketAddrV4;
use std::path::PathBuf;

pub fn s(k: &str) -> Option<String> {
    env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn num<T: std::str::FromStr>(k: &str, d: T) -> Result<T, String> {
    match s(k) {
        None => Ok(d),
        Some(v) => v.parse().map_err(|_| format!("{k}={v} ist keine gültige Zahl")),
    }
}

/// Fester Eingang ohne Multicast-Verwaltung: welle/eingang=adresse:port
#[derive(Clone, Debug, PartialEq)]
pub struct FesterEingang {
    pub welle: String,
    pub name: String,
    pub adresse: SocketAddrV4,
}

pub fn feste_eingaenge(v: &str) -> Result<Vec<FesterEingang>, String> {
    let mut out = Vec::new();
    for t in v.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let (wn, a) = t.split_once('=').ok_or_else(|| format!("EINGAENGE: „{t}“ erwartet welle/eingang=adresse:port"))?;
        let (w, n) = wn.split_once('/').ok_or_else(|| format!("EINGAENGE: „{wn}“ erwartet welle/eingang"))?;
        let adresse: SocketAddrV4 = a.trim().parse().map_err(|_| format!("EINGAENGE: „{a}“ ist keine Adresse:Port"))?;
        out.push(FesterEingang { welle: crate::util::teil(w), name: crate::util::teil(n), adresse });
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct Config {
    pub welle: String,
    pub web_port: u16,
    pub daten: PathBuf,
    pub ffmpeg: String,
    pub nats_url: Option<String>,
    pub multicast_url: Option<String>,
    pub feste: Vec<FesterEingang>,
    pub rtp_iface: Option<String>,
    /// Ringpuffer je Eingang (Vorlauf), Sekunden
    pub puffer_s: u32,
    /// Eingänge mit diesem Namen werden dauerhaft dokumentiert
    pub doku_eingang: String,
    pub doku_format: String,
    pub doku_kbps: u32,
    pub doku_minuten: u32,
    pub doku_tage: u32,
    pub stille_dbfs: f64,
    pub stille_s: f64,
    pub luecke_s: f64,
    /// So erreicht n8n die Dateien per HTTP (Dienstname im Docker-Netz)
    pub http_basis: String,
    /// So sieht man die Dateien in der Samba-Freigabe (nur Anzeige und Nutzlast)
    pub smb_basis: String,
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let c = Config {
            welle: crate::util::teil(&s("WELLE").unwrap_or_else(|| "welle1".into())),
            web_port: num("WEB_PORT", 8096)?,
            daten: PathBuf::from(s("DATEN_DIR").unwrap_or_else(|| "/data".into())),
            ffmpeg: s("FFMPEG").unwrap_or_else(|| "ffmpeg".into()),
            nats_url: s("NATS_URL"),
            multicast_url: match env::var("MULTICAST_URL") {
                Ok(v) if v.trim().is_empty() => None,
                Ok(v) => Some(v.trim().trim_end_matches('/').to_string()),
                Err(_) => Some("http://multicast:9150".into()),
            },
            feste: feste_eingaenge(&s("EINGAENGE").unwrap_or_default())?,
            rtp_iface: s("RTP_IFACE"),
            puffer_s: num("PUFFER_S", 120)?,
            doku_eingang: crate::util::teil(&s("DOKU_EINGANG").unwrap_or_else(|| "doku".into())),
            doku_format: s("DOKU_FORMAT").unwrap_or_else(|| "opus".into()),
            doku_kbps: num("DOKU_KBPS", 96)?,
            doku_minuten: num("DOKU_MINUTEN", 60)?,
            doku_tage: num("DOKU_TAGE", 92)?,
            stille_dbfs: num("STILLE_DBFS", -50.0)?,
            stille_s: num("STILLE_S", 30.0)?,
            luecke_s: num("LUECKE_S", 2.0)?,
            http_basis: s("HTTP_BASIS").unwrap_or_else(|| "http://recorder:8096".into()).trim_end_matches('/').to_string(),
            smb_basis: s("SMB_BASIS").unwrap_or_else(|| "\\\\dabiscloud\\audio\\recorder".into()).trim_end_matches('\\').to_string(),
        };
        if !crate::datei::FORMATE.contains(&c.doku_format.as_str()) {
            return Err(format!("DOKU_FORMAT={} unbekannt ({})", c.doku_format, crate::datei::FORMATE.join(", ")));
        }
        if !(1..=1440).contains(&c.doku_minuten) || 1440 % c.doku_minuten != 0 {
            return Err(format!("DOKU_MINUTEN={} muss 1440 teilen (z. B. 15, 30, 60)", c.doku_minuten));
        }
        if !(10..=3600).contains(&c.puffer_s) {
            return Err(format!("PUFFER_S={} muss zwischen 10 und 3600 liegen", c.puffer_s));
        }
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn feste() {
        let f = feste_eingaenge("Welle1/doku=239.255.20.6:5004, welle1/roh=239.255.20.7:5004").unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!((f[0].welle.as_str(), f[0].name.as_str()), ("welle1", "doku"));
        assert!(feste_eingaenge("x=1.2.3.4:5").is_err());
        assert!(feste_eingaenge("").unwrap().is_empty());
    }
}
