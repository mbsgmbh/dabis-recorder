//! Schlanker NATS-Client (Textprotokoll, ohne async-Laufzeit), wie in der Kreuzschiene.
//!
//! Schreibt:  recorder.<welle>.{start,fertig,fehler,status,doku.luecke,doku.stille}
//!            Umschlag { id, type, source, time, schemaVersion, data }
//! Liest:     playout.*.trigger            → Regeln „Trigger“, Doku-Notizen
//!            playout.*.nownext            → Titel-Index der Doku
//!            sendeplan.*.faellig.>        → Regeln „Sendeplan“
//!            cmd.recorder.{start,stop}    → Antwort an reply-to
//!            n8n.*.recorder.{erledigt,fehlgeschlagen} → Rückmeldung der Workflows
//!            mcast.lease.>                → Eingänge neu suchen

use crate::log;
use crate::shared::Shared;
use crate::util::{iso, unix_ms};
use serde_json::{json, Value};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct Server {
    host: String,
    port: u16,
    user: Option<String>,
    pass: Option<String>,
}

fn parse_url(u: &str) -> Vec<Server> {
    u.split(',')
        .filter_map(|one| {
            let one = one.trim();
            let rest = one.strip_prefix("nats://").or_else(|| one.strip_prefix("tcp://")).unwrap_or(one);
            let (auth, hp) = match rest.rsplit_once('@') {
                Some((a, h)) => (Some(a), h),
                None => (None, rest),
            };
            let hp = hp.trim_end_matches('/');
            let (host, port) = match hp.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), p.parse().ok()?),
                None => (hp.to_string(), 4222),
            };
            let (user, pass) = match auth.map(|a| a.split_once(':')) {
                Some(Some((u, p))) => (Some(u.to_string()), Some(p.to_string())),
                _ => (auth.map(|a| a.to_string()), None),
            };
            (!host.is_empty()).then_some(Server { host, port, user, pass })
        })
        .collect()
}

pub fn umschlag(welle: &str, typ: &str, data: &Value) -> String {
    let now = unix_ms();
    json!({
        "id": format!("recorder-{welle}-{now}-{}", SEQ.fetch_add(1, Relaxed)),
        "type": typ, "source": format!("recorder/{welle}"), "time": iso(now), "schemaVersion": 1, "data": data,
    })
    .to_string()
}

pub fn run(url: String, sh: Arc<Shared>, rx: Receiver<(String, String, Value)>) {
    let servers = parse_url(&url);
    if servers.is_empty() {
        log!("NATS: Adresse {url} nicht lesbar, Bus aus");
        return;
    }
    let (mut i, mut wait) = (0usize, 2u64);
    while !sh.stop.load(Relaxed) {
        let srv = &servers[i % servers.len()];
        i += 1;
        let t0 = Instant::now();
        match session(srv, &sh, &rx) {
            Ok(()) => return,
            Err(e) => {
                log!("NATS {}:{}: {e}", srv.host, srv.port);
                let mut b = sh.bus.lock().unwrap();
                b.verbunden = false;
                b.fehler = Some(e);
                b.seit = iso(unix_ms());
            }
        }
        if t0.elapsed() > Duration::from_secs(30) {
            wait = 2;
        }
        let until = Instant::now() + Duration::from_secs(wait);
        while Instant::now() < until && !sh.stop.load(Relaxed) {
            while rx.try_recv().is_ok() {}
            std::thread::sleep(Duration::from_millis(200));
        }
        wait = (wait * 2).min(30);
    }
}

fn find_crlf(b: &[u8]) -> Option<usize> {
    b.windows(2).position(|w| w == b"\r\n")
}

fn session(srv: &Server, sh: &Arc<Shared>, rx: &Receiver<(String, String, Value)>) -> Result<(), String> {
    let addr = (srv.host.as_str(), srv.port).to_socket_addrs().map_err(|e| format!("nicht auflösbar: {e}"))?.next().ok_or("keine Adresse")?;
    let mut c = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    c.set_read_timeout(Some(Duration::from_secs(5))).ok();
    c.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut tmp = [0u8; 16 * 1024];
    let info = loop {
        if let Some(p) = find_crlf(&buf) {
            let line = String::from_utf8_lossy(&buf[..p]).to_string();
            buf.drain(..p + 2);
            break line;
        }
        let n = c.read(&mut tmp).map_err(|e| format!("keine INFO: {e}"))?;
        if n == 0 {
            return Err("Verbindung geschlossen".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let info: Value = serde_json::from_str(info.strip_prefix("INFO ").unwrap_or("{}")).unwrap_or(Value::Null);
    if info.get("tls_required").and_then(|v| v.as_bool()) == Some(true) {
        return Err("Server verlangt TLS, das wird nicht unterstützt".into());
    }
    let mut conn = json!({ "verbose": false, "pedantic": false, "tls_required": false, "echo": false,
        "name": "dabis-recorder", "lang": "rust", "version": env!("CARGO_PKG_VERSION"), "protocol": 1 });
    if let Some(u) = &srv.user {
        conn["user"] = json!(u);
    }
    if let Some(p) = &srv.pass {
        conn["pass"] = json!(p);
    }
    let hello = format!(
        "CONNECT {conn}\r\nPING\r\nSUB playout.*.trigger 1\r\nSUB playout.*.nownext 2\r\nSUB sendeplan.*.faellig.> 3\r\nSUB cmd.recorder.> 4\r\nSUB n8n.*.recorder.> 5\r\nSUB mcast.lease.> 6\r\n"
    );
    c.write_all(hello.as_bytes()).map_err(|e| e.to_string())?;
    c.set_read_timeout(Some(Duration::from_millis(100))).ok();
    let (mut verbunden, mut last_rx, mut pinged) = (false, Instant::now(), false);
    loop {
        if sh.stop.load(Relaxed) {
            // letzte Meldungen (fertig beim Beenden) noch abschicken
            while let Ok((w, t, d)) = rx.try_recv() {
                let body = umschlag(&w, &t, &d);
                let _ = c.write_all(format!("PUB recorder.{w}.{t} {}\r\n{body}\r\n", body.len()).as_bytes());
            }
            let _ = c.shutdown(std::net::Shutdown::Both);
            return Ok(());
        }
        match c.read(&mut tmp) {
            Ok(0) => return Err("Verbindung vom Server geschlossen".into()),
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                last_rx = Instant::now();
                pinged = false;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {}
            Err(e) => return Err(e.to_string()),
        }
        while let Some(p) = find_crlf(&buf) {
            let line = String::from_utf8_lossy(&buf[..p]).to_string();
            if let Some(rest) = line.strip_prefix("MSG ") {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                let len: usize = parts.last().and_then(|l| l.parse().ok()).ok_or("MSG ohne Länge")?;
                if buf.len() < p + 2 + len + 2 {
                    break;
                }
                let payload = buf[p + 2..p + 2 + len].to_vec();
                buf.drain(..p + 2 + len + 2);
                let subject = parts.first().copied().unwrap_or("").to_string();
                let sid = parts.get(1).copied().unwrap_or("").to_string();
                let reply = if parts.len() == 4 { Some(parts[2].to_string()) } else { None };
                sh.bus.lock().unwrap().empfangen += 1;
                if let Some(antwort) = on_msg(sh, &subject, &sid, &payload) {
                    if let Some(r) = reply {
                        let body = antwort.to_string();
                        c.write_all(format!("PUB {r} {}\r\n{body}\r\n", body.len()).as_bytes()).map_err(|e| e.to_string())?;
                    }
                }
                continue;
            }
            buf.drain(..p + 2);
            if line == "PING" {
                c.write_all(b"PONG\r\n").map_err(|e| e.to_string())?;
            } else if line == "PONG" {
                if !verbunden {
                    verbunden = true;
                    log!("NATS: verbunden mit {}:{}", srv.host, srv.port);
                    let mut b = sh.bus.lock().unwrap();
                    b.verbunden = true;
                    b.fehler = None;
                    b.seit = iso(unix_ms());
                }
            } else if let Some(e) = line.strip_prefix("-ERR") {
                let e = e.trim().trim_matches('\'').to_string();
                if !verbunden || e.to_lowercase().contains("authorization") {
                    return Err(format!("Server meldet: {e}"));
                }
                log!("NATS: {e}");
                sh.bus.lock().unwrap().fehler = Some(e);
            }
        }
        if verbunden {
            loop {
                match rx.try_recv() {
                    Ok((w, t, d)) => {
                        let body = umschlag(&w, &t, &d);
                        c.write_all(format!("PUB recorder.{w}.{t} {}\r\n{body}\r\n", body.len()).as_bytes()).map_err(|e| e.to_string())?;
                        sh.bus.lock().unwrap().gesendet += 1;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
        }
        let idle = last_rx.elapsed();
        if idle > Duration::from_secs(150) && !pinged {
            c.write_all(b"PING\r\n").map_err(|e| e.to_string())?;
            pinged = true;
        }
        if idle > Duration::from_secs(300) {
            return Err("keine Antwort mehr vom Server".into());
        }
    }
}

/// Teil 2 eines Themas (die Welle)
fn welle_aus(subject: &str) -> String {
    subject.split('.').nth(1).unwrap_or("").to_string()
}

pub fn on_msg(sh: &Arc<Shared>, subject: &str, sid: &str, payload: &[u8]) -> Option<Value> {
    let v: Value = serde_json::from_slice(payload).unwrap_or(Value::Null);
    // Umschlag { data: … } oder direkt die Daten
    let d = v.get("data").filter(|d| d.is_object()).cloned().unwrap_or(v.clone());
    match sid {
        "1" => {
            let w = welle_aus(subject);
            sh.notiz(&w, "trigger", d.clone());
            crate::regeln::bei_trigger(sh, &w, &d);
            None
        }
        "2" => {
            let w = welle_aus(subject);
            // nur bei Titelwechsel notieren
            let neu = d.get("current").and_then(|c| c.get("id").or(c.get("title"))).cloned();
            let alt = sh.notizen.lock().unwrap().get(&w).and_then(|n| n.iter().rev().find(|n| n.art == "titel").and_then(|n| n.daten.get("current").and_then(|c| c.get("id").or(c.get("title"))).cloned()));
            if neu.is_some() && neu != alt {
                sh.notiz(&w, "titel", d);
            }
            None
        }
        "3" => {
            let w = welle_aus(subject);
            let key = subject.splitn(4, '.').nth(3).unwrap_or("");
            crate::regeln::bei_sendeplan(sh, &w, key, &d);
            None
        }
        "4" => {
            let cmd = subject.strip_prefix("cmd.recorder.").unwrap_or("");
            let r = match cmd {
                "start" => crate::regeln::start_befehl(sh, &d, "bus"),
                "stop" => crate::regeln::stopp_befehl(sh, &d),
                c => Err(format!("Befehl {c} unbekannt (start, stop)")),
            };
            let w = crate::util::txt(d.get("welle"));
            sh.notieren(if w.is_empty() { &sh.cfg.welle } else { &w }, &format!("cmd.{cmd}"), d.clone());
            Some(match r {
                Ok(id) => json!({ "ok": true, "id": id }),
                Err(e) => json!({ "ok": false, "fehler": e }),
            })
        }
        "5" => {
            let w = welle_aus(subject);
            let art = subject.rsplit('.').next().unwrap_or("");
            if let Some(r) = crate::mitschnitt::rueckmeldung(sh, art, &d) {
                sh.notieren(&w, &format!("n8n.{art}"), json!({ "id": r.id, "name": r.name, "text": r.n8n_text }));
            }
            None
        }
        "6" => {
            if subject.contains(".senke.recorder.") {
                sh.suchen.store(true, Relaxed);
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn urls() {
        let s = parse_url("nats://modul:geheim@nats:4222, nats2");
        assert_eq!(s.len(), 2);
        assert_eq!((s[1].host.as_str(), s[1].port), ("nats2", 4222));
        assert_eq!(welle_aus("playout.welle1.trigger"), "welle1");
    }
}
