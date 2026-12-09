//! Oberfläche und API (tiny_http). Caddy leitet /recorder/* hierher (Anmeldung vorher im Portal).
//! n8n holt Dateien direkt über das Docker-Netz: http://recorder:8096/api/datei?pfad=…

use crate::mitschnitt;
use crate::regeln::{self, Regel};
use crate::shared::Shared;
use crate::util::{iso, txt, unix_ms};
use crate::zeit::{datum_lesen, ms_aus, ort, zeitpunkt_lesen};
use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const UI: &str = include_str!("../ui/index.html");

type Antwort = Response<Box<dyn Read + Send>>;

fn kopf(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

fn roh(code: u16, typ: &str, body: Vec<u8>) -> Antwort {
    let n = body.len();
    Response::new(StatusCode(code), vec![kopf("Content-Type", typ), kopf("Cache-Control", "no-store")], Box::new(std::io::Cursor::new(body)) as Box<dyn Read + Send>, Some(n), None)
}

fn j(code: u16, v: Value) -> Antwort {
    roh(code, "application/json; charset=utf-8", v.to_string().into_bytes())
}

fn fehler(code: u16, t: impl Into<String>) -> Antwort {
    j(code, json!({ "ok": false, "fehler": t.into() }))
}

fn query(url: &str) -> Vec<(String, String)> {
    url.split_once('?')
        .map(|(_, q)| q.split('&').filter_map(|p| p.split_once('=').map(|(k, v)| (dekodieren(k), dekodieren(v)))).collect())
        .unwrap_or_default()
}

fn dekodieren(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                    out.push(v);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn q<'a>(qs: &'a [(String, String)], k: &str) -> Option<&'a str> {
    qs.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
}

fn tag_ms(s: Option<&str>) -> i64 {
    s.and_then(datum_lesen).map(|(j, m, t)| ms_aus(j, m, t, 12, 0, 0)).unwrap_or_else(unix_ms)
}

/// Relativer Pfad unter DATEN_DIR, ohne .. und ohne versteckte Dateien außer .part
fn sicherer_pfad(sh: &Shared, rel: &str) -> Option<std::path::PathBuf> {
    let rel = rel.trim_start_matches('/');
    if rel.is_empty() || rel.split('/').any(|t| t == ".." || t.is_empty() || (t.starts_with('.') && !t.ends_with(".part"))) {
        return None;
    }
    if !(rel.starts_with("doku/") || rel.starts_with("mitschnitte/") || rel.starts_with("ausschnitte/")) {
        return None;
    }
    let p = sh.pfad(rel);
    p.is_file().then_some(p)
}

fn datei_senden(sh: &Shared, req: &Request, rel: &str, herunterladen: bool) -> Antwort {
    let Some(p) = sicherer_pfad(sh, rel) else { return fehler(404, "Datei nicht gefunden") };
    let Ok(mut f) = std::fs::File::open(&p) else { return fehler(404, "Datei nicht lesbar") };
    let gr = f.metadata().map(|m| m.len()).unwrap_or(0);
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut h = vec![
        kopf("Content-Type", crate::datei::mime(&name)),
        kopf("Accept-Ranges", "bytes"),
        kopf("Cache-Control", "no-store"),
        kopf("Content-Disposition", &format!("{}; filename=\"{}\"", if herunterladen { "attachment" } else { "inline" }, name.replace('"', ""))),
    ];
    let bereich = req.headers().iter().find(|x| x.field.equiv("Range")).and_then(|x| {
        let v = x.value.as_str().strip_prefix("bytes=")?;
        let (a, b) = v.split_once('-')?;
        let (a, b): (u64, u64) = if a.is_empty() { let n: u64 = b.parse().ok()?; (gr.saturating_sub(n), gr - 1) } else { (a.parse().ok()?, if b.is_empty() { gr - 1 } else { b.parse::<u64>().ok()?.min(gr - 1) }) };
        (a <= b && a < gr).then_some((a, b))
    });
    match bereich {
        Some((a, b)) => {
            if f.seek(SeekFrom::Start(a)).is_err() {
                return fehler(416, "Bereich ungültig");
            }
            h.push(kopf("Content-Range", &format!("bytes {a}-{b}/{gr}")));
            let n = (b - a + 1) as usize;
            Response::new(StatusCode(206), h, Box::new(f.take(n as u64)) as Box<dyn Read + Send>, Some(n), None)
        }
        None => Response::new(StatusCode(200), h, Box::new(f) as Box<dyn Read + Send>, Some(gr as usize), None),
    }
}

fn frei_bytes(p: &std::path::Path) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(p.to_string_lossy().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0).then(|| (s.f_bavail as u64 * s.f_frsize as u64, s.f_blocks as u64 * s.f_frsize as u64))
}

pub fn eingaenge_json(sh: &Shared) -> Vec<Value> {
    let regeln = sh.regeln.lock().unwrap().clone();
    let laufend = sh.laufend.lock().unwrap().keys().cloned().collect::<Vec<_>>();
    let aufn = sh.aufnahmen.lock().unwrap();
    sh.eingaenge
        .lock()
        .unwrap()
        .values()
        .map(|e| {
            let p = e.pegel_dbfs.get();
            let genutzt: Vec<String> = regeln.iter().filter(|r| r.eingang == e.name && (r.welle.is_empty() || r.welle == e.welle)).map(|r| r.name.clone()).collect();
            let doku = e.name == sh.e().doku_eingang;
            json!({
                "welle": e.welle, "name": e.name, "titel": *e.titel.lock().unwrap(), "adresse": e.adresse.lock().unwrap().to_string(),
                "format": *e.format.lock().unwrap(), "herkunft": e.herkunft, "multicast_name": e.mcast_name(),
                "empfaengt": e.empfaengt(), "pakete": e.pakete.load(Relaxed), "pegel_dbfs": if p.is_finite() { json!((p * 10.0).round() / 10.0) } else { Value::Null },
                "letztes": match e.letztes_ms.load(Relaxed) { 0 => Value::Null, t => json!(iso(t)) },
                "luecke_seit": match e.luecke_seit.load(Relaxed) { 0 => Value::Null, t => json!(iso(t)) },
                "fehler": *e.fehler.lock().unwrap(), "verschwunden": e.verschwunden.load(Relaxed),
                "doku": doku, "regeln": genutzt,
                "laufend": aufn.iter().filter(|a| a.welle == e.welle && a.eingang == e.name && laufend.contains(&a.id)).count(),
            })
        })
        .collect()
}

pub fn status_json(sh: &Shared) -> Value {
    let b = sh.bus.lock().unwrap().clone();
    let ein = eingaenge_json(sh);
    let laufend = sh.laufend.lock().unwrap().len();
    let a = sh.aufnahmen.lock().unwrap();
    let tag0 = crate::zeit::tagesbeginn(unix_ms());
    let n8n_fehler = a.iter().filter(|r| r.n8n_status.as_deref() == Some("fehlgeschlagen") && r.von_ms >= tag0).count();
    let n8n_wartet = a.iter().filter(|r| r.n8n_status.as_deref() == Some("wartet")).count();
    let fehler_heute = a.iter().filter(|r| r.status == "fehler" && r.von_ms >= tag0).count();
    let (frei, gesamt) = frei_bytes(&sh.cfg.daten).unwrap_or((0, 0));
    json!({
        "version": env!("CARGO_PKG_VERSION"), "welle": sh.cfg.welle,
        "eingaenge": ein.len(), "empfangen": ein.iter().filter(|e| e["empfaengt"] == true).count(),
        "doku": sh.doku.lock().unwrap().values().cloned().collect::<Vec<_>>(),
        "doku_eingang": sh.e().doku_eingang,
        "laufend": laufend, "n8n_wartet": n8n_wartet, "n8n_fehler": n8n_fehler, "fehler_heute": fehler_heute,
        "speicher": { "frei": frei, "gesamt": gesamt, "belegt": *sh.belegt.lock().unwrap() },
        "multicast": { "url": sh.e().multicast(), "fehler": *sh.multicast_fehler.lock().unwrap() },
        "bus": { "verbunden": b.verbunden, "seit": b.seit, "fehler": b.fehler, "gesendet": b.gesendet, "empfangen": b.empfangen },
    })
}

fn einstellungen(sh: &Shared) -> Value {
    let c = &sh.cfg;
    let e = sh.e();
    let mut v = serde_json::to_value(&e).unwrap_or_default();
    v["welle"] = json!(c.welle);
    v["formate"] = json!(crate::datei::FORMATE);
    v["arten"] = json!(regeln::ARTEN);
    v["nats"] = json!(c.nats_url.is_some());
    v["vorgaben"] = serde_json::to_value(&c.vorgaben).unwrap_or_default();
    v["geaendert"] = e.abweichungen(&c.vorgaben);
    v["laufend"] = json!(sh.laufend.lock().unwrap().len());
    v
}

fn body_json(req: &mut Request) -> Result<Value, String> {
    let mut s = String::new();
    req.as_reader().take(1 << 20).read_to_string(&mut s).map_err(|e| e.to_string())?;
    if s.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&s).map_err(|e| format!("JSON ungültig: {e}"))
}

fn wer(req: &Request) -> String {
    req.headers()
        .iter()
        .find(|h| h.field.equiv("X-Dabis-Name"))
        .or_else(|| req.headers().iter().find(|h| h.field.equiv("X-Dabis-Benutzer")))
        .map(|h| dekodieren(h.value.as_str()))
        .unwrap_or_default()
}

fn aufnahmen_json(sh: &Shared, tag: i64) -> Value {
    let (a, b) = (crate::zeit::tagesbeginn(tag), crate::zeit::tagesbeginn(tag) + 26 * 3_600_000);
    let ende = crate::zeit::tagesbeginn(b);
    let laufend: Vec<String> = sh.laufend.lock().unwrap().keys().cloned().collect();
    let liste: Vec<Value> = sh
        .aufnahmen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| (r.von_ms >= a && r.von_ms < ende) || laufend.contains(&r.id) || r.bis_ms.map(|x| x > a && r.von_ms < ende).unwrap_or(false))
        .map(|r| {
            let mut v = serde_json::to_value(r).unwrap_or_default();
            v["start_lokal"] = json!(ort(r.von_ms).iso());
            v["laeuft"] = json!(laufend.contains(&r.id));
            v["smb"] = json!(format!("{}\\{}", sh.e().smb_basis, r.datei.replace('/', "\\")));
            if r.status == "laeuft" {
                v["dauer_s"] = json!(((unix_ms() - r.von_ms).max(0) as f64 / 1000.0).round());
            }
            v
        })
        .collect();
    json!({ "tag": ort(tag).datum(), "aufnahmen": liste })
}

fn ausschnitt(sh: &Arc<Shared>, d: &Value, wer: &str) -> Result<Value, String> {
    let welle = txt(d.get("welle"));
    let welle = if welle.is_empty() { sh.cfg.welle.clone() } else { welle };
    let von = d.get("von").and_then(|v| v.as_str()).and_then(zeitpunkt_lesen).ok_or("von fehlt (2026-12-04T14:30:00)")?;
    let bis = d.get("bis").and_then(|v| v.as_str()).and_then(zeitpunkt_lesen).ok_or("bis fehlt")?;
    if bis <= von || bis - von > 6 * 3_600_000 {
        return Err("Zeitraum ungültig (höchstens 6 Stunden)".into());
    }
    let format = d.get("format").and_then(|v| v.as_str()).unwrap_or("mp3").to_string();
    if !crate::datei::FORMATE.contains(&format.as_str()) {
        return Err(format!("Format {format} unbekannt"));
    }
    let kbps = d.get("kbps").and_then(|v| v.as_u64()).unwrap_or(192) as u32;
    let teile = crate::doku::teile(sh, &welle, von, bis);
    let (ov, ob) = (ort(von), ort(bis));
    let rel = format!("ausschnitte/{welle}_{}_{:02}{:02}{:02}-{:02}{:02}{:02}.{}", ov.datum(), ov.h, ov.mi, ov.s, ob.h, ob.mi, ob.s, crate::datei::endung(&format));
    let name = txt(d.get("name"));
    let titel = if name.is_empty() { format!("Ausschnitt {welle} {} {}–{}", ov.datum(), &ov.uhr()[..5], &ob.uhr()[..5]) } else { name };
    let n = crate::datei::schneiden(&sh.cfg.ffmpeg, &teile, (bis - von) as f64 / 1000.0, &sh.pfad(&rel), &format, kbps, &[("title".into(), titel.clone())])?;
    let mut out = json!({ "ok": true, "datei": rel, "groesse": n, "smb": format!("{}\\{}", sh.e().smb_basis, rel.replace('/', "\\")) });
    if d.get("mitschnitt").and_then(|v| v.as_bool()) == Some(true) {
        // als fertiger Mitschnitt eintragen und an n8n melden
        let r = mitschnitt::Aufnahme {
            id: format!("aus_{}", unix_ms()),
            welle: welle.clone(),
            eingang: sh.e().doku_eingang.clone(),
            name: titel,
            regel_name: "Aus der Doku".into(),
            ausloeser: json!({ "art": "doku", "wer": wer }),
            format,
            kbps,
            von_ms: von,
            bis_ms: Some(bis),
            status: "fertig".into(),
            datei: rel,
            dauer_s: (bis - von) as f64 / 1000.0,
            groesse: n,
            n8n: true,
            n8n_status: Some("wartet".into()),
            ..Default::default()
        };
        sh.aufnahmen.lock().unwrap().push(r.clone());
        sh.aufnahmen_speichern();
        sh.ereignis(&welle, "fertig", mitschnitt::fertig_daten(&sh.e(), &r));
        out["id"] = json!(r.id);
    }
    Ok(out)
}

fn route(sh: &Arc<Shared>, req: &mut Request) -> Antwort {
    let url = req.url().to_string();
    let pfad = url.split('?').next().unwrap_or("").trim_end_matches('/').to_string();
    let qs = query(&url);
    let m = req.method().clone();
    let teile: Vec<&str> = pfad.trim_start_matches('/').split('/').collect();
    match (&m, teile.as_slice()) {
        (Method::Get, [""]) | (Method::Get, ["index.html"]) => roh(200, "text/html; charset=utf-8", UI.as_bytes().to_vec()),
        (Method::Get, ["health"]) => j(200, json!({ "ok": true })),
        (Method::Get, ["api", "status"]) => j(200, status_json(sh)),
        (Method::Get, ["api", "einstellungen"]) => j(200, einstellungen(sh)),
        // Teiländerung, null = zurück auf die Vorgabe aus recorder.env
        (Method::Put, ["api", "einstellungen"]) => {
            let d = match body_json(req) { Ok(d) => d, Err(e) => return fehler(400, e) };
            match sh.einstellungen_setzen(&d) {
                Ok(_) => {
                    let w = wer(req);
                    crate::log!("Einstellungen geändert{}: {d}", if w.is_empty() { String::new() } else { format!(" von {w}") });
                    j(200, einstellungen(sh))
                }
                Err(e) => fehler(400, e),
            }
        }
        // Neustart (Docker startet den Dienst neu): laufende Mitschnitte werden abgeschlossen
        (Method::Post, ["api", "neustart"]) => {
            let w = wer(req);
            crate::log!("Neustart angefordert{}", if w.is_empty() { String::new() } else { format!(" von {w}") });
            crate::STOP.store(true, std::sync::atomic::Ordering::Relaxed);
            j(200, json!({ "ok": true }))
        }
        (Method::Get, ["api", "eingaenge"]) => j(200, json!(eingaenge_json(sh))),
        (Method::Get, ["api", "ereignisse"]) => j(200, json!(sh.ereignisse_seit(q(&qs, "seit").and_then(|s| s.parse().ok()).unwrap_or(0)))),
        (Method::Get, ["api", "aufnahmen"]) => j(200, aufnahmen_json(sh, tag_ms(q(&qs, "tag")))),
        (Method::Post, ["api", "aufnahmen"]) => {
            let mut d = match body_json(req) { Ok(d) => d, Err(e) => return fehler(400, e) };
            let w = wer(req);
            if !w.is_empty() {
                d["wer"] = json!(w);
            }
            match regeln::start_befehl(sh, &d, "manuell") {
                Ok(id) => j(200, json!({ "ok": true, "id": id })),
                Err(e) => fehler(400, e),
            }
        }
        (Method::Post, ["api", "aufnahmen", id, "stop"]) => match mitschnitt::stoppen(sh, id, q(&qs, "sofort") != Some("1")) {
            Ok(()) => j(200, json!({ "ok": true })),
            Err(e) => fehler(409, e),
        },
        (Method::Post, ["api", "aufnahmen", id, "n8n"]) => match mitschnitt::erneut(sh, id) {
            Ok(()) => j(200, json!({ "ok": true })),
            Err(e) => fehler(409, e),
        },
        (Method::Patch, ["api", "aufnahmen", id]) => {
            let d = match body_json(req) { Ok(d) => d, Err(e) => return fehler(400, e) };
            match mitschnitt::bearbeiten(sh, id, &d) {
                Ok(r) => j(200, json!(r)),
                Err(e) => fehler(404, e),
            }
        }
        (Method::Delete, ["api", "aufnahmen", id]) => match mitschnitt::loeschen(sh, id) {
            Ok(()) => j(200, json!({ "ok": true })),
            Err(e) => fehler(409, e),
        },
        (Method::Get, ["api", "regeln"]) => j(200, json!(*sh.regeln.lock().unwrap())),
        (Method::Put, ["api", "regeln"]) => {
            let d = match body_json(req) { Ok(d) => d, Err(e) => return fehler(400, e) };
            let neu: Vec<Regel> = match serde_json::from_value(d) { Ok(r) => r, Err(e) => return fehler(400, format!("Regeln nicht lesbar: {e}")) };
            let mut ids = std::collections::HashSet::new();
            for r in &neu {
                if let Err(e) = r.pruefen() {
                    return fehler(400, e);
                }
                if !ids.insert(r.id.clone()) {
                    return fehler(400, format!("Kennung {} doppelt", r.id));
                }
            }
            *sh.regeln.lock().unwrap() = neu;
            sh.regeln_speichern();
            sh.notieren(&sh.cfg.welle, "regeln", json!({ "wer": wer(req), "anzahl": ids.len() }));
            j(200, json!({ "ok": true }))
        }
        (Method::Get, ["api", "doku"]) => {
            let w = q(&qs, "welle").map(String::from).unwrap_or_else(|| sh.cfg.welle.clone());
            let t = tag_ms(q(&qs, "tag"));
            j(200, json!({ "welle": w, "tag": ort(t).datum(), "abschnitte": crate::doku::tag(sh, &w, t) }))
        }
        (Method::Get, ["api", "doku", "zeitpunkt"]) => {
            let w = q(&qs, "welle").map(String::from).unwrap_or_else(|| sh.cfg.welle.clone());
            let Some(t) = q(&qs, "zeit").and_then(zeitpunkt_lesen) else { return fehler(400, "zeit fehlt (2026-12-04T14:32:10)") };
            match crate::doku::zeitpunkt(sh, &w, t) {
                Some(v) => j(200, v),
                None => fehler(404, format!("keine Doku für {w} um {}", ort(t).iso())),
            }
        }
        (Method::Post, ["api", "doku", "ausschnitt"]) => {
            let d = match body_json(req) { Ok(d) => d, Err(e) => return fehler(400, e) };
            match ausschnitt(sh, &d, &wer(req)) {
                Ok(v) => j(200, v),
                Err(e) => fehler(400, e),
            }
        }
        (Method::Post, ["api", "doku", "schutz"]) => {
            let d = match body_json(req) { Ok(d) => d, Err(e) => return fehler(400, e) };
            match crate::doku::schuetzen(sh, &txt(d.get("pfad")), d.get("an").and_then(|v| v.as_bool()).unwrap_or(true)) {
                Ok(()) => j(200, json!({ "ok": true })),
                Err(e) => fehler(400, e),
            }
        }
        (Method::Get, ["api", "datei"]) => datei_senden(sh, req, q(&qs, "pfad").unwrap_or(""), q(&qs, "laden") == Some("1")),
        _ => fehler(404, "unbekannt"),
    }
}

pub fn run(sh: Arc<Shared>) {
    let srv = match Server::http(("0.0.0.0", sh.cfg.web_port)) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            crate::log!("Web-Port {}: {e}", sh.cfg.web_port);
            std::process::exit(1);
        }
    };
    crate::log!("Oberfläche auf Port {}", sh.cfg.web_port);
    // mehrere Arbeiter: Dateien und Ausschnitte dürfen die Oberfläche nicht blockieren
    let mut h = Vec::new();
    for i in 0..6 {
        let (s, sh) = (srv.clone(), sh.clone());
        h.push(std::thread::Builder::new().name(format!("web{i}")).spawn(move || {
            while let Ok(mut req) = s.recv() {
                let a = route(&sh, &mut req);
                let _ = req.respond(a);
            }
        }).unwrap());
    }
    for t in h {
        let _ = t.join();
    }
}

pub fn healthcheck(port: u16) -> i32 {
    use std::io::Write;
    use std::time::Duration;
    let Ok(mut c) = std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)) else { return 1 };
    let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
    if c.write_all(b"GET /health HTTP/1.0\r\nHost: localhost\r\n\r\n").is_err() {
        return 1;
    }
    let mut r = String::new();
    let _ = c.read_to_string(&mut r);
    if r.starts_with("HTTP/1.0 200") || r.starts_with("HTTP/1.1 200") { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dekodierung() {
        assert_eq!(dekodieren("mitschnitte%2Fwelle1%2Fa+b.wav"), "mitschnitte/welle1/a b.wav");
        assert_eq!(dekodieren("Christian%20M%C3%BCller"), "Christian Müller");
    }
}
