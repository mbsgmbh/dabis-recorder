//! DABiS Recorder: Programmdokumentation und Mitschnitte.
//!
//!   [Kreuzschiene] Senken vom Typ Recorder → RTP-Multicast → [Eingänge mit Ringpuffer]
//!        → Doku (Dauermitschnitt je Stunde, Titel-Index)   → doku/<welle>/…
//!        → Mitschnitte nach Regeln (Trigger, Sendeplan, Zeitplan, Bus, manuell) → mitschnitte/<welle>/…
//!   [Bus]  recorder.<welle>.fertig → n8n-Workflow → n8n.<welle>.recorder.erledigt
//!   [Web]  Oberfläche + API, Dateien für n8n per HTTP

mod bus;
mod config;
mod datei;
mod doku;
mod eingang;
mod loudness;
mod mcast;
mod mitschnitt;
mod net;
mod regeln;
mod shared;
mod util;
mod web;
mod zeit;

use serde_json::{json, Value};
use shared::Shared;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Ereignis eines Eingangs: (Welle, Typ, Daten)
pub type Ev = Arc<dyn Fn(&str, &str, Value) + Send + Sync>;

pub static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Relaxed);
}

/// Eingänge aus Multicast-Verwaltung und EINGAENGE abgleichen; Doku für Doku-Eingänge starten
fn eingaenge_abgleichen(sh: &Arc<Shared>, ev: &Ev) {
    let einst = sh.e();
    let feste = einst.feste();
    let mut soll: Vec<mcast::Gefunden> = feste
        .iter()
        .map(|f| mcast::Gefunden { welle: f.welle.clone(), name: f.name.clone(), adresse: f.adresse, format: "L24".into(), titel: String::new() })
        .collect();
    let mut dienst_ok = false;
    if let Some(url) = einst.multicast() {
        match mcast::suchen(url) {
            Ok(g) => {
                dienst_ok = true;
                if sh.multicast_fehler.lock().unwrap().take().is_some() {
                    log!("Multicast-Verwaltung wieder erreichbar");
                }
                for x in g {
                    if !soll.iter().any(|s| s.welle == x.welle && s.name == x.name) {
                        mcast::anmelden(url, &format!("kreuzschiene.{}.senke.recorder.{}", x.welle, x.name));
                        soll.push(x);
                    }
                }
            }
            Err(e) => {
                if sh.multicast_fehler.lock().unwrap().replace(e.clone()).is_none() {
                    log!("Multicast-Verwaltung nicht erreichbar ({e}), nur feste Eingänge");
                }
            }
        }
    }
    let mut map = sh.eingaenge.lock().unwrap();
    for g in &soll {
        let k = format!("{}/{}", g.welle, g.name);
        match map.get(&k) {
            Some(e) => {
                e.verschwunden.store(false, Relaxed);
                // Doku-Eingang geändert: Doku hier starten (die alte endet von selbst)
                if g.name == einst.doku_eingang && !sh.doku.lock().unwrap().contains_key(&k) {
                    doku::starten(sh.clone(), e.clone());
                }
                let mut a = e.adresse.lock().unwrap();
                if *a != g.adresse {
                    log!("Eingang {k}: Adresse {} → {}", *a, g.adresse);
                    *a = g.adresse;
                }
                *e.format.lock().unwrap() = g.format.clone();
                if !g.titel.is_empty() {
                    *e.titel.lock().unwrap() = g.titel.clone();
                }
            }
            None => {
                log!("Eingang {k} gefunden: {} ({})", g.adresse, if feste.iter().any(|f| f.welle == g.welle && f.name == g.name) { "fest" } else { "Multicast-Verwaltung" });
                let herkunft = if feste.iter().any(|f| f.welle == g.welle && f.name == g.name) { "fest" } else { "multicast" };
                let e = eingang::starten(&g.welle, &g.name, g.adresse, &g.format, &g.titel, herkunft, einst.puffer_s, sh.cfg.rtp_iface.clone(), einst.luecke_s, ev.clone());
                if g.name == einst.doku_eingang {
                    doku::starten(sh.clone(), e.clone());
                }
                map.insert(k, e);
            }
        }
    }
    // nur wenn der Dienst geantwortet hat: verschwundene Eingänge markieren (Empfang läuft weiter,
    // damit eine laufende Doku nicht abbricht, nur weil jemand die Senke umbenennt)
    if dienst_ok {
        for (k, e) in map.iter() {
            let da = soll.iter().any(|g| format!("{}/{}", g.welle, g.name) == *k);
            if !da && !e.verschwunden.swap(true, Relaxed) {
                log!("Eingang {k} ist in der Kreuzschiene nicht mehr angelegt");
            }
        }
    }
}

/// belegten Platz zählen (stündlich)
fn zaehlen(p: &std::path::Path) -> u64 {
    let mut n = 0;
    for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
        match e.file_type() {
            Ok(t) if t.is_dir() => n += zaehlen(&e.path()),
            Ok(_) => n += e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => {}
        }
    }
    n
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        let port = config::s("WEB_PORT").and_then(|p| p.parse().ok()).unwrap_or(8096);
        std::process::exit(web::healthcheck(port));
    }
    let cfg = match config::Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            log!("Konfigurationsfehler: {e}");
            std::process::exit(2);
        }
    };
    log!("DABiS Recorder {} startet, Daten in {}, Doku-Eingang „{}“", env!("CARGO_PKG_VERSION"), cfg.daten.display(), cfg.vorgaben.doku_eingang);
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    for d in ["doku", "mitschnitte", "ausschnitte"] {
        if let Err(e) = std::fs::create_dir_all(cfg.daten.join(d)) {
            log!("Ordner {}: {e}", cfg.daten.join(d).display());
        }
    }
    let sh = Arc::new(Shared::new(cfg.clone()));
    sh.einstellungen_laden();
    *sh.aufnahmen.lock().unwrap() = shared::json_laden(&sh.pfad("aufnahmen.json")).unwrap_or_default();
    mitschnitt::nach_neustart(&sh);
    match shared::json_laden::<Vec<regeln::Regel>>(&sh.pfad("regeln.json")) {
        Some(r) => *sh.regeln.lock().unwrap() = r,
        None if !sh.pfad("regeln.json").exists() => {
            *sh.regeln.lock().unwrap() = regeln::beispiele();
            sh.regeln_speichern();
            log!("Beispielregeln angelegt (alle aus)");
        }
        None => {}
    }

    if let Some(url) = cfg.nats_url.clone() {
        let (tx, rx) = std::sync::mpsc::channel();
        *sh.bus_tx.lock().unwrap() = Some(tx);
        let s = sh.clone();
        std::thread::Builder::new().name("nats".into()).spawn(move || bus::run(url, s, rx)).unwrap();
    } else {
        log!("NATS_URL leer: kein Bus");
    }
    {
        let s = sh.clone();
        std::thread::Builder::new().name("web".into()).spawn(move || web::run(s)).unwrap();
    }
    let ev: Ev = {
        let s = sh.clone();
        Arc::new(move |w: &str, t: &str, d: Value| s.eingang_ereignis(w, t, d))
    };

    let erledigt = Mutex::new(HashSet::new());
    // Pegel-Regeln: eigener Takt (100 ms), unabhängig von der Hauptschleife
    {
        let s = sh.clone();
        std::thread::Builder::new()
            .name("pegel".into())
            .spawn(move || {
                let mut z = HashMap::new();
                while !s.stop.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    regeln::pegel(&s, &mut z);
                }
            })
            .unwrap();
    }
    let mut letzte_suche = Instant::now() - Duration::from_secs(3600);
    let mut letzter_status = Instant::now();
    let mut letztes_aufraeumen = Instant::now() - Duration::from_secs(3000);
    while !STOP.load(Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        if sh.suchen.swap(false, Relaxed) || letzte_suche.elapsed() >= Duration::from_secs(60) {
            letzte_suche = Instant::now();
            eingaenge_abgleichen(&sh, &ev);
        }
        regeln::zeitplaene(&sh, &erledigt);
        if letzter_status.elapsed() >= Duration::from_secs(10) {
            letzter_status = Instant::now();
            let st = web::status_json(&sh);
            let d = json!({ "version": st["version"], "eingaenge": st["eingaenge"], "empfangen": st["empfangen"], "laufend": st["laufend"],
                            "doku": st["doku"], "frei_gb": st["speicher"]["frei"].as_u64().unwrap_or(0) / 1_000_000_000, "n8n_wartet": st["n8n_wartet"] });
            sh.ereignis(&cfg.welle, "status", d);
        }
        if letztes_aufraeumen.elapsed() >= Duration::from_secs(3600) {
            letztes_aufraeumen = Instant::now();
            let s = sh.clone();
            std::thread::spawn(move || {
                doku::aufraeumen(&s);
                mitschnitt::aufraeumen(&s);
                *s.belegt.lock().unwrap() = json!({ "doku": zaehlen(&s.pfad("doku")), "mitschnitte": zaehlen(&s.pfad("mitschnitte")), "ausschnitte": zaehlen(&s.pfad("ausschnitte")) });
            });
        }
    }
    log!("Beende: laufende Aufnahmen werden abgeschlossen");
    sh.stop.store(true, Relaxed);
    let t = Instant::now();
    while (!sh.laufend.lock().unwrap().is_empty() || !sh.doku.lock().unwrap().is_empty()) && t.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(300));
}
