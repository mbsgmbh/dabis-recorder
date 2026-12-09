//! Recorder-Eingänge: RTP-Empfang (L24/L16, 48 kHz Stereo) in einen Ringpuffer.
//!
//! Jeder Eingang ist eine Senke vom Typ Recorder in der Kreuzschiene
//! (Name kreuzschiene.<welle>.senke.recorder.<eingang>). Der Empfang hält die
//! Zeitachse lückenlos: bleiben Pakete aus, schreibt er Stille im Takt der Uhr,
//! damit Doku-Dateien und Mitschnitte zur Wanduhr passen. Leser (Doku, Mitschnitte)
//! merken sich ihre Position als Rahmennummer und lesen nach, so weit der Puffer reicht.

use crate::log;
use crate::util::{unix_ms, AtomicF64};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const RATE: u64 = 48_000;
pub const CH: usize = 2;

/// Ringpuffer in Rahmen (1 Rahmen = 2 Abtastwerte)
pub struct Ring {
    buf: VecDeque<f32>,
    kap: usize,
    /// Rahmen, die je geschrieben wurden (= Position hinter dem letzten Rahmen)
    pub ende: u64,
    /// Wanduhr (unix ms) des Rahmens `ende`
    pub ende_ms: i64,
}

impl Ring {
    pub fn neu(sek: u32) -> Ring {
        let kap = sek as usize * RATE as usize;
        Ring { buf: VecDeque::with_capacity(kap * CH), kap, ende: 0, ende_ms: unix_ms() }
    }
    pub fn anfang(&self) -> u64 {
        self.ende - (self.buf.len() / CH) as u64
    }
    pub fn schreiben(&mut self, s: &[f32], jetzt_ms: i64) {
        self.buf.extend(s);
        let zu_viel = self.buf.len().saturating_sub(self.kap * CH);
        if zu_viel > 0 {
            self.buf.drain(..zu_viel);
        }
        self.ende += (s.len() / CH) as u64;
        self.ende_ms = jetzt_ms;
    }
    /// Rahmen ab `von` (höchstens `max`) anhängen; Rückgabe: neue Position.
    /// Liegt `von` vor dem Pufferanfang, beginnt das Lesen am Anfang (Verlust).
    pub fn lesen(&self, von: u64, max: usize, out: &mut Vec<f32>) -> u64 {
        let von = von.max(self.anfang());
        if von >= self.ende {
            return von;
        }
        let n = ((self.ende - von) as usize).min(max);
        let i = (von - self.anfang()) as usize * CH;
        let (a, b) = self.buf.as_slices();
        for k in i..i + n * CH {
            out.push(if k < a.len() { a[k] } else { b[k - a.len()] });
        }
        von + n as u64
    }
    /// Rahmenposition zu einem Zeitpunkt (unix ms), auf den Puffer begrenzt
    pub fn position(&self, ms: i64) -> u64 {
        let zurueck = ((self.ende_ms - ms).max(0) as u64) * RATE / 1000;
        self.ende.saturating_sub(zurueck).max(self.anfang())
    }
    /// Zeitpunkt (unix ms) einer Rahmenposition
    pub fn zeit(&self, pos: u64) -> i64 {
        self.ende_ms - ((self.ende.saturating_sub(pos)) * 1000 / RATE) as i64
    }
}

pub struct Eingang {
    pub welle: String,
    pub name: String,
    pub titel: Mutex<String>,
    pub adresse: Mutex<SocketAddrV4>,
    /// L24 | L16
    pub format: Mutex<String>,
    /// woher: multicast | fest
    pub herkunft: String,
    pub ring: Mutex<Ring>,
    pub pegel_dbfs: AtomicF64,
    /// ab so vielen Sekunden ohne Pakete wird eine Lücke gemeldet (änderbar)
    pub luecke_s: AtomicF64,
    pub pakete: AtomicU64,
    /// unix ms des letzten Pakets (0 = noch keins)
    pub letztes_ms: AtomicI64,
    /// seit wann keine Pakete (unix ms, 0 = empfängt)
    pub luecke_seit: AtomicI64,
    pub fehler: Mutex<Option<String>>,
    pub stop: AtomicBool,
    /// nicht mehr in der Multicast-Verwaltung angemeldet (Empfang läuft weiter)
    pub verschwunden: AtomicBool,
}

impl Eingang {
    pub fn schluessel(&self) -> String {
        format!("{}/{}", self.welle, self.name)
    }
    pub fn mcast_name(&self) -> String {
        format!("kreuzschiene.{}.senke.recorder.{}", self.welle, self.name)
    }
    pub fn empfaengt(&self) -> bool {
        self.luecke_seit.load(Relaxed) == 0 && self.letztes_ms.load(Relaxed) > 0
    }
}

pub fn starten(welle: &str, name: &str, adresse: SocketAddrV4, format: &str, titel: &str, herkunft: &str, puffer_s: u32, iface: Option<String>, luecke_s: f64, ev: crate::Ev) -> Arc<Eingang> {
    let e = Arc::new(Eingang {
        welle: welle.into(),
        name: name.into(),
        titel: Mutex::new(titel.into()),
        adresse: Mutex::new(adresse),
        format: Mutex::new(format.into()),
        herkunft: herkunft.into(),
        ring: Mutex::new(Ring::neu(puffer_s)),
        pegel_dbfs: AtomicF64::default(),
        luecke_s: AtomicF64::default(),
        pakete: AtomicU64::new(0),
        letztes_ms: AtomicI64::new(0),
        luecke_seit: AtomicI64::new(unix_ms()),
        fehler: Mutex::new(None),
        stop: AtomicBool::new(false),
        verschwunden: AtomicBool::new(false),
    });
    e.pegel_dbfs.set(f64::NEG_INFINITY);
    e.luecke_s.set(luecke_s);
    let e2 = e.clone();
    std::thread::Builder::new()
        .name(format!("rx-{}", e.schluessel()))
        .spawn(move || empfang(e2, iface, ev))
        .unwrap();
    e
}

fn socket(addr: SocketAddrV4, iface: Option<&str>) -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.set_reuse_port(true)?;
    let _ = s.set_recv_buffer_size(4 << 20);
    if addr.ip().is_multicast() {
        // an die Gruppenadresse binden: nur diese Gruppe kommt an, auch wenn andere denselben Port nutzen
        s.bind(&SocketAddrV4::new(*addr.ip(), addr.port()).into())?;
        let ifa = match iface {
            Some(i) => crate::net::resolve(i).map_err(std::io::Error::other)?,
            None => Ipv4Addr::UNSPECIFIED,
        };
        s.join_multicast_v4(addr.ip(), &ifa)?;
    } else {
        s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, addr.port()).into())?;
    }
    let u: UdpSocket = s.into();
    u.set_read_timeout(Some(Duration::from_millis(50)))?;
    Ok(u)
}

fn decode(l24: bool, p: &[u8], out: &mut Vec<f32>) -> bool {
    let fr = if l24 { 6 } else { 4 };
    if p.is_empty() || p.len() % fr != 0 {
        return false;
    }
    if l24 {
        for b in p.chunks_exact(3) {
            let v = ((b[0] as i32) << 24 | (b[1] as i32) << 16 | (b[2] as i32) << 8) >> 8;
            out.push(v as f32 / 8_388_608.0);
        }
    } else {
        for b in p.chunks_exact(2) {
            out.push(i16::from_be_bytes([b[0], b[1]]) as f32 / 32_768.0);
        }
    }
    true
}

/// RTP-Kopf überspringen; None bei RTCP oder Unsinn
pub fn nutzlast(buf: &[u8]) -> Option<&[u8]> {
    if buf.len() < 12 || buf[0] >> 6 != 2 || (200..=204).contains(&buf[1]) {
        return None;
    }
    let cc = (buf[0] & 0x0f) as usize;
    let mut off = 12 + 4 * cc;
    let mut end = buf.len();
    if buf[0] & 0x20 != 0 {
        end = end.checked_sub(*buf.last()? as usize)?;
    }
    if buf[0] & 0x10 != 0 {
        if off + 4 > end {
            return None;
        }
        off += 4 + 4 * u16::from_be_bytes([buf[off + 2], buf[off + 3]]) as usize;
    }
    (off <= end).then(|| &buf[off..end])
}

fn empfang(e: Arc<Eingang>, iface: Option<String>, ev: crate::Ev) {
    let mut sock: Option<(SocketAddrV4, UdpSocket)> = None;
    let mut pkt = vec![0u8; 2048];
    let mut s = Vec::with_capacity(4096);
    // Taktbezug: Zeitpunkt und Rahmenstand beim letzten Paket
    let mut bezug = (Instant::now(), 0u64);
    let mut spitze = 0f32;
    let mut spitze_t = Instant::now();
    let mut gemeldet = false;
    let mut naechster_versuch = Instant::now();
    while !e.stop.load(Relaxed) {
        let soll = *e.adresse.lock().unwrap();
        if sock.as_ref().map(|(a, _)| *a != soll).unwrap_or(true) && Instant::now() >= naechster_versuch {
            match socket(soll, iface.as_deref()) {
                Ok(u) => {
                    log!("Eingang {}: empfange {soll}", e.schluessel());
                    *e.fehler.lock().unwrap() = None;
                    sock = Some((soll, u));
                }
                Err(er) => {
                    let t = format!("{soll}: {er}");
                    if e.fehler.lock().unwrap().as_deref() != Some(t.as_str()) {
                        log!("Eingang {}: {t}", e.schluessel());
                    }
                    *e.fehler.lock().unwrap() = Some(t);
                    sock = None;
                    naechster_versuch = Instant::now() + Duration::from_secs(5);
                }
            }
        }
        let l24 = e.format.lock().unwrap().as_str() != "L16";
        let r = match &sock {
            Some((_, u)) => u.recv(&mut pkt),
            None => {
                std::thread::sleep(Duration::from_millis(50));
                Err(std::io::Error::from(ErrorKind::WouldBlock))
            }
        };
        let jetzt = Instant::now();
        let jetzt_ms = unix_ms();
        match r {
            Ok(n) => {
                let Some(p) = nutzlast(&pkt[..n]) else { continue };
                s.clear();
                if !decode(l24, p, &mut s) {
                    continue;
                }
                for x in &s {
                    spitze = spitze.max(x.abs());
                }
                let mut ring = e.ring.lock().unwrap();
                ring.schreiben(&s, jetzt_ms);
                bezug = (jetzt, ring.ende);
                drop(ring);
                e.pakete.fetch_add(1, Relaxed);
                e.letztes_ms.store(jetzt_ms, Relaxed);
                let seit = e.luecke_seit.swap(0, Relaxed);
                if seit != 0 && gemeldet {
                    gemeldet = false;
                    ev(&e.welle, "luecke", serde_json::json!({ "eingang": e.name, "aktiv": false, "seit": crate::util::iso(seit), "dauer_s": (jetzt_ms - seit) as f64 / 1000.0 }));
                }
            }
            Err(er) if matches!(er.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(er) => {
                log!("Eingang {}: {er}", e.schluessel());
                sock = None;
                naechster_versuch = Instant::now() + Duration::from_secs(1);
            }
        }
        // ohne Pakete: Stille im Takt der Uhr, damit die Zeitachse stimmt
        let still = jetzt.duration_since(bezug.0);
        if still > Duration::from_millis(200) {
            if e.luecke_seit.load(Relaxed) == 0 {
                e.luecke_seit.store(jetzt_ms - still.as_millis() as i64, Relaxed);
            }
            let mut ring = e.ring.lock().unwrap();
            let soll_ende = bezug.1 + (still.as_secs_f64() * RATE as f64) as u64;
            if soll_ende > ring.ende {
                let n = ((soll_ende - ring.ende) as usize).min(RATE as usize) * CH;
                s.clear();
                s.resize(n, 0.0);
                ring.schreiben(&s, jetzt_ms);
            }
            let seit = e.luecke_seit.load(Relaxed);
            if !gemeldet && seit != 0 && (jetzt_ms - seit) as f64 >= e.luecke_s.get() * 1000.0 {
                gemeldet = true;
                drop(ring);
                ev(&e.welle, "luecke", serde_json::json!({ "eingang": e.name, "aktiv": true, "seit": crate::util::iso(seit) }));
            }
        }
        if spitze_t.elapsed() >= Duration::from_millis(300) {
            e.pegel_dbfs.set(if spitze > 0.0 { 20.0 * (spitze as f64).log10() } else { f64::NEG_INFINITY });
            spitze = 0.0;
            spitze_t = Instant::now();
        }
    }
    log!("Eingang {}: Empfang beendet", e.schluessel());
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ring() {
        let mut r = Ring::neu(10);
        r.kap = 4;
        r.schreiben(&[1., 1., 2., 2., 3., 3.], 1000);
        assert_eq!((r.anfang(), r.ende), (0, 3));
        r.schreiben(&[4., 4., 5., 5.], 2000);
        assert_eq!((r.anfang(), r.ende), (1, 5));
        let mut o = Vec::new();
        assert_eq!(r.lesen(0, 2, &mut o), 3);
        assert_eq!(o, vec![2., 2., 3., 3.]);
        o.clear();
        assert_eq!(r.lesen(3, 10, &mut o), 5);
        assert_eq!(o, vec![4., 4., 5., 5.]);
        assert_eq!(r.position(2000), 5);
        assert_eq!(r.position(0), 1);
    }
    #[test]
    fn rtp_und_decode() {
        let mut p = vec![0x80, 97, 0, 1, 0, 0, 0, 48, 0, 0, 0, 7];
        p.extend_from_slice(&[0x40, 0, 0, 0xC0, 0, 0]);
        let n = nutzlast(&p).unwrap();
        let mut o = Vec::new();
        assert!(decode(true, n, &mut o));
        assert_eq!(o, vec![0.5, -0.5]);
        assert!(nutzlast(&[0x80, 200, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
    }
}
