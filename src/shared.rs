//! Gemeinsamer Zustand: Eingänge, Mitschnitte, Regeln, Ereignisse, Bus.

use crate::eingang::Eingang;
use crate::mitschnitt::{Aufnahme, Laufend};
use crate::regeln::Regel;
use crate::util::{iso, unix_ms};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, RwLock};

#[derive(Default, Clone)]
pub struct BusStatus {
    pub verbunden: bool,
    pub seit: String,
    pub fehler: Option<String>,
    pub gesendet: u64,
    pub empfangen: u64,
}

/// Notiz für die Doku einer Welle: Titel (nownext) oder Trigger
#[derive(Clone, Debug)]
pub struct Notiz {
    pub ms: i64,
    pub art: &'static str,
    pub daten: Value,
}

pub struct Shared {
    pub cfg: crate::config::Config,
    /// im Betrieb einstellbar (Vorgaben aus der Umgebung + einstellungen.json)
    einst: RwLock<crate::config::Einstellungen>,
    pub stop: AtomicBool,
    pub bus: Mutex<BusStatus>,
    /// ausgehend: (Welle, Typ, Daten) → recorder.<welle>.<typ>
    pub bus_tx: Mutex<Option<Sender<(String, String, Value)>>>,
    pub ereignisse: Mutex<VecDeque<(u64, String, String, String, Value)>>,
    seq: AtomicU64,
    /// Schlüssel welle/eingang
    pub eingaenge: Mutex<BTreeMap<String, Arc<Eingang>>>,
    pub multicast_fehler: Mutex<Option<String>>,
    pub aufnahmen: Mutex<Vec<Aufnahme>>,
    pub laufend: Mutex<HashMap<String, Arc<Laufend>>>,
    pub regeln: Mutex<Vec<Regel>>,
    pub notizen: Mutex<HashMap<String, Vec<Notiz>>>,
    /// Doku: Schlüssel welle/eingang → Stand für Status und Oberfläche
    pub doku: Mutex<BTreeMap<String, Value>>,
    /// belegter Platz (Bytes): doku, mitschnitte, ausschnitte (stündlich gezählt)
    pub belegt: Mutex<Value>,
    /// Anstoß für die Eingangssuche (z. B. nach mcast.lease.*)
    pub suchen: AtomicBool,
}

impl Shared {
    pub fn new(cfg: crate::config::Config) -> Shared {
        Shared {
            einst: RwLock::new(cfg.vorgaben.clone()),
            cfg,
            stop: AtomicBool::new(false),
            bus: Mutex::new(BusStatus::default()),
            bus_tx: Mutex::new(None),
            ereignisse: Mutex::new(VecDeque::new()),
            seq: AtomicU64::new(0),
            eingaenge: Mutex::new(BTreeMap::new()),
            multicast_fehler: Mutex::new(None),
            aufnahmen: Mutex::new(Vec::new()),
            laufend: Mutex::new(HashMap::new()),
            regeln: Mutex::new(Vec::new()),
            notizen: Mutex::new(HashMap::new()),
            doku: Mutex::new(BTreeMap::new()),
            belegt: Mutex::new(json!({})),
            suchen: AtomicBool::new(true),
        }
    }

    pub fn pfad(&self, rel: &str) -> PathBuf {
        self.cfg.daten.join(rel)
    }

    /// Ereignis für Oberfläche und Bus (recorder.<welle>.<typ>)
    pub fn ereignis(&self, welle: &str, typ: &str, data: Value) {
        let n = self.seq.fetch_add(1, Relaxed) + 1;
        if typ != "status" {
            let mut e = self.ereignisse.lock().unwrap();
            e.push_back((n, iso(unix_ms()), welle.to_string(), typ.to_string(), data.clone()));
            while e.len() > 300 {
                e.pop_front();
            }
            crate::log!("Ereignis recorder.{welle}.{typ}: {data}");
        }
        if let Some(tx) = self.bus_tx.lock().unwrap().as_ref() {
            let _ = tx.send((welle.to_string(), typ.to_string(), data));
        }
    }

    /// Eingang meldet etwas (Lücke): an Bus und Doku
    pub fn eingang_ereignis(&self, welle: &str, typ: &str, data: Value) {
        self.ereignis(welle, &format!("doku.{typ}"), data);
    }

    /// Bus-Eingang ohne Meldung nach außen (Rückmeldungen, Befehle) nur in die Liste
    pub fn notieren(&self, welle: &str, typ: &str, data: Value) {
        let n = self.seq.fetch_add(1, Relaxed) + 1;
        let mut e = self.ereignisse.lock().unwrap();
        e.push_back((n, iso(unix_ms()), welle.to_string(), typ.to_string(), data));
        while e.len() > 300 {
            e.pop_front();
        }
    }

    pub fn ereignisse_seit(&self, seit: u64) -> Vec<Value> {
        self.ereignisse
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.0 > seit)
            .map(|(n, t, w, typ, d)| json!({ "nr": n, "zeit": t, "welle": w, "typ": typ, "daten": d }))
            .collect()
    }

    pub fn notiz(&self, welle: &str, art: &'static str, daten: Value) {
        let jetzt = unix_ms();
        let mut m = self.notizen.lock().unwrap();
        let v = m.entry(welle.to_string()).or_default();
        v.push(Notiz { ms: jetzt, art, daten });
        // zwei Tage reichen für jede Doku-Datei
        let grenze = jetzt - 2 * 86_400_000;
        if v.first().map(|n| n.ms < grenze).unwrap_or(false) {
            v.retain(|n| n.ms >= grenze);
        }
    }

    pub fn eingang(&self, welle: &str, name: &str) -> Option<Arc<Eingang>> {
        self.eingaenge.lock().unwrap().get(&format!("{welle}/{name}")).cloned()
    }

    pub fn aufnahmen_speichern(&self) {
        let a = self.aufnahmen.lock().unwrap().clone();
        json_speichern(&self.pfad("aufnahmen.json"), &serde_json::to_value(a).unwrap_or_default());
    }
    /// aktuelle Einstellungen (Kopie)
    pub fn e(&self) -> crate::config::Einstellungen {
        self.einst.read().unwrap().clone()
    }

    /// gespeicherte Abweichungen laden (beim Start). Ungültiges bleibt bei der Vorgabe.
    pub fn einstellungen_laden(&self) {
        let Some(v) = json_laden::<Value>(&self.pfad("einstellungen.json")) else { return };
        match self.cfg.vorgaben.mit(&v) {
            Ok(e) => *self.einst.write().unwrap() = e,
            Err(f) => crate::log!("einstellungen.json nicht übernommen ({f}), es gelten die Vorgaben aus recorder.env"),
        }
    }

    /// Änderung aus der Oberfläche: prüfen, übernehmen, Abweichungen speichern. `null` = Vorgabe.
    pub fn einstellungen_setzen(&self, aenderung: &Value) -> Result<crate::config::Einstellungen, String> {
        let akt = self.e();
        let mut a = aenderung.clone();
        // null = zurück auf die Vorgabe aus recorder.env
        let vorgabe = serde_json::to_value(&self.cfg.vorgaben).unwrap_or_default();
        if let Some(o) = a.as_object_mut() {
            for (k, v) in o.iter_mut() {
                if v.is_null() {
                    *v = vorgabe.get(k).cloned().unwrap_or(Value::Null);
                }
            }
        }
        let neu = akt.mit(&a)?;
        json_speichern(&self.pfad("einstellungen.json"), &neu.abweichungen(&self.cfg.vorgaben));
        *self.einst.write().unwrap() = neu.clone();
        for e in self.eingaenge.lock().unwrap().values() {
            e.luecke_s.set(neu.luecke_s);
        }
        self.suchen.store(true, Relaxed);
        Ok(neu)
    }

    pub fn regeln_speichern(&self) {
        let r = self.regeln.lock().unwrap().clone();
        json_speichern(&self.pfad("regeln.json"), &serde_json::to_value(r).unwrap_or_default());
    }
}

pub fn json_speichern(p: &Path, v: &Value) {
    let tmp = p.with_extension("json.tmp");
    let r = (|| -> std::io::Result<()> {
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&tmp, serde_json::to_vec_pretty(v).unwrap_or_default())?;
        std::fs::rename(&tmp, p)
    })();
    if let Err(e) = r {
        crate::log!("Speichern {}: {e}", p.display());
    }
}

pub fn json_laden<T: serde::de::DeserializeOwned>(p: &Path) -> Option<T> {
    let s = std::fs::read_to_string(p).ok()?;
    match serde_json::from_str(&s) {
        Ok(v) => Some(v),
        Err(e) => {
            let kopie = p.with_extension(format!("defekt-{}.json", unix_ms()));
            let _ = std::fs::copy(p, &kopie);
            crate::log!("{} nicht lesbar ({e}), gesichert als {}", p.display(), kopie.display());
            None
        }
    }
}
