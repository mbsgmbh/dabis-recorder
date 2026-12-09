//! Programmdokumentation: Dauermitschnitt je Doku-Eingang in Dateien zu DOKU_MINUTEN,
//! ausgerichtet an der Ortszeit (14:00, 15:00 …). Neben jeder Datei liegt eine JSON-Datei
//! mit Titeln (playout.<welle>.nownext), Triggern, Lücken, Stille und Lautheit.
//!
//!   doku/<welle>/<JJJJ>/<MM>/<TT>/<welle>_<JJJJ-MM-TT>_<HH-MM>.<endung>   + .json

use crate::datei::{endung, nachlesen, Ausgabe};
use crate::eingang::{Eingang, RATE};
use crate::log;
use crate::shared::{json_speichern, Shared};
use crate::util::{iso, unix_ms};
use crate::zeit::{ms_aus, ort, tagesbeginn};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Beginn des Abschnitts, in dem `ms` liegt
pub fn abschnitt_beginn(ms: i64, minuten: u32) -> i64 {
    // Ortszeit des Tages modulo Abschnittslänge abziehen: 14:32 → 14:00, auch um die Zeitumstellung
    let o = ort(ms);
    let in_tag = o.sek_im_tag() as i64 * 1000 + ms.rem_euclid(1000);
    ms - in_tag % (minuten as i64 * 60_000)
}

fn naechster(beginn: i64, minuten: u32) -> i64 {
    // so lange weiter, bis ein neuer Abschnitt beginnt (Zeitumstellung)
    let mut t = beginn + minuten as i64 * 60_000;
    while abschnitt_beginn(t, minuten) <= beginn {
        t += 60_000;
    }
    abschnitt_beginn(t, minuten)
}

pub fn tag_ordner(welle: &str, ms: i64) -> String {
    let o = ort(ms);
    format!("doku/{welle}/{:04}/{:02}/{:02}", o.j, o.mo, o.t)
}

fn datei_rel(sh: &Shared, welle: &str, beginn: i64, format: &str) -> String {
    let o = ort(beginn);
    let basis = format!("{}/{welle}_{}_{:02}-{:02}", tag_ordner(welle, beginn), o.datum(), o.h, o.mi);
    let ext = endung(format);
    // Datei gibt es schon (Neustart im selben Abschnitt, doppelte Stunde im Herbst): _2, _3 …
    let frei = |b: &str| !sh.pfad(&format!("{b}.{ext}")).exists() && !sh.pfad(&format!("{b}.json")).exists() && !crate::datei::part(&sh.pfad(&format!("{b}.{ext}"))).exists();
    if frei(&basis) {
        return format!("{basis}.{ext}");
    }
    (2..100).map(|n| format!("{basis}_{n}")).find(|b| frei(b)).map(|b| format!("{b}.{ext}")).unwrap_or_else(|| format!("{basis}_{}.{ext}", unix_ms()))
}

struct Abschnitt {
    beginn: i64,
    /// erster Rahmen in der Datei (später als beginn, wenn die Doku mitten im Abschnitt startet)
    start: i64,
    ende: i64,
    rel: String,
    aus: Ausgabe,
    luecken: Vec<(i64, Option<i64>)>,
    stille: Vec<(i64, Option<i64>)>,
    /// so geöffnet: (Format, kbit/s, Minuten je Datei)
    art: (String, u32, u32),
}

impl Abschnitt {
    fn json(&self, sh: &Shared, e: &Eingang, laeuft: bool) -> Value {
        let notizen = sh.notizen.lock().unwrap().get(&e.welle).cloned().unwrap_or_default();
        let bis = if laeuft { unix_ms().min(self.ende) } else { self.ende };
        // laufender Titel zu Beginn + alle Titel im Abschnitt
        let mut titel: Vec<Value> = Vec::new();
        if let Some(n) = notizen.iter().rev().find(|n| n.art == "titel" && n.ms < self.beginn) {
            titel.push(titel_json(n.ms.max(self.beginn), &n.daten, true));
        }
        for n in notizen.iter().filter(|n| n.ms >= self.beginn && n.ms < bis) {
            if n.art == "titel" {
                titel.push(titel_json(n.ms, &n.daten, false));
            }
        }
        let trigger: Vec<Value> = notizen
            .iter()
            .filter(|n| n.art == "trigger" && n.ms >= self.beginn && n.ms < bis)
            .map(|n| json!({ "ms": n.ms, "uhr": ort(n.ms).uhr(), "befehl": n.daten.get("command"), "name": n.daten.get("name"), "art": n.daten.get("kind") }))
            .collect();
        let z = |v: &Vec<(i64, Option<i64>)>| v.iter().map(|(a, b)| json!({ "von_ms": a, "bis_ms": b, "von": ort(*a).uhr(), "dauer_s": b.map(|b| (b - a) as f64 / 1000.0) })).collect::<Vec<_>>();
        let audio = self.rel.rsplit('/').next().unwrap_or("").to_string();
        json!({
            "datei": audio, "pfad": self.rel, "welle": e.welle, "eingang": e.name,
            "von": ort(self.beginn).iso(), "von_ms": self.beginn, "start_ms": self.start, "bis_ms": bis, "ende_ms": self.ende, "laeuft": laeuft,
            "format": self.art.0, "kbps": self.art.1,
            "titel": titel, "trigger": trigger, "luecken": z(&self.luecken), "stille": z(&self.stille),
            "lufs_i": self.aus.messer.integrated().map(|v| (v * 10.0).round() / 10.0),
            "tp_max": self.aus.messer.tp_max().map(|v| (v * 10.0).round() / 10.0),
        })
    }
    fn json_pfad(&self, sh: &Shared) -> PathBuf {
        sh.pfad(&format!("{}.json", self.rel.rsplit_once('.').map(|(a, _)| a).unwrap_or(&self.rel)))
    }
}

fn titel_json(ms: i64, d: &Value, schon: bool) -> Value {
    let c = d.get("current").unwrap_or(&Value::Null);
    json!({ "ms": ms, "uhr": ort(ms).uhr(), "titel": c.get("title"), "interpret": c.get("artist"), "element": c.get("id").or(c.get("elementId")), "typ": c.get("type"), "laeuft_schon": schon })
}

fn oeffnen(sh: &Shared, e: &Eingang, start: i64) -> Option<Abschnitt> {
    let c = sh.e();
    let art = (c.doku_format.clone(), c.doku_kbps, c.doku_minuten);
    let beginn = abschnitt_beginn(start, art.2);
    let ende = naechster(beginn, art.2);
    let rel = datei_rel(sh, &e.welle, beginn, &art.0);
    let meta = vec![
        ("title".to_string(), format!("Programmdoku {} {}", e.welle, ort(beginn).iso())),
        ("artist".to_string(), format!("DABiS {}", e.welle)),
        ("date".to_string(), ort(beginn).datum()),
    ];
    match Ausgabe::oeffnen(&sh.cfg.ffmpeg, &sh.pfad(&rel), &art.0, art.1, &meta) {
        Ok(aus) => Some(Abschnitt { beginn, start: start.max(beginn), ende, rel, aus, luecken: vec![], stille: vec![], art }),
        Err(f) => {
            log!("Doku {}: {f}", e.schluessel());
            sh.ereignis(&e.welle, "fehler", json!({ "eingang": e.name, "grund": format!("Doku: {f}") }));
            None
        }
    }
}

fn abschliessen(sh: &Shared, e: &Eingang, mut a: Abschnitt) {
    // offene Lücke/Stille endet mit dem Abschnitt (der nächste beginnt sie neu)
    for l in a.luecken.iter_mut().chain(a.stille.iter_mut()) {
        if l.1.is_none() {
            l.1 = Some(a.ende);
        }
    }
    let j = a.json(sh, e, false);
    let jp = a.json_pfad(sh);
    match a.aus.schliessen() {
        Ok(n) => {
            let mut j = j;
            j["groesse"] = json!(n);
            json_speichern(&jp, &j);
        }
        Err(f) => {
            log!("Doku {}: {f}", e.schluessel());
            sh.ereignis(&e.welle, "fehler", json!({ "eingang": e.name, "grund": format!("Doku: {f}") }));
        }
    }
}

pub fn starten(sh: Arc<Shared>, e: Arc<Eingang>) {
    // gleich eintragen, damit die Eingangssuche keine zweite Doku startet
    sh.doku.lock().unwrap().insert(e.schluessel(), json!({ "welle": e.welle, "eingang": e.name, "datei": null, "stille": false, "luecke": false }));
    std::thread::Builder::new().name(format!("doku-{}", e.schluessel())).spawn(move || lauf(sh, e)).unwrap();
}

fn lauf(sh: Arc<Shared>, e: Arc<Eingang>) {
    let c = sh.e();
    log!("Doku {}: beginnt ({} {} kbit/s, {} min je Datei)", e.schluessel(), c.doku_format, c.doku_kbps, c.doku_minuten);
    let rate = RATE as i64;
    let mut pos = e.ring.lock().unwrap().ende;
    // Zeit des Rahmens `pos`, läuft mit den geschriebenen Rahmen weiter
    let mut t_pos = e.ring.lock().unwrap().zeit(pos);
    let mut akt: Option<Abschnitt> = None;
    let mut buf = Vec::new();
    let mut letzte_json = Instant::now();
    let (mut still_seit, mut still_gemeldet): (Option<i64>, bool) = (None, false);
    let mut acc = (0f64, 0usize);
    while !sh.stop.load(Relaxed) && !e.stop.load(Relaxed) {
        // Einstellungen gelten sofort: anderer Doku-Eingang beendet diese Doku,
        // andere Qualität oder Dateilänge beginnt eine neue Datei
        let c = sh.e();
        if c.doku_eingang != e.name {
            log!("Doku {}: Doku-Eingang ist jetzt „{}“", e.schluessel(), c.doku_eingang);
            break;
        }
        if akt.as_ref().map(|a| a.art != (c.doku_format.clone(), c.doku_kbps, c.doku_minuten)).unwrap_or(false) {
            log!("Doku {}: neue Einstellungen ({} {} kbit/s, {} min), neue Datei", e.schluessel(), c.doku_format, c.doku_kbps, c.doku_minuten);
            let mut a = akt.take().unwrap();
            for l in a.luecken.iter_mut().chain(a.stille.iter_mut()) {
                if l.1.is_none() {
                    l.1 = Some(t_pos);
                }
            }
            a.ende = t_pos;
            abschliessen(&sh, &e, a);
        }
        let schwelle = 10f64.powf(c.stille_dbfs / 10.0);
        let alt = pos;
        pos = nachlesen(&e, pos, None, &mut buf);
        if pos > alt + (buf.len() / 2) as u64 {
            // Puffer übergelaufen (Platte zu langsam?)
            log!("Doku {}: {} Rahmen verloren", e.schluessel(), pos - alt - (buf.len() / 2) as u64);
            t_pos += ((pos - alt) as i64 - (buf.len() / 2) as i64) * 1000 / rate;
        }
        let mut rest: &[f32] = &buf;
        while !rest.is_empty() {
            if akt.as_ref().map(|a| t_pos >= a.ende).unwrap_or(true) {
                if let Some(a) = akt.take() {
                    abschliessen(&sh, &e, a);
                }
                akt = oeffnen(&sh, &e, t_pos);
                if let (Some(a), Some(s)) = (akt.as_mut(), still_seit.filter(|_| still_gemeldet)) {
                    a.stille.push((s.max(a.beginn), None));
                }
                if akt.is_none() {
                    std::thread::sleep(Duration::from_secs(5));
                    break;
                }
            }
            let a = akt.as_mut().unwrap();
            let bis_ende = ((a.ende - t_pos).max(1) * rate / 1000) as usize;
            let n = (rest.len() / 2).min(bis_ende);
            let (jetzt, danach) = rest.split_at(n * 2);
            a.aus.schreiben(jetzt);
            // Stille je 100 ms
            for f in jetzt.chunks_exact(2) {
                acc.0 += (f[0] as f64 * f[0] as f64 + f[1] as f64 * f[1] as f64) / 2.0;
                acc.1 += 1;
                if acc.1 == 4800 {
                    let leise = acc.0 / 4800.0 < schwelle;
                    acc = (0.0, 0);
                    let t = t_pos;
                    match (leise, still_seit) {
                        (true, None) => still_seit = Some(t),
                        (true, Some(s)) if !still_gemeldet && (t - s) as f64 >= c.stille_s * 1000.0 => {
                            still_gemeldet = true;
                            a.stille.push((s, None));
                            sh.ereignis(&e.welle, "doku.stille", json!({ "eingang": e.name, "aktiv": true, "seit": iso(s) }));
                        }
                        (false, Some(s)) => {
                            if still_gemeldet {
                                if let Some(x) = a.stille.last_mut() {
                                    x.1 = Some(t);
                                }
                                sh.ereignis(&e.welle, "doku.stille", json!({ "eingang": e.name, "aktiv": false, "seit": iso(s), "dauer_s": (t - s) as f64 / 1000.0 }));
                            }
                            still_seit = None;
                            still_gemeldet = false;
                        }
                        _ => {}
                    }
                }
            }
            t_pos += n as i64 * 1000 / rate;
            rest = danach;
        }
        // Lücken (keine Pakete) aus dem Eingang übernehmen
        if let Some(a) = akt.as_mut() {
            let seit = e.luecke_seit.load(Relaxed);
            let offen = a.luecken.last().map(|l| l.1.is_none()).unwrap_or(false);
            if seit != 0 && !offen && (unix_ms() - seit) as f64 >= c.luecke_s * 1000.0 {
                a.luecken.push((seit.max(a.beginn), None));
            } else if seit == 0 && offen {
                a.luecken.last_mut().unwrap().1 = Some(unix_ms());
            }
            if letzte_json.elapsed() >= Duration::from_secs(30) {
                letzte_json = Instant::now();
                json_speichern(&a.json_pfad(&sh), &a.json(&sh, &e, true));
            }
            sh.doku.lock().unwrap().insert(
                e.schluessel(),
                json!({ "welle": e.welle, "eingang": e.name, "datei": a.rel, "seit": iso(a.beginn), "stille": still_gemeldet, "luecke": e.luecke_seit.load(Relaxed) != 0 && e.letztes_ms.load(Relaxed) > 0 }),
            );
        }
        if buf.is_empty() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if let Some(mut a) = akt.take() {
        if let Some(l) = a.luecken.last_mut().filter(|l| l.1.is_none()) {
            l.1 = Some(unix_ms());
        }
        // Ende vorzeitig: so weit, wie geschrieben wurde
        a.ende = t_pos;
        abschliessen(&sh, &e, a);
    }
    sh.doku.lock().unwrap().remove(&e.schluessel());
    log!("Doku {}: beendet", e.schluessel());
}

/// Alle Doku-Abschnitte eines Ortstages (JSON neben den Dateien)
pub fn tag(sh: &Shared, welle: &str, tag_ms: i64) -> Vec<Value> {
    let d = sh.pfad(&tag_ordner(welle, tag_ms));
    let mut v: Vec<Value> = std::fs::read_dir(&d)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|f| std::fs::read_to_string(f.path()).ok())
        .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|mut j| {
            let audio = d.join(j["datei"].as_str().unwrap_or(""));
            j["vorhanden"] = json!(audio.exists());
            if j["groesse"].is_null() {
                j["groesse"] = json!(std::fs::metadata(crate::datei::part(&audio)).or_else(|_| std::fs::metadata(&audio)).map(|m| m.len()).unwrap_or(0));
            }
            j["geschuetzt"] = json!(audio.with_extension("schutz").exists());
            j
        })
        .collect();
    v.sort_by_key(|j| j["von_ms"].as_i64().unwrap_or(0));
    v
}

/// Doku-Abschnitt, in dem ein Zeitpunkt liegt, mit Titel zu diesem Zeitpunkt
pub fn zeitpunkt(sh: &Shared, welle: &str, ms: i64) -> Option<Value> {
    let a = tag(sh, welle, ms).into_iter().find(|j| j["start_ms"].as_i64().or(j["von_ms"].as_i64()).unwrap_or(i64::MAX) <= ms && ms < j["bis_ms"].as_i64().unwrap_or(0).max(j["ende_ms"].as_i64().unwrap_or(0)))?;
    let titel = a["titel"].as_array().and_then(|t| t.iter().rev().find(|t| t["ms"].as_i64().unwrap_or(i64::MAX) <= ms).cloned());
    let ab = (ms - a["start_ms"].as_i64().or(a["von_ms"].as_i64()).unwrap_or(ms)) as f64 / 1000.0;
    Some(json!({ "abschnitt": a, "titel": titel, "ab_s": ab, "zeit": ort(ms).iso() }))
}

/// Dateien und Startsekunden für einen Zeitraum (über Abschnitts- und Tagesgrenzen)
pub fn teile(sh: &Shared, welle: &str, von: i64, bis: i64) -> Vec<(PathBuf, f64)> {
    let mut out = Vec::new();
    let mut tag_ms = tagesbeginn(von);
    while tag_ms < bis {
        for a in tag(sh, welle, tag_ms) {
            let (av, ab) = (a["start_ms"].as_i64().or(a["von_ms"].as_i64()).unwrap_or(0), a["bis_ms"].as_i64().unwrap_or(0));
            if ab <= von || av >= bis || a["laeuft"].as_bool() == Some(true) || a["vorhanden"].as_bool() != Some(true) {
                continue;
            }
            let p = sh.pfad(&a["pfad"].as_str().unwrap_or("").to_string());
            out.push((p, ((von - av).max(0)) as f64 / 1000.0));
        }
        tag_ms = tagesbeginn(tag_ms + 26 * 3_600_000);
    }
    out
}

/// Doku älter als DOKU_TAGE löschen (geschützte Abschnitte bleiben: <datei>.schutz). 0 = nie löschen.
pub fn aufraeumen(sh: &Shared) {
    let tage = sh.e().doku_tage;
    if tage == 0 {
        return;
    }
    let grenze = tagesbeginn(unix_ms() - tage as i64 * 86_400_000);
    let wurzel = sh.pfad("doku");
    let mut n = 0;
    for w in std::fs::read_dir(&wurzel).into_iter().flatten().flatten() {
        for j in std::fs::read_dir(w.path()).into_iter().flatten().flatten() {
            for m in std::fs::read_dir(j.path()).into_iter().flatten().flatten() {
                for t in std::fs::read_dir(m.path()).into_iter().flatten().flatten() {
                    let (Ok(jj), Ok(mm), Ok(tt)) = (j.file_name().to_string_lossy().parse::<i32>(), m.file_name().to_string_lossy().parse::<u32>(), t.file_name().to_string_lossy().parse::<u32>()) else { continue };
                    if ms_aus(jj, mm, tt, 0, 0, 0) >= grenze {
                        continue;
                    }
                    let dateien: Vec<PathBuf> = std::fs::read_dir(t.path()).into_iter().flatten().flatten().map(|f| f.path()).collect();
                    for f in &dateien {
                        let ext = f.extension().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
                        if ext == "schutz" || dateien.iter().any(|s| s.extension().map(|x| x == "schutz").unwrap_or(false) && s.file_stem() == f.file_stem()) {
                            continue;
                        }
                        if std::fs::remove_file(f).is_ok() {
                            n += 1;
                        }
                    }
                    let _ = std::fs::remove_dir(t.path());
                }
                let _ = std::fs::remove_dir(m.path());
            }
            let _ = std::fs::remove_dir(j.path());
        }
    }
    if n > 0 {
        log!("Doku: {n} Dateien älter als {tage} Tage gelöscht");
    }
}

/// Abschnitt vor dem Löschen schützen oder freigeben
pub fn schuetzen(sh: &Shared, pfad: &str, an: bool) -> Result<(), String> {
    if !pfad.starts_with("doku/") || pfad.contains("..") {
        return Err("kein Doku-Abschnitt".into());
    }
    let p = sh.pfad(pfad);
    if !p.exists() {
        return Err("Datei nicht gefunden".into());
    }
    let s = p.with_extension("schutz");
    if an { std::fs::write(&s, b"").map_err(|e| e.to_string()) } else { std::fs::remove_file(&s).or(Ok(())) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zeit::zeitpunkt_lesen;
    #[test]
    fn abschnitte() {
        std::env::set_var("TZ", "Europe/Berlin");
        let t = zeitpunkt_lesen("2026-12-04T14:32:10").unwrap();
        assert_eq!(abschnitt_beginn(t, 60), zeitpunkt_lesen("2026-12-04T14:00:00").unwrap());
        assert_eq!(abschnitt_beginn(t, 15), zeitpunkt_lesen("2026-12-04T14:30:00").unwrap());
        assert_eq!(naechster(zeitpunkt_lesen("2026-12-04T23:00:00").unwrap(), 60), zeitpunkt_lesen("2026-12-05T00:00:00").unwrap());
        // Zeitumstellung Herbst 2026: 25.10., 03:00 MESZ → 02:00 MEZ
        let a = zeitpunkt_lesen("2026-10-25T02:00:00+02:00").unwrap();
        let b = naechster(a, 60);
        assert_eq!(b - a, 3_600_000, "zweite 2-Uhr-Stunde");
        let c = naechster(b, 60);
        assert_eq!(ort(c).h, 3);
        // Frühjahr: 29.03.2026 02:00 MEZ → 03:00 MESZ
        let a = zeitpunkt_lesen("2026-03-29T01:00:00").unwrap();
        assert_eq!(ort(naechster(a, 60)).h, 3);
    }
}
