//! Grundeinstellungen über Umgebungsvariablen (config/recorder.env).
//! Alles, was im Betrieb einstellbar ist (Qualität, Doku, Schwellen, Eingänge), steht in
//! `Einstellungen`: die Umgebung liefert die Vorgaben, die Oberfläche speichert Abweichungen in
//! DATEN_DIR/einstellungen.json. Regeln für Mitschnitte stehen in DATEN_DIR/regeln.json.

use serde::{Deserialize, Serialize};
use serde_json::Value;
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
    pub rtp_iface: Option<String>,
    /// Vorgaben aus der Umgebung (die Oberfläche kann sie überschreiben)
    pub vorgaben: Einstellungen,
}

/// Im Betrieb einstellbar (Oberfläche → Einstellungen)
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Einstellungen {
    /// leer = ohne Multicast-Verwaltung
    pub multicast_url: String,
    /// feste Eingänge: welle/eingang=adresse:port, …
    pub eingaenge: String,
    /// Ringpuffer je Eingang (s) = größter Vorlauf; gilt für neu gefundene Eingänge
    pub puffer_s: u32,
    pub doku_eingang: String,
    pub doku_format: String,
    pub doku_kbps: u32,
    pub doku_minuten: u32,
    pub doku_tage: u32,
    pub stille_dbfs: f64,
    pub stille_s: f64,
    pub luecke_s: f64,
    /// Vorgaben für neue Regeln und Mitschnitte von Hand
    pub standard_format: String,
    pub standard_kbps: u32,
    /// So findet n8n die Dateien (HTTP im Docker-Netz)
    pub http_basis: String,
    /// So sieht man die Dateien in der Samba-Freigabe (nur Anzeige und Nutzlast)
    pub smb_basis: String,
}

impl Einstellungen {
    pub fn pruefen(&self) -> Result<(), String> {
        let f = crate::datei::FORMATE;
        if !f.contains(&self.doku_format.as_str()) {
            return Err(format!("Doku-Format {} unbekannt ({})", self.doku_format, f.join(", ")));
        }
        if !f.contains(&self.standard_format.as_str()) {
            return Err(format!("Standardformat {} unbekannt ({})", self.standard_format, f.join(", ")));
        }
        if !(1..=1440).contains(&self.doku_minuten) || 1440 % self.doku_minuten != 0 {
            return Err(format!("Dateilänge {} min muss 1440 teilen (z. B. 15, 30, 60)", self.doku_minuten));
        }
        if !(10..=3600).contains(&self.puffer_s) {
            return Err(format!("Puffer {} s muss zwischen 10 und 3600 liegen", self.puffer_s));
        }
        if !(32..=512).contains(&self.doku_kbps) || !(32..=512).contains(&self.standard_kbps) {
            return Err("Bitrate 32 bis 512 kbit/s".into());
        }
        if self.doku_tage > 3650 {
            return Err("Doku höchstens 3650 Tage aufbewahren".into());
        }
        if !(-90.0..=0.0).contains(&self.stille_dbfs) || !(1.0..=3600.0).contains(&self.stille_s) || !(0.5..=600.0).contains(&self.luecke_s) {
            return Err("Stille-Schwelle −90 bis 0 dBFS, Stille 1 bis 3600 s, Lücke 0,5 bis 600 s".into());
        }
        if crate::util::teil(&self.doku_eingang) != self.doku_eingang || self.doku_eingang.is_empty() {
            return Err(format!("Doku-Eingang „{}“: nur a-z, 0-9, - und _", self.doku_eingang));
        }
        if !self.multicast_url.is_empty() && !self.multicast_url.starts_with("http://") {
            return Err("Multicast-Verwaltung: Adresse mit http:// oder leer".into());
        }
        if !self.http_basis.starts_with("http") {
            return Err("HTTP-Basis muss mit http:// oder https:// beginnen".into());
        }
        feste_eingaenge(&self.eingaenge)?;
        Ok(())
    }

    pub fn multicast(&self) -> Option<&str> {
        Some(self.multicast_url.as_str()).filter(|u| !u.is_empty())
    }

    pub fn feste(&self) -> Vec<FesterEingang> {
        feste_eingaenge(&self.eingaenge).unwrap_or_default()
    }

    /// Vorgaben + gespeicherte Abweichungen (unbekannte oder kaputte Werte bleiben bei der Vorgabe)
    pub fn mit(&self, aenderung: &Value) -> Result<Einstellungen, String> {
        let mut v = serde_json::to_value(self).map_err(|e| e.to_string())?;
        if let (Some(ziel), Some(neu)) = (v.as_object_mut(), aenderung.as_object()) {
            for (k, x) in neu {
                if ziel.contains_key(k) {
                    ziel.insert(k.clone(), x.clone());
                }
            }
        }
        let mut e: Einstellungen = serde_json::from_value(v).map_err(|e| format!("Einstellungen ungültig: {e}"))?;
        e.multicast_url = e.multicast_url.trim().trim_end_matches('/').to_string();
        e.http_basis = e.http_basis.trim().trim_end_matches('/').to_string();
        e.smb_basis = e.smb_basis.trim().trim_end_matches('\\').to_string();
        e.doku_eingang = e.doku_eingang.trim().to_string();
        e.pruefen()?;
        Ok(e)
    }

    /// nur die Felder, die von den Vorgaben abweichen
    pub fn abweichungen(&self, vorgaben: &Einstellungen) -> Value {
        let (a, b) = (serde_json::to_value(self).unwrap_or_default(), serde_json::to_value(vorgaben).unwrap_or_default());
        let mut out = serde_json::Map::new();
        if let (Some(a), Some(b)) = (a.as_object(), b.as_object()) {
            for (k, v) in a {
                if b.get(k) != Some(v) {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        Value::Object(out)
    }
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let vorgaben = Einstellungen {
            multicast_url: match env::var("MULTICAST_URL") {
                Ok(v) => v.trim().trim_end_matches('/').to_string(),
                Err(_) => "http://multicast:9150".into(),
            },
            eingaenge: s("EINGAENGE").unwrap_or_default(),
            puffer_s: num("PUFFER_S", 120)?,
            doku_eingang: crate::util::teil(&s("DOKU_EINGANG").unwrap_or_else(|| "doku".into())),
            doku_format: s("DOKU_FORMAT").unwrap_or_else(|| "opus".into()),
            doku_kbps: num("DOKU_KBPS", 96)?,
            doku_minuten: num("DOKU_MINUTEN", 60)?,
            doku_tage: num("DOKU_TAGE", 92)?,
            stille_dbfs: num("STILLE_DBFS", -50.0)?,
            stille_s: num("STILLE_S", 30.0)?,
            luecke_s: num("LUECKE_S", 2.0)?,
            standard_format: s("STANDARD_FORMAT").unwrap_or_else(|| "wav".into()),
            standard_kbps: num("STANDARD_KBPS", 192)?,
            http_basis: s("HTTP_BASIS").unwrap_or_else(|| "http://recorder:8096".into()).trim_end_matches('/').to_string(),
            smb_basis: s("SMB_BASIS").unwrap_or_else(|| "\\\\dabiscloud\\audio\\recorder".into()).trim_end_matches('\\').to_string(),
        };
        vorgaben.pruefen().map_err(|e| format!("recorder.env: {e}"))?;
        Ok(Config {
            welle: crate::util::teil(&s("WELLE").unwrap_or_else(|| "welle1".into())),
            web_port: num("WEB_PORT", 8096)?,
            daten: PathBuf::from(s("DATEN_DIR").unwrap_or_else(|| "/data".into())),
            ffmpeg: s("FFMPEG").unwrap_or_else(|| "ffmpeg".into()),
            nats_url: s("NATS_URL"),
            rtp_iface: s("RTP_IFACE"),
            vorgaben,
        })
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
    #[test]
    fn einstellungen() {
        let v = Config::from_env().unwrap().vorgaben;
        let e = v.mit(&serde_json::json!({ "doku_format": "mp3", "doku_kbps": 128, "gibts_nicht": 1 })).unwrap();
        assert_eq!((e.doku_format.as_str(), e.doku_kbps), ("mp3", 128));
        assert_eq!(e.abweichungen(&v), serde_json::json!({ "doku_format": "mp3", "doku_kbps": 128 }));
        assert!(v.mit(&serde_json::json!({ "doku_minuten": 7 })).is_err());
        assert!(v.mit(&serde_json::json!({ "doku_format": "aac" })).is_err());
        assert!(v.mit(&serde_json::json!({ "eingaenge": "kaputt" })).is_err());
        assert!(v.mit(&serde_json::json!({ "doku_kbps": "viel" })).is_err());
    }
}
