//! Mitschnitte: ein Thread je Aufnahme liest den Ringpuffer eines Eingangs ab
//! `von_ms` (Vorlauf aus dem Puffer) bis `bis_ms` oder Höchstdauer und meldet
//! danach recorder.<welle>.fertig mit allem, was ein n8n-Workflow braucht.

use crate::datei::{endung, nachlesen, Ausgabe};
use crate::eingang::RATE;
use crate::log;
use crate::shared::Shared;
use crate::util::{dateiteil, iso, unix_ms};
use crate::zeit::ort;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Aufnahme {
    pub id: String,
    pub welle: String,
    pub eingang: String,
    pub name: String,
    #[serde(default)]
    pub regel: Option<String>,
    #[serde(default)]
    pub regel_name: String,
    /// { art: trigger|sendeplan|zeitplan|bus|manuell|doku, … }
    #[serde(default)]
    pub ausloeser: Value,
    pub format: String,
    #[serde(default)]
    pub kbps: u32,
    pub von_ms: i64,
    #[serde(default)]
    pub bis_ms: Option<i64>,
    #[serde(default)]
    pub vorlauf_s: f64,
    #[serde(default)]
    pub nachlauf_s: f64,
    #[serde(default)]
    pub max_s: f64,
    /// geplant | laeuft | fertig | fehler
    pub status: String,
    #[serde(default)]
    pub fehler: Option<String>,
    /// relativ zu DATEN_DIR
    #[serde(default)]
    pub datei: String,
    #[serde(default)]
    pub dauer_s: f64,
    #[serde(default)]
    pub groesse: u64,
    #[serde(default)]
    pub lufs_i: Option<f64>,
    #[serde(default)]
    pub tp_max: Option<f64>,
    #[serde(default)]
    pub dabis: Option<Value>,
    #[serde(default)]
    pub n8n: bool,
    /// wartet | erledigt | fehlgeschlagen
    #[serde(default)]
    pub n8n_status: Option<String>,
    #[serde(default)]
    pub n8n_text: Option<String>,
    #[serde(default)]
    pub n8n_link: Option<String>,
    #[serde(default)]
    pub n8n_zeit: Option<String>,
    #[serde(default)]
    pub aufbewahren_tage: u32,
    #[serde(default)]
    pub geschuetzt: bool,
}

/// Steuerung einer laufenden Aufnahme
pub struct Laufend {
    pub bis_ms: AtomicI64,
    pub abbrechen: AtomicBool,
}

/// Wunsch für eine neue Aufnahme
#[derive(Default, Clone, Debug)]
pub struct Auftrag {
    pub welle: String,
    pub eingang: String,
    pub name: String,
    pub regel: Option<String>,
    pub regel_name: String,
    pub ausloeser: Value,
    pub format: String,
    pub kbps: u32,
    /// Beginn (unix ms); in der Vergangenheit = Vorlauf aus dem Puffer
    pub von_ms: i64,
    pub bis_ms: Option<i64>,
    pub vorlauf_s: f64,
    pub nachlauf_s: f64,
    pub max_s: f64,
    pub dabis: Option<Value>,
    pub n8n: bool,
    pub aufbewahren_tage: u32,
    pub dateiname: String,
}

fn neue_id(von_ms: i64) -> String {
    use std::sync::atomic::AtomicU64;
    static N: AtomicU64 = AtomicU64::new(0);
    let o = ort(von_ms);
    format!("rec_{:04}{:02}{:02}_{:02}{:02}{:02}_{}", o.j, o.mo, o.t, o.h, o.mi, o.s, N.fetch_add(1, Relaxed) % 1000)
}

/// Dateiname aus Vorlage: {datum} {zeit} {welle} {eingang} {regel} {name} {element}
pub fn dateiname(vorlage: &str, a: &Auftrag) -> String {
    let o = ort(a.von_ms);
    let v = if vorlage.trim().is_empty() { "{datum}_{zeit}_{regel}_{name}" } else { vorlage };
    let el = a.dabis.as_ref().map(|d| crate::util::txt(d.get("titel"))).unwrap_or_default();
    let s = v
        .replace("{datum}", &o.datum())
        .replace("{zeit}", &format!("{:02}{:02}{:02}", o.h, o.mi, o.s))
        .replace("{welle}", &a.welle)
        .replace("{eingang}", &a.eingang)
        .replace("{regel}", &a.regel_name)
        .replace("{name}", &a.name)
        .replace("{element}", &el);
    // Datum behält seine Bindestriche
    let mut teile: Vec<String> = s.split('_').map(|t| if t.len() == 10 && t.as_bytes()[4] == b'-' { t.to_string() } else { dateiteil(t) }).filter(|t| t != "aufnahme").collect();
    // Regel und Name gleich ("Interviews_Interviews") → einmal
    teile.dedup();
    teile.join("_")
}

pub fn starten(sh: &Arc<Shared>, a: Auftrag) -> Result<String, String> {
    let e = sh.eingang(&a.welle, &a.eingang).ok_or_else(|| format!("Eingang {}/{} gibt es nicht (Senke vom Typ Recorder in der Kreuzschiene anlegen)", a.welle, a.eingang))?;
    if !crate::datei::FORMATE.contains(&a.format.as_str()) {
        return Err(format!("Format {} unbekannt", a.format));
    }
    let jetzt = unix_ms();
    let fruehest = {
        let r = e.ring.lock().unwrap();
        r.zeit(r.anfang())
    };
    let von_ms = a.von_ms.max(fruehest);
    let id = neue_id(von_ms);
    let o = ort(von_ms);
    let mut name = dateiname(&a.dateiname, &Auftrag { von_ms, ..a.clone() });
    if name.is_empty() {
        name = "aufnahme".into();
    }
    let rel = format!("mitschnitte/{}/{}/{}.{}", a.welle, o.datum(), name, endung(&a.format));
    let rel = if sh.pfad(&rel).exists() { rel.replacen(&format!(".{}", endung(&a.format)), &format!("_{}.{}", &id[id.len() - 3..], endung(&a.format)), 1) } else { rel };
    let rec = Aufnahme {
        id: id.clone(),
        welle: a.welle.clone(),
        eingang: a.eingang.clone(),
        name: if a.name.is_empty() { a.regel_name.clone() } else { a.name.clone() },
        regel: a.regel.clone(),
        regel_name: a.regel_name.clone(),
        ausloeser: a.ausloeser.clone(),
        format: a.format.clone(),
        kbps: a.kbps,
        von_ms,
        bis_ms: a.bis_ms,
        vorlauf_s: a.vorlauf_s,
        nachlauf_s: a.nachlauf_s,
        max_s: a.max_s,
        status: if von_ms > jetzt { "geplant".into() } else { "laeuft".into() },
        datei: rel.clone(),
        dabis: a.dabis.clone(),
        n8n: a.n8n,
        aufbewahren_tage: a.aufbewahren_tage,
        ..Default::default()
    };
    let l = Arc::new(Laufend { bis_ms: AtomicI64::new(a.bis_ms.unwrap_or(0)), abbrechen: AtomicBool::new(false) });
    sh.laufend.lock().unwrap().insert(id.clone(), l.clone());
    sh.aufnahmen.lock().unwrap().push(rec.clone());
    sh.aufnahmen_speichern();
    if rec.status == "laeuft" {
        sh.ereignis(&a.welle, "start", start_daten(&rec));
    }
    let (sh2, id2) = (sh.clone(), id.clone());
    std::thread::Builder::new().name(format!("auf-{id}")).spawn(move || lauf(sh2, id2, l)).map_err(|e| e.to_string())?;
    Ok(id)
}

fn start_daten(r: &Aufnahme) -> Value {
    json!({ "id": r.id, "welle": r.welle, "eingang": r.eingang, "name": r.name, "regel": r.regel, "regel_name": r.regel_name, "ausloeser": r.ausloeser,
            "start": iso(r.von_ms), "vorlauf_s": r.vorlauf_s, "format": r.format, "dabis": r.dabis })
}

/// Aufnahme beenden: jetzt + Nachlauf (oder sofort)
pub fn stoppen(sh: &Shared, id: &str, nachlauf: bool) -> Result<(), String> {
    let l = sh.laufend.lock().unwrap().get(id).cloned().ok_or_else(|| format!("Aufnahme {id} läuft nicht"))?;
    let n = if nachlauf { sh.aufnahmen.lock().unwrap().iter().find(|a| a.id == id).map(|a| a.nachlauf_s).unwrap_or(0.0) } else { 0.0 };
    let bis = unix_ms() + (n * 1000.0) as i64;
    let alt = l.bis_ms.load(Relaxed);
    if alt == 0 || bis < alt {
        l.bis_ms.store(bis, Relaxed);
    }
    Ok(())
}

fn aendern(sh: &Shared, id: &str, f: impl FnOnce(&mut Aufnahme)) -> Option<Aufnahme> {
    let r = {
        let mut a = sh.aufnahmen.lock().unwrap();
        let r = a.iter_mut().find(|r| r.id == id)?;
        f(r);
        r.clone()
    };
    sh.aufnahmen_speichern();
    Some(r)
}

fn lauf(sh: Arc<Shared>, id: String, l: Arc<Laufend>) {
    let Some(rec) = sh.aufnahmen.lock().unwrap().iter().find(|r| r.id == id).cloned() else { return };
    let ende = |fehler: Option<String>| {
        sh.laufend.lock().unwrap().remove(&id);
        if let Some(f) = fehler {
            log!("Aufnahme {id}: {f}");
            if let Some(r) = aendern(&sh, &id, |r| {
                r.status = "fehler".into();
                r.fehler = Some(f.clone());
            }) {
                sh.ereignis(&r.welle, "fehler", json!({ "id": r.id, "name": r.name, "regel": r.regel, "grund": f }));
            }
        }
    };
    // geplant: warten, bis der Beginn im Puffer liegt
    while unix_ms() < rec.von_ms + 200 {
        if sh.stop.load(Relaxed) || l.abbrechen.load(Relaxed) {
            sh.laufend.lock().unwrap().remove(&id);
            aendern(&sh, &id, |r| {
                r.status = "fehler".into();
                r.fehler = Some("vor dem Beginn abgebrochen".into());
            });
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if rec.status == "geplant" {
        if let Some(r) = aendern(&sh, &id, |r| r.status = "laeuft".into()) {
            sh.ereignis(&r.welle, "start", start_daten(&r));
        }
    }
    let Some(e) = sh.eingang(&rec.welle, &rec.eingang) else {
        return ende(Some("Eingang nicht mehr vorhanden".into()));
    };
    let meta = vec![
        ("title".to_string(), rec.name.clone()),
        ("artist".to_string(), format!("DABiS {}", rec.welle)),
        ("date".to_string(), ort(rec.von_ms).datum()),
        ("comment".to_string(), format!("{} · Eingang {} · {}", rec.regel_name, rec.eingang, ort(rec.von_ms).iso())),
    ];
    let ziel = sh.pfad(&rec.datei);
    let mut aus = match Ausgabe::oeffnen(&sh.cfg.ffmpeg, &ziel, &rec.format, rec.kbps.max(32), &meta) {
        Ok(a) => a,
        Err(f) => return ende(Some(f)),
    };
    let mut pos = e.ring.lock().unwrap().position(rec.von_ms);
    let start_pos = pos;
    let mut buf = Vec::with_capacity(RATE as usize * 4);
    let max_rahmen = if rec.max_s > 0.0 { Some((rec.max_s * RATE as f64) as u64) } else { None };
    let mut abgebrochen = false;
    loop {
        let bis_ms = l.bis_ms.load(Relaxed);
        let (bis_pos, ende_ms) = {
            let r = e.ring.lock().unwrap();
            (if bis_ms > 0 { Some(r.position(bis_ms).max(pos)) } else { None }, r.ende_ms)
        };
        let grenze = match (bis_pos, max_rahmen) {
            (Some(b), Some(m)) => Some(b.min(start_pos + m)),
            (Some(b), None) => Some(b),
            (None, Some(m)) => Some(start_pos + m),
            (None, None) => None,
        };
        pos = nachlesen(&e, pos, grenze, &mut buf);
        aus.schreiben(&buf);
        if aus.fehler.is_some() {
            break;
        }
        let fertig = match grenze {
            Some(g) => pos >= g && (bis_ms == 0 || ende_ms >= bis_ms),
            None => false,
        };
        if fertig || l.abbrechen.load(Relaxed) || sh.stop.load(Relaxed) {
            abgebrochen = !fertig;
            break;
        }
        if buf.is_empty() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let dauer = aus.dauer_s();
    let lufs = aus.messer.integrated();
    let tp = aus.messer.tp_max();
    match aus.schliessen() {
        Err(f) => ende(Some(f)),
        Ok(groesse) => {
            sh.laufend.lock().unwrap().remove(&id);
            let Some(r) = aendern(&sh, &id, |r| {
                r.status = "fertig".into();
                r.dauer_s = (dauer * 10.0).round() / 10.0;
                r.bis_ms = Some(r.von_ms + (dauer * 1000.0) as i64);
                r.groesse = groesse;
                r.lufs_i = lufs.map(|v| (v * 10.0).round() / 10.0);
                r.tp_max = tp.map(|v| (v * 10.0).round() / 10.0);
                if abgebrochen {
                    r.fehler = Some("beim Beenden des Dienstes abgeschlossen".into());
                }
                if r.n8n {
                    r.n8n_status = Some("wartet".into());
                }
            }) else { return };
            log!("Aufnahme {id} fertig: {} ({:.1} s)", r.datei, r.dauer_s);
            sh.ereignis(&r.welle, "fertig", fertig_daten(&sh.e(), &r));
        }
    }
}

/// Nutzlast von recorder.<welle>.fertig (auch für „An n8n erneut senden“)
pub fn fertig_daten(cfg: &crate::config::Einstellungen, r: &Aufnahme) -> Value {
    let enc: String = r.datei.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_./".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
    json!({
        "id": r.id, "welle": r.welle, "eingang": r.eingang, "name": r.name, "regel": r.regel, "regel_name": r.regel_name,
        "ausloeser": r.ausloeser, "n8n": r.n8n,
        "start": iso(r.von_ms), "start_lokal": ort(r.von_ms).iso(), "ende": r.bis_ms.map(iso), "dauer_s": r.dauer_s, "vorlauf_s": r.vorlauf_s,
        "format": r.format, "groesse": r.groesse,
        "datei": r.datei,
        "url": format!("{}/api/datei?pfad={enc}", cfg.http_basis),
        "smb": format!("{}\\{}", cfg.smb_basis, r.datei.replace('/', "\\")),
        "loudness": { "i": r.lufs_i, "tp": r.tp_max },
        "dabis": r.dabis,
        "rueckmeldung": { "erledigt": format!("n8n.{}.recorder.erledigt", r.welle), "fehlgeschlagen": format!("n8n.{}.recorder.fehlgeschlagen", r.welle), "daten": { "id": r.id } },
    })
}

/// Rückmeldung von n8n (n8n.<welle>.recorder.erledigt|fehlgeschlagen)
pub fn rueckmeldung(sh: &Shared, art: &str, d: &Value) -> Option<Aufnahme> {
    let id = crate::util::txt(d.get("id"));
    if id.is_empty() {
        return None;
    }
    let text = ["text", "meldung", "ergebnis", "fehler"].iter().map(|k| crate::util::txt(d.get(*k))).find(|t| !t.is_empty());
    let link = crate::util::txt(d.get("link"));
    aendern(sh, &id, |r| {
        r.n8n_status = Some(if art == "erledigt" { "erledigt" } else { "fehlgeschlagen" }.into());
        r.n8n_text = text;
        r.n8n_link = (!link.is_empty()).then_some(link);
        r.n8n_zeit = Some(iso(unix_ms()));
    })
}

/// Aufnahme erneut an n8n melden
pub fn erneut(sh: &Shared, id: &str) -> Result<(), String> {
    let r = aendern(sh, id, |r| {
        r.n8n = true;
        r.n8n_status = Some("wartet".into());
        r.n8n_text = Some("erneut gesendet".into());
    })
    .ok_or("Aufnahme unbekannt")?;
    if r.status != "fertig" {
        return Err("Aufnahme ist nicht fertig".into());
    }
    sh.ereignis(&r.welle, "fertig", fertig_daten(&sh.e(), &r));
    Ok(())
}

pub fn bearbeiten(sh: &Shared, id: &str, d: &Value) -> Result<Aufnahme, String> {
    aendern(sh, id, |r| {
        if let Some(n) = d.get("name").and_then(|v| v.as_str()) {
            r.name = n.trim().chars().take(120).collect();
        }
        if let Some(g) = d.get("geschuetzt").and_then(|v| v.as_bool()) {
            r.geschuetzt = g;
        }
    })
    .ok_or_else(|| "Aufnahme unbekannt".into())
}

pub fn loeschen(sh: &Shared, id: &str) -> Result<(), String> {
    if sh.laufend.lock().unwrap().contains_key(id) {
        return Err("Aufnahme läuft noch, erst beenden".into());
    }
    let r = {
        let mut a = sh.aufnahmen.lock().unwrap();
        let i = a.iter().position(|r| r.id == id).ok_or("Aufnahme unbekannt")?;
        if a[i].geschuetzt {
            return Err("Aufnahme ist geschützt".into());
        }
        a.remove(i)
    };
    if !r.datei.is_empty() {
        let _ = std::fs::remove_file(sh.pfad(&r.datei));
    }
    sh.aufnahmen_speichern();
    sh.notieren(&r.welle, "geloescht", json!({ "id": r.id, "name": r.name }));
    Ok(())
}

/// Nach einem Neustart: was als laufend gespeichert war, ist abgebrochen
pub fn nach_neustart(sh: &Shared) {
    let mut n = 0;
    for r in sh.aufnahmen.lock().unwrap().iter_mut() {
        if r.status == "laeuft" || r.status == "geplant" {
            r.status = "fehler".into();
            r.fehler = Some("Dienst wurde während der Aufnahme neu gestartet".into());
            let _ = std::fs::remove_file(crate::datei::part(&sh.pfad(&r.datei)));
            n += 1;
        }
    }
    if n > 0 {
        sh.aufnahmen_speichern();
    }
}

/// Abgelaufene Mitschnitte löschen (aufbewahren_tage > 0, nicht geschützt)
pub fn aufraeumen(sh: &Shared) {
    let jetzt = unix_ms();
    let weg: Vec<Aufnahme> = {
        let mut a = sh.aufnahmen.lock().unwrap();
        let (weg, bleib): (Vec<_>, Vec<_>) = a.drain(..).partition(|r| r.status != "laeuft" && r.status != "geplant" && !r.geschuetzt && r.aufbewahren_tage > 0 && r.von_ms + r.aufbewahren_tage as i64 * 86_400_000 < jetzt);
        *a = bleib;
        weg
    };
    for r in &weg {
        let _ = std::fs::remove_file(sh.pfad(&r.datei));
        log!("Mitschnitt {} ({}) nach {} Tagen gelöscht", r.id, r.datei, r.aufbewahren_tage);
    }
    if !weg.is_empty() {
        sh.aufnahmen_speichern();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn namen() {
        std::env::set_var("TZ", "Europe/Berlin");
        let a = Auftrag {
            welle: "welle1".into(),
            eingang: "roh".into(),
            name: "Interview Bürgermeister".into(),
            regel_name: "Interviews".into(),
            von_ms: crate::zeit::zeitpunkt_lesen("2026-12-04T11:04:52").unwrap(),
            ..Default::default()
        };
        assert_eq!(dateiname("", &a), "2026-12-04_110452_interviews_interview_buergermeister");
        assert_eq!(dateiname("{welle}-{name}", &a), "welle1-interview_buergermeister");
        let b = Auftrag { name: "Interviews".into(), ..a };
        assert_eq!(dateiname("", &b), "2026-12-04_110452_interviews");
    }
}
