//! Eingänge finden: Die Kreuzschiene meldet jede Senke vom Typ Recorder bei der
//! Multicast-Verwaltung als kreuzschiene.<welle>.senke.recorder.<eingang> an.
//! Der Recorder liest dort die Liste (alle 60 s und nach mcast.lease.*) und meldet
//! sich bei jedem Eingang als Empfänger. Ohne Dienst gelten nur die festen EINGAENGE.

use crate::log;
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddrV4, TcpStream, ToSocketAddrs};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub struct Gefunden {
    pub welle: String,
    pub name: String,
    pub adresse: SocketAddrV4,
    pub format: String,
    pub titel: String,
}

/// Minimaler HTTP/1.0-Aufruf mit JSON
pub fn aufruf(basis: &str, methode: &str, pfad: &str) -> Result<(u16, Value), String> {
    let rest = basis.strip_prefix("http://").ok_or("MULTICAST_URL muss mit http:// beginnen")?;
    let hostport = rest.split('/').next().unwrap_or(rest);
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "Port in MULTICAST_URL ungültig")?),
        None => (hostport, 80),
    };
    let addr = (host, port).to_socket_addrs().map_err(|e| format!("{host}: {e}"))?.next().ok_or("keine Adresse")?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok();
    s.set_write_timeout(Some(Duration::from_secs(3))).ok();
    let req = format!("{methode} {pfad} HTTP/1.0\r\nHost: {hostport}\r\nAccept: application/json\r\nContent-Length: 0\r\n\r\n");
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    s.take(4 << 20).read_to_end(&mut out).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out);
    let (kopf, rumpf) = text.split_once("\r\n\r\n").ok_or("Antwort unvollständig")?;
    let code: u16 = kopf.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or("Antwort ohne Status")?;
    Ok((code, serde_json::from_str(rumpf).unwrap_or(Value::Null)))
}

/// kreuzschiene.<welle>.senke.recorder.<eingang> → (welle, eingang)
pub fn name_lesen(n: &str) -> Option<(String, String)> {
    let rest = n.strip_prefix("kreuzschiene.")?;
    let (welle, rest) = rest.split_once('.')?;
    let eingang = rest.strip_prefix("senke.recorder.")?;
    (!welle.is_empty() && !eingang.is_empty() && !eingang.contains('.')).then(|| (welle.to_string(), eingang.to_string()))
}

pub fn aus_liste(v: &Value) -> Vec<Gefunden> {
    v["leases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            let (welle, name) = name_lesen(l["name"].as_str()?)?;
            let ip = l["adresse"].as_str()?.parse().ok()?;
            let port = l["port"].as_u64().unwrap_or(5004) as u16;
            let format = l["format"].as_str().unwrap_or("L24").split('/').next().unwrap_or("L24").to_string();
            Some(Gefunden { welle, name, adresse: SocketAddrV4::new(ip, port), format, titel: l["titel"].as_str().unwrap_or("").to_string() })
        })
        .collect()
}

pub fn suchen(url: &str) -> Result<Vec<Gefunden>, String> {
    match aufruf(url, "GET", "/api/leases")? {
        (200, v) => Ok(aus_liste(&v)),
        (c, v) => Err(format!("Antwort {c} {}", v["fehler"].as_str().unwrap_or(""))),
    }
}

/// Beim Dienst als Empfänger anmelden (erscheint dort in der Liste)
pub fn anmelden(url: &str, name: &str) {
    if let Err(e) = aufruf(url, "GET", &format!("/api/leases/{name}?empfaenger=recorder")) {
        log!("Multicast-Verwaltung: Anmeldung {name}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn namen() {
        assert_eq!(name_lesen("kreuzschiene.welle1.senke.recorder.doku"), Some(("welle1".into(), "doku".into())));
        assert_eq!(name_lesen("kreuzschiene.welle1.senke.encoder"), None);
        assert_eq!(name_lesen("playout.welle1.ausgang"), None);
        let v = json!({ "leases": [
            { "name": "kreuzschiene.eifelradio.senke.recorder.roh", "adresse": "239.255.20.7", "port": 5004, "format": "L24/48000/2", "titel": "Recorder roh" },
            { "name": "kreuzschiene.eifelradio.senke.encoder", "adresse": "239.255.10.3", "port": 5004 } ] });
        let g = aus_liste(&v);
        assert_eq!(g.len(), 1);
        assert_eq!((g[0].name.as_str(), g[0].adresse.to_string().as_str(), g[0].format.as_str()), ("roh", "239.255.20.7:5004", "L24"));
    }
}
