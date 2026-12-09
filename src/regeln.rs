//! Regeln: wann ein Mitschnitt beginnt und endet.
//!
//!   trigger    playout.<welle>.trigger: Start/Stopp per Befehlsnummer, Triggername oder drop:<id>
//!   sendeplan  sendeplan.<welle>.faellig.<schlüssel>: Beginn und Dauer aus dem Sendeelement
//!   zeitplan   Wochentage + von/bis in Ortszeit
//!   bus        cmd.recorder.start mit { regel } (z. B. aus n8n oder dem Distributor)
//!   manuell    nur über die Oberfläche oder die API
//!   pegel      Start, wenn der Eingang eine Zeit lang über der Start-Schwelle liegt,
//!              Stopp, wenn er eine Zeit lang unter der Stopp-Schwelle bleibt

use crate::mitschnitt::{self, Auftrag};
use crate::shared::Shared;
use crate::util::{txt, unix_ms};
use crate::zeit::{ms_aus, ort, uhr_lesen, zeitpunkt_lesen};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Regel {
    pub id: String,
    pub name: String,
    #[serde(default = "ja")]
    pub aktiv: bool,
    /// leer = jede Welle
    #[serde(default)]
    pub welle: String,
    pub eingang: String,
    pub art: String,
    /// trigger: Liste, z. B. "1201, Interview Start, drop:4711"
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub stopp: String,
    /// sendeplan: Schlüssel aus n8n:<schlüssel>
    #[serde(default)]
    pub schluessel: String,
    /// zeitplan: 1 = Mo … 7 = So
    #[serde(default)]
    pub tage: Vec<u32>,
    #[serde(default)]
    pub von: String,
    #[serde(default)]
    pub bis: String,
    #[serde(default)]
    pub vorlauf_s: f64,
    #[serde(default)]
    pub nachlauf_s: f64,
    /// Höchstdauer, 0 = ohne
    #[serde(default = "d_max")]
    pub max_min: f64,
    #[serde(default = "d_format")]
    pub format: String,
    #[serde(default = "d_kbps")]
    pub kbps: u32,
    #[serde(default)]
    pub dateiname: String,
    #[serde(default = "ja")]
    pub n8n: bool,
    /// 0 = bis gelöscht
    #[serde(default)]
    pub aufbewahren_tage: u32,
    /// pegel: Start, wenn der Spitzenpegel `pegel_start_ms` lang über `pegel_start_db` liegt
    #[serde(default = "d_start_db")]
    pub pegel_start_db: f64,
    #[serde(default = "d_start_ms")]
    pub pegel_start_ms: u64,
    /// pegel: Stopp, wenn er `pegel_stopp_ms` lang unter `pegel_stopp_db` bleibt
    #[serde(default = "d_stopp_db")]
    pub pegel_stopp_db: f64,
    #[serde(default = "d_stopp_ms")]
    pub pegel_stopp_ms: u64,
}

fn d_start_db() -> f64 {
    -30.0
}
fn d_start_ms() -> u64 {
    500
}
fn d_stopp_db() -> f64 {
    -45.0
}
fn d_stopp_ms() -> u64 {
    10_000
}

fn ja() -> bool {
    true
}
fn d_max() -> f64 {
    120.0
}
fn d_format() -> String {
    "wav".into()
}
fn d_kbps() -> u32 {
    192
}

pub const ARTEN: [&str; 6] = ["trigger", "sendeplan", "zeitplan", "pegel", "bus", "manuell"];

impl Regel {
    pub fn pruefen(&self) -> Result<(), String> {
        let t = if self.name.is_empty() { &self.id } else { &self.name };
        if self.id.is_empty() || self.id.len() > 40 || !self.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(format!("{t}: Kennung ungültig (a-z, 0-9, - und _)"));
        }
        if self.name.trim().is_empty() {
            return Err(format!("{}: Name fehlt", self.id));
        }
        if !ARTEN.contains(&self.art.as_str()) {
            return Err(format!("{t}: Auslöser {} unbekannt", self.art));
        }
        if self.eingang.trim().is_empty() {
            return Err(format!("{t}: Recorder-Eingang fehlt"));
        }
        if !crate::datei::FORMATE.contains(&self.format.as_str()) {
            return Err(format!("{t}: Format {} unbekannt", self.format));
        }
        match self.art.as_str() {
            "trigger" if liste(&self.start).is_empty() => return Err(format!("{t}: Start-Trigger fehlt")),
            "sendeplan" if self.schluessel.trim().is_empty() => return Err(format!("{t}: Schlüssel fehlt (wie in n8n:<schlüssel>)")),
            "zeitplan" => {
                let (v, b) = (uhr_lesen(&self.von), uhr_lesen(&self.bis));
                if v.is_none() || b.is_none() || v == b {
                    return Err(format!("{t}: Zeitplan braucht von und bis (HH:MM)"));
                }
                if self.tage.is_empty() || self.tage.iter().any(|d| !(1..=7).contains(d)) {
                    return Err(format!("{t}: mindestens einen Wochentag wählen"));
                }
            }
            "pegel" => {
                if !(-90.0..=0.0).contains(&self.pegel_start_db) || !(-90.0..=0.0).contains(&self.pegel_stopp_db) {
                    return Err(format!("{t}: Schwellen −90 bis 0 dBFS"));
                }
                if self.pegel_stopp_db > self.pegel_start_db {
                    return Err(format!("{t}: Stopp-Schwelle muss unter oder gleich der Start-Schwelle liegen"));
                }
                if self.pegel_start_ms > 600_000 || self.pegel_stopp_ms > 3_600_000 {
                    return Err(format!("{t}: Start-Dauer höchstens 600000 ms, Stopp-Dauer höchstens 3600000 ms"));
                }
            }
            _ => {}
        }
        if !(0.0..=3600.0).contains(&self.vorlauf_s) || !(0.0..=3600.0).contains(&self.nachlauf_s) {
            return Err(format!("{t}: Vor- und Nachlauf 0 bis 3600 s"));
        }
        Ok(())
    }

    fn passt_welle(&self, w: &str) -> bool {
        self.welle.is_empty() || self.welle == w
    }

    fn auftrag(&self, welle: &str, von_ms: i64) -> Auftrag {
        Auftrag {
            welle: welle.into(),
            eingang: self.eingang.clone(),
            name: self.name.clone(),
            regel: Some(self.id.clone()),
            regel_name: self.name.clone(),
            format: self.format.clone(),
            kbps: self.kbps,
            von_ms: von_ms - (self.vorlauf_s * 1000.0) as i64,
            vorlauf_s: self.vorlauf_s,
            nachlauf_s: self.nachlauf_s,
            max_s: self.max_min * 60.0,
            n8n: self.n8n,
            aufbewahren_tage: self.aufbewahren_tage,
            dateiname: self.dateiname.clone(),
            ..Default::default()
        }
    }
}

fn liste(s: &str) -> Vec<String> {
    s.split(',').map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()).collect()
}

/// Passt ein Playout-Trigger zu einer Liste wie "1201, Interview Start, drop:4711"?
pub fn trigger_passt(muster: &str, d: &Value) -> bool {
    let cmd = txt(d.get("command"));
    let name = txt(d.get("name")).to_lowercase();
    let drop = txt(d.get("dropId"));
    liste(muster).iter().any(|m| {
        if let Some(x) = m.strip_prefix("drop:") {
            !drop.is_empty() && x.trim() == drop
        } else if let Some(x) = m.strip_prefix("name:") {
            !name.is_empty() && x.trim() == name
        } else if m.chars().all(|c| c.is_ascii_digit()) {
            m == &cmd
        } else {
            !name.is_empty() && *m == name
        }
    })
}

/// laufende Aufnahme einer Regel auf einer Welle
fn laeuft(sh: &Shared, regel: &str, welle: &str) -> Option<String> {
    let l = sh.laufend.lock().unwrap();
    sh.aufnahmen.lock().unwrap().iter().rev().find(|a| a.regel.as_deref() == Some(regel) && a.welle == welle && l.contains_key(&a.id)).map(|a| a.id.clone())
}

fn melden(sh: &Shared, welle: &str, r: &Regel, e: Result<String, String>) {
    if let Err(f) = e {
        crate::log!("Regel {} ({welle}): {f}", r.name);
        sh.ereignis(welle, "fehler", json!({ "regel": r.id, "name": r.name, "grund": f }));
    }
}

pub fn bei_trigger(sh: &Arc<Shared>, welle: &str, d: &Value) {
    let regeln: Vec<Regel> = sh.regeln.lock().unwrap().iter().filter(|r| r.aktiv && r.art == "trigger" && r.passt_welle(welle)).cloned().collect();
    let jetzt = unix_ms();
    for r in regeln {
        let start = trigger_passt(&r.start, d);
        let stopp = trigger_passt(&r.stopp, d);
        let lauf = laeuft(sh, &r.id, welle);
        if let (Some(id), true) = (&lauf, stopp) {
            let _ = mitschnitt::stoppen(sh, id, true);
        } else if start && lauf.is_none() {
            let mut a = r.auftrag(welle, jetzt);
            a.ausloeser = json!({ "art": "trigger", "befehl": d.get("command"), "name": d.get("name"), "dropId": d.get("dropId"), "elementId": d.get("elementId") });
            if d.get("elementId").map(|v| !v.is_null()).unwrap_or(false) {
                a.dabis = Some(json!({ "sendeelement": d.get("elementId"), "titel": d.get("element").and_then(|e| e.get("title")).or(d.get("element")) }));
            }
            melden(sh, welle, &r, mitschnitt::starten(sh, a));
        }
    }
}

pub fn bei_sendeplan(sh: &Arc<Shared>, welle: &str, schluessel: &str, d: &Value) {
    let regeln: Vec<Regel> = sh.regeln.lock().unwrap().iter().filter(|r| r.aktiv && r.art == "sendeplan" && r.passt_welle(welle) && r.schluessel.trim().eq_ignore_ascii_case(schluessel)).cloned().collect();
    for r in regeln {
        let start = d.get("start").and_then(|v| v.as_str()).and_then(zeitpunkt_lesen).unwrap_or_else(unix_ms);
        let dauer = d.get("dauerMs").and_then(|v| v.as_f64()).filter(|v| *v > 0.0);
        let mut a = r.auftrag(welle, start);
        a.bis_ms = dauer.map(|ms| start + ms as i64 + (r.nachlauf_s * 1000.0) as i64);
        let titel = txt(d.get("titel"));
        if !titel.is_empty() {
            a.name = format!("{} {}", r.name, titel);
        }
        a.ausloeser = json!({ "art": "sendeplan", "schluessel": schluessel, "auftragId": d.get("auftragId") });
        a.dabis = Some(json!({ "sendeelement": d.get("sendeelementId"), "sendung": d.get("sendungId"), "sendeplan": d.get("sendeplanId"), "titel": titel, "interpret": d.get("interpret"), "start": d.get("start"), "dauer_ms": d.get("dauerMs") }));
        melden(sh, welle, &r, mitschnitt::starten(sh, a));
    }
}

/// Zeitpläne prüfen (jede Sekunde). `erledigt` merkt sich gestartete Fenster, damit ein
/// von Hand beendeter Mitschnitt nicht sofort neu beginnt.
pub fn zeitplaene(sh: &Arc<Shared>, erledigt: &Mutex<HashSet<String>>) {
    let jetzt = unix_ms();
    let regeln: Vec<Regel> = sh.regeln.lock().unwrap().iter().filter(|r| r.aktiv && r.art == "zeitplan").cloned().collect();
    let wellen: Vec<String> = {
        let mut w: Vec<String> = sh.eingaenge.lock().unwrap().values().map(|e| e.welle.clone()).collect();
        w.dedup();
        w
    };
    for r in regeln {
        let (Some(von), Some(bis)) = (uhr_lesen(&r.von), uhr_lesen(&r.bis)) else { continue };
        // Fenster, das heute oder gestern begonnen hat (über Mitternacht)
        for tage_zurueck in [0i64, 1] {
            let o = ort(jetzt - tage_zurueck * 86_400_000);
            if !r.tage.contains(&o.wtag) {
                continue;
            }
            let tag0 = ms_aus(o.j, o.mo, o.t, 0, 0, 0);
            let a_ms = tag0 + von as i64 * 1000;
            let b_ms = if bis > von { tag0 + bis as i64 * 1000 } else { tag0 + (bis as i64 + 86_400) * 1000 };
            if jetzt < a_ms || jetzt >= b_ms {
                continue;
            }
            for w in wellen.iter().filter(|w| r.passt_welle(w)) {
                if sh.eingang(w, &r.eingang).is_none() {
                    continue;
                }
                let k = format!("{}|{w}|{a_ms}", r.id);
                if !erledigt.lock().unwrap().insert(k) || laeuft(sh, &r.id, w).is_some() {
                    continue;
                }
                let mut a = r.auftrag(w, a_ms.max(jetzt - 5_000));
                a.vorlauf_s = ((jetzt - a.von_ms).max(0) as f64 / 1000.0).min(r.vorlauf_s);
                a.bis_ms = Some(b_ms + (r.nachlauf_s * 1000.0) as i64);
                a.ausloeser = json!({ "art": "zeitplan", "von": r.von, "bis": r.bis });
                melden(sh, w, &r, mitschnitt::starten(sh, a));
            }
        }
    }
    erledigt.lock().unwrap().retain(|k| k.rsplit('|').next().and_then(|t| t.parse::<i64>().ok()).map(|t| t > jetzt - 3 * 86_400_000).unwrap_or(false));
}

/// Zustand einer Pegel-Regel je Welle
#[derive(Default)]
pub struct PegelZustand {
    ueber_seit: Option<i64>,
    unter_seit: Option<i64>,
    /// erst nach einer ruhigen Phase wieder startbereit (nach Stopp von Hand oder Höchstdauer)
    gesperrt: bool,
}

/// Was eine Pegel-Regel bei einem Messwert tut (reine Logik, testbar)
#[derive(Debug, PartialEq)]
pub enum PegelAktion {
    Nichts,
    Start(i64),
    Stopp,
}

pub fn pegel_schritt(r: &Regel, z: &mut PegelZustand, pegel: f64, jetzt: i64, laeuft: bool) -> PegelAktion {
    let ueber = pegel > r.pegel_start_db;
    let unter = !(pegel >= r.pegel_stopp_db);
    z.ueber_seit = if ueber { z.ueber_seit.or(Some(jetzt)) } else { None };
    z.unter_seit = if unter { z.unter_seit.or(Some(jetzt)) } else { None };
    let ruhig = z.unter_seit.map(|t| jetzt - t >= r.pegel_stopp_ms as i64).unwrap_or(false);
    if laeuft {
        // laut beendet (von Hand, Höchstdauer): erst nach Ruhe wieder starten
        z.gesperrt = !ruhig;
        return if ruhig { PegelAktion::Stopp } else { PegelAktion::Nichts };
    }
    if ruhig {
        z.gesperrt = false;
    }
    match z.ueber_seit {
        Some(t) if !z.gesperrt && jetzt - t >= r.pegel_start_ms as i64 => {
            z.gesperrt = true;
            PegelAktion::Start(t)
        }
        _ => PegelAktion::Nichts,
    }
}

/// Pegel-Regeln prüfen (alle 100 ms). Beginn = Zeitpunkt, ab dem der Pegel über der Schwelle lag, minus Vorlauf.
pub fn pegel(sh: &Arc<Shared>, zustand: &mut HashMap<String, PegelZustand>) {
    let jetzt = unix_ms();
    let regeln: Vec<Regel> = sh.regeln.lock().unwrap().iter().filter(|r| r.aktiv && r.art == "pegel").cloned().collect();
    let eingaenge: Vec<_> = sh.eingaenge.lock().unwrap().values().cloned().collect();
    let mut gesehen = HashSet::new();
    for r in &regeln {
        for e in eingaenge.iter().filter(|e| e.name == r.eingang && r.passt_welle(&e.welle)) {
            let k = format!("{}|{}", r.id, e.welle);
            gesehen.insert(k.clone());
            let z = zustand.entry(k).or_default();
            let lauf = laeuft(sh, &r.id, &e.welle);
            let p = if e.empfaengt() { e.pegel_dbfs.get() } else { f64::NEG_INFINITY };
            match pegel_schritt(r, z, p, jetzt, lauf.is_some()) {
                PegelAktion::Start(t) => {
                    let mut a = r.auftrag(&e.welle, t);
                    a.ausloeser = json!({ "art": "pegel", "start_db": r.pegel_start_db, "stopp_db": r.pegel_stopp_db, "pegel_dbfs": (p * 10.0).round() / 10.0 });
                    melden(sh, &e.welle, r, mitschnitt::starten(sh, a));
                }
                PegelAktion::Stopp => {
                    if let Some(id) = lauf {
                        let _ = mitschnitt::stoppen(sh, &id, true);
                    }
                }
                PegelAktion::Nichts => {}
            }
        }
    }
    zustand.retain(|k, _| gesehen.contains(k));
}

/// cmd.recorder.start / manueller Start: { welle?, eingang?, regel?, name?, dauer_s?, vorlauf_s?, format?, kbps? }
pub fn start_befehl(sh: &Arc<Shared>, d: &Value, art: &str) -> Result<String, String> {
    let welle = txt(d.get("welle"));
    let welle = if welle.is_empty() { sh.cfg.welle.clone() } else { crate::util::teil(&welle) };
    let regel_id = txt(d.get("regel"));
    let mut a = if regel_id.is_empty() {
        Auftrag {
            welle: welle.clone(),
            eingang: "roh".into(),
            regel_name: if art == "bus" { "Bus-Befehl".into() } else { "Manuell".into() },
            format: sh.e().standard_format,
            kbps: sh.e().standard_kbps,
            von_ms: unix_ms(),
            max_s: 4.0 * 3600.0,
            n8n: true,
            ..Default::default()
        }
    } else {
        let r = sh.regeln.lock().unwrap().iter().find(|r| r.id == regel_id).cloned().ok_or_else(|| format!("Regel {regel_id} unbekannt"))?;
        if !r.passt_welle(&welle) {
            return Err(format!("Regel {} gilt nicht für {welle}", r.name));
        }
        r.auftrag(&welle, unix_ms())
    };
    let e = txt(d.get("eingang"));
    if !e.is_empty() {
        a.eingang = crate::util::teil(&e);
    }
    let n = txt(d.get("name"));
    if !n.is_empty() {
        a.name = n;
    } else if a.name.is_empty() {
        a.name = a.regel_name.clone();
    }
    let f = txt(d.get("format"));
    if !f.is_empty() {
        a.format = f;
    }
    if let Some(k) = d.get("kbps").and_then(|v| v.as_u64()).filter(|k| (32..=512).contains(k)) {
        a.kbps = k as u32;
    }
    if let Some(v) = d.get("vorlauf_s").and_then(|v| v.as_f64()) {
        a.vorlauf_s = v.clamp(0.0, sh.e().puffer_s as f64);
        a.von_ms = unix_ms() - (a.vorlauf_s * 1000.0) as i64;
    }
    if let Some(s) = d.get("dauer_s").and_then(|v| v.as_f64()).filter(|s| *s > 0.0) {
        a.bis_ms = Some(unix_ms() + (s * 1000.0) as i64);
    }
    if let Some(n8n) = d.get("n8n").and_then(|v| v.as_bool()) {
        a.n8n = n8n;
    }
    let wer = txt(d.get("wer"));
    a.ausloeser = json!({ "art": art, "wer": if wer.is_empty() { Value::Null } else { json!(wer) } });
    mitschnitt::starten(sh, a)
}

/// cmd.recorder.stop: { id } oder { regel, welle? }
pub fn stopp_befehl(sh: &Arc<Shared>, d: &Value) -> Result<String, String> {
    let id = txt(d.get("id"));
    let id = if !id.is_empty() {
        id
    } else {
        let regel = txt(d.get("regel"));
        let welle = txt(d.get("welle"));
        let welle = if welle.is_empty() { sh.cfg.welle.clone() } else { welle };
        laeuft(sh, &regel, &welle).ok_or("keine laufende Aufnahme zu dieser Regel")?
    };
    mitschnitt::stoppen(sh, &id, d.get("nachlauf").and_then(|v| v.as_bool()).unwrap_or(true))?;
    Ok(id)
}

/// Beispielregeln für den ersten Start (alle aus, damit nichts ungefragt aufnimmt)
pub fn beispiele() -> Vec<Regel> {
    let r = |id: &str, name: &str, art: &str, eingang: &str| Regel {
        id: id.into(),
        name: name.into(),
        aktiv: false,
        welle: String::new(),
        eingang: eingang.into(),
        art: art.into(),
        start: String::new(),
        stopp: String::new(),
        schluessel: String::new(),
        tage: vec![],
        von: String::new(),
        bis: String::new(),
        vorlauf_s: 0.0,
        nachlauf_s: 0.0,
        max_min: 120.0,
        format: "wav".into(),
        kbps: 192,
        dateiname: String::new(),
        n8n: true,
        aufbewahren_tage: 365,
        pegel_start_db: d_start_db(),
        pegel_start_ms: d_start_ms(),
        pegel_stopp_db: d_stopp_db(),
        pegel_stopp_ms: d_stopp_ms(),
    };
    vec![
        Regel { start: "1201".into(), stopp: "1202".into(), vorlauf_s: 10.0, nachlauf_s: 5.0, max_min: 60.0, ..r("interviews", "Interviews", "trigger", "roh") },
        Regel { schluessel: "mitschnitt".into(), vorlauf_s: 2.0, nachlauf_s: 5.0, format: "mp3".into(), kbps: 320, ..r("sendeplan", "Sendeplan-Mitschnitt", "sendeplan", "doku") },
        Regel { tage: vec![1, 2, 3, 4, 5], von: "06:00".into(), bis: "10:00".into(), format: "flac".into(), max_min: 0.0, ..r("morgenshow", "Morgenshow", "zeitplan", "doku") },
        Regel { vorlauf_s: 2.0, nachlauf_s: 2.0, max_min: 180.0, ..r("studio-pegel", "Studio bei Pegel", "pegel", "studio") },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trigger() {
        assert!(trigger_passt("1201, Interview Start", &json!({ "command": 1201 })));
        assert!(trigger_passt("1201, Interview Start", &json!({ "command": "7", "name": "interview start" })));
        assert!(trigger_passt("drop:4711", &json!({ "kind": "drop", "dropId": 4711 })));
        assert!(!trigger_passt("1201", &json!({ "command": 1202 })));
        assert!(!trigger_passt("", &json!({ "command": 1201 })));
    }
    #[test]
    fn pruefung() {
        for r in beispiele() {
            r.pruefen().unwrap();
        }
        let mut r = beispiele().remove(2);
        r.tage.clear();
        assert!(r.pruefen().is_err());
        let mut r = beispiele().remove(0);
        r.id = "a b".into();
        assert!(r.pruefen().is_err());
        let mut r = beispiele().remove(3);
        r.pegel_stopp_db = -10.0;
        assert!(r.pruefen().is_err());
    }
    #[test]
    fn pegel_regel() {
        let r = beispiele().remove(3); // Start > −30 dB für 500 ms, Stopp < −45 dB für 10 s
        let mut z = PegelZustand::default();
        let s = |z: &mut PegelZustand, p: f64, t: i64, l: bool| pegel_schritt(&r, z, p, t, l);
        assert_eq!(s(&mut z, -20.0, 0, false), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -40.0, 300, false), PegelAktion::Nichts); // kurz unter Start-Schwelle: Zähler neu
        assert_eq!(s(&mut z, -20.0, 400, false), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -20.0, 900, false), PegelAktion::Start(400));
        // läuft: zwischen den Schwellen und kurze Pausen stoppen nicht
        assert_eq!(s(&mut z, -40.0, 1000, true), PegelAktion::Nichts);
        assert_eq!(s(&mut z, f64::NEG_INFINITY, 2000, true), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -20.0, 5000, true), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -60.0, 6000, true), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -60.0, 16000, true), PegelAktion::Stopp);
        // nach dem Stopp sofort wieder laut: startet neu (Ruhe war lang genug)
        assert_eq!(s(&mut z, -20.0, 16500, false), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -20.0, 17000, false), PegelAktion::Start(16500));
        // Stopp von Hand während es laut ist: erst nach Ruhe wieder startbereit
        assert_eq!(s(&mut z, -20.0, 18000, true), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -20.0, 19000, false), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -60.0, 20000, false), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -60.0, 30000, false), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -20.0, 31000, false), PegelAktion::Nichts);
        assert_eq!(s(&mut z, -20.0, 31500, false), PegelAktion::Start(31000));
    }
}
