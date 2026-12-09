#![allow(dead_code)]
//! Lautheitsmessung nach ITU-R BS.1770-4 / EBU R128.
//!
//! K-Filter (Hochregal + Hochpass, Koeffizienten für 48 kHz aus BS.1770),
//! Energie je 100-ms-Teilblock über beide Kanäle (Gewicht 1).
//! Momentary = 400 ms, Short-term = 3 s, beide alle 100 ms aktualisiert.
//! Integrated: 400-ms-Blöcke mit 75 % Überlappung, absolutes Gate −70 LUFS,
//! relatives Gate −10 LU. Loudness Range nach EBU Tech 3342: Short-term-Werte
//! alle 100 ms, Gates −70 LUFS und −20 LU, Abstand 10. bis 95. Perzentil.
//! Integrated und LRA laufen über Histogramme mit 0,01 LU Auflösung, damit
//! der Speicher auch nach Tagen Messdauer konstant bleibt.
//! True Peak: 4-fache Überabtastung mit Polyphasen-FIR (Kaiser-Fenster).

use std::collections::VecDeque;
use std::f64::consts::PI;

#[cfg(test)]
const FS: f64 = 48_000.0;
const TEIL: usize = 4_800; // 100 ms
const HIST_MIN: f64 = -70.0;
const HIST_AUF: f64 = 100.0; // Bins je LU
const HIST_N: usize = 8_000; // −70 … +10 LUFS
const UEBER: usize = 4; // True-Peak-Überabtastung
const TAPS: usize = 16; // je Phase

#[derive(Clone, Copy)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    const fn neu(b: [f64; 3], a: [f64; 2]) -> Biquad {
        Biquad { b, a, z: [0.0; 2] }
    }
    #[inline]
    fn f(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// K-Filter, Stufe 1 (Kopfeffekt, Hochregal) und Stufe 2 (RLB-Hochpass), BS.1770-4 Tabelle 1 und 2
const K1: Biquad = Biquad::neu([1.535_124_859_586_97, -2.691_696_189_406_38, 1.198_392_810_852_85], [-1.690_659_293_182_41, 0.732_480_774_215_85]);
const K2: Biquad = Biquad::neu([1.0, -2.0, 1.0], [-1.990_047_454_833_98, 0.990_072_250_366_21]);

/// Lautheit aus Energie; unter −120 LUFS gilt als Stille
fn lufs(z: f64) -> Option<f64> {
    if z > 1e-12 {
        Some(-0.691 + 10.0 * z.log10())
    } else {
        None
    }
}

/// Histogramm über Lautheitswerte: Anzahl und Energiesumme je Bin
#[derive(Clone)]
struct Hist {
    n: Vec<u64>,
    e: Vec<f64>,
    summe_n: u64,
}

impl Hist {
    fn neu() -> Hist {
        Hist { n: vec![0; HIST_N], e: vec![0.0; HIST_N], summe_n: 0 }
    }
    fn mitte(i: usize) -> f64 {
        HIST_MIN + (i as f64 + 0.5) / HIST_AUF
    }
    /// nur Werte über dem absoluten Gate (−70 LUFS)
    fn rein(&mut self, z: f64) {
        let Some(l) = lufs(z) else { return };
        if l <= HIST_MIN {
            return;
        }
        let i = (((l - HIST_MIN) * HIST_AUF) as usize).min(HIST_N - 1);
        self.n[i] += 1;
        self.e[i] += z;
        self.summe_n += 1;
    }
    /// Energiemittel der Werte ab Bin `ab`
    fn mittel(&self, ab: usize) -> Option<f64> {
        let (n, e) = (ab..HIST_N).fold((0u64, 0.0), |a, i| (a.0 + self.n[i], a.1 + self.e[i]));
        if n == 0 {
            None
        } else {
            Some(e / n as f64)
        }
    }
    /// erster Bin, dessen Mitte über `l` liegt
    fn bin_ueber(l: f64) -> usize {
        let i = ((l - HIST_MIN) * HIST_AUF).floor();
        if i < 0.0 {
            0
        } else {
            let i = i as usize;
            if Hist::mitte(i.min(HIST_N - 1)) > l {
                i
            } else {
                i + 1
            }
        }
    }
    fn gegated(&self, rel_lu: f64) -> Option<(usize, f64)> {
        let za = self.mittel(0)?;
        let gr = lufs(za)? + rel_lu;
        let ab = Hist::bin_ueber(gr);
        Some((ab, self.mittel(ab)?))
    }
    fn perzentil(&self, ab: usize, p: f64) -> Option<f64> {
        let n: u64 = self.n[ab..].iter().sum();
        if n == 0 {
            return None;
        }
        // Nearest-Rank
        let rang = ((p / 100.0) * n as f64).ceil().max(1.0) as u64;
        let mut s = 0;
        for i in ab..HIST_N {
            s += self.n[i];
            if s >= rang {
                return Some(Hist::mitte(i));
            }
        }
        None
    }
}

/// True-Peak-Messung eines Kanals
struct TruePeak {
    h: [[f64; TAPS]; UEBER],
    buf: [f64; TAPS],
    pos: usize,
}

impl TruePeak {
    fn neu() -> TruePeak {
        // Prototyp-Tiefpass bei der ursprünglichen Nyquistfrequenz, Länge UEBER·TAPS, Kaiser β = 8
        let len = UEBER * TAPS;
        let mitte = (len - 1) as f64 / 2.0;
        let beta = 8.0;
        let i0 = |x: f64| {
            let (mut s, mut t) = (1.0, 1.0);
            for k in 1..30 {
                t *= (x / 2.0) / k as f64;
                s += t * t;
            }
            s
        };
        let mut proto = vec![0.0; len];
        for (k, v) in proto.iter_mut().enumerate() {
            let x = (k as f64 - mitte) / UEBER as f64;
            let si = if x.abs() < 1e-12 { 1.0 } else { (PI * x).sin() / (PI * x) };
            let r = (k as f64 - mitte) / mitte;
            let w = i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0(beta);
            *v = si * w;
        }
        let mut h = [[0.0; TAPS]; UEBER];
        for (p, ph) in h.iter_mut().enumerate() {
            for (t, c) in ph.iter_mut().enumerate() {
                *c = proto[t * UEBER + p];
            }
            // jede Phase mit Verstärkung 1 bei Gleichspannung
            let s: f64 = ph.iter().sum();
            for c in ph.iter_mut() {
                *c /= s;
            }
        }
        TruePeak { h, buf: [0.0; TAPS], pos: 0 }
    }
    /// gibt den größten Betrag der überabgetasteten Werte zurück
    #[inline]
    fn f(&mut self, x: f64) -> f64 {
        self.buf[self.pos] = x;
        self.pos = (self.pos + 1) % TAPS;
        let mut m = 0.0f64;
        for ph in &self.h {
            let mut y = 0.0;
            // neuestes Sample zuerst
            for (t, c) in ph.iter().enumerate() {
                y += c * self.buf[(self.pos + TAPS - 1 - t) % TAPS];
            }
            m = m.max(y.abs());
        }
        m.max(x.abs())
    }
}

pub struct Messer {
    k: [[Biquad; 2]; 2],
    tp: [TruePeak; 2],
    acc: f64,
    n: usize,
    teile: VecDeque<f64>,
    hist_i: Hist,
    hist_s: Hist,
    /// gemessene Zeit seit dem letzten Reset
    pub dauer_s: f64,
    /// True Peak (linear) seit der letzten Abfrage und seit dem Reset
    tp_akt: f64,
    tp_max: f64,
    /// True Peak (linear) des letzten Blocks, für Alarme
    pub tp_block: f64,
}

impl Default for Messer {
    fn default() -> Self {
        Self::new()
    }
}

impl Messer {
    pub fn new() -> Messer {
        Messer {
            k: [[K1, K2], [K1, K2]],
            tp: [TruePeak::neu(), TruePeak::neu()],
            acc: 0.0,
            n: 0,
            teile: VecDeque::with_capacity(31),
            hist_i: Hist::neu(),
            hist_s: Hist::neu(),
            dauer_s: 0.0,
            tp_akt: 0.0,
            tp_max: 0.0,
            tp_block: 0.0,
        }
    }

    /// Messung neu beginnen (Integrated, LRA, True-Peak-Maximum, Fenster)
    pub fn reset(&mut self) {
        self.k = [[K1, K2], [K1, K2]];
        self.teile.clear();
        self.acc = 0.0;
        self.n = 0;
        self.hist_i = Hist::neu();
        self.hist_s = Hist::neu();
        self.dauer_s = 0.0;
        self.tp_akt = 0.0;
        self.tp_max = 0.0;
    }

    /// Stereo, interleaved, 48 kHz
    pub fn block(&mut self, buf: &[f32]) {
        let mut tpb = 0.0f64;
        for fr in buf.chunks_exact(2) {
            let mut e = 0.0;
            for c in 0..2 {
                let x = fr[c] as f64;
                let p = self.tp[c].f(x);
                tpb = tpb.max(p);
                if p > self.tp_akt {
                    self.tp_akt = p;
                }
                let y0 = self.k[c][0].f(x);
                let y = self.k[c][1].f(y0);
                e += y * y;
            }
            self.acc += e;
            self.n += 1;
            if self.n == TEIL {
                self.teile.push_back(self.acc / TEIL as f64);
                if self.teile.len() > 30 {
                    self.teile.pop_front();
                }
                self.acc = 0.0;
                self.n = 0;
                self.dauer_s += 0.1;
                if let Some(z) = self.z_fenster(4) {
                    self.hist_i.rein(z);
                }
                if let Some(z) = self.z_fenster(30) {
                    self.hist_s.rein(z);
                }
            }
        }
        self.tp_block = tpb;
        if self.tp_akt > self.tp_max {
            self.tp_max = self.tp_akt;
        }
    }

    fn z_fenster(&self, n: usize) -> Option<f64> {
        if self.teile.len() < n {
            return None;
        }
        Some(self.teile.iter().rev().take(n).sum::<f64>() / n as f64)
    }

    /// Momentary (400 ms) in LUFS
    pub fn momentary(&self) -> Option<f64> {
        self.z_fenster(4).and_then(lufs)
    }
    /// Short-term (3 s) in LUFS
    pub fn short_term(&self) -> Option<f64> {
        self.z_fenster(30).and_then(lufs)
    }
    /// Integrated seit Reset in LUFS
    pub fn integrated(&self) -> Option<f64> {
        self.hist_i.gegated(-10.0).and_then(|(_, z)| lufs(z))
    }
    /// Loudness Range seit Reset in LU
    pub fn lra(&self) -> Option<f64> {
        let (ab, _) = self.hist_s.gegated(-20.0)?;
        let lo = self.hist_s.perzentil(ab, 10.0)?;
        let hi = self.hist_s.perzentil(ab, 95.0)?;
        Some(hi - lo)
    }
    /// True Peak seit der letzten Abfrage in dBTP, setzt den Zwischenwert zurück
    pub fn tp_abholen(&mut self) -> Option<f64> {
        let v = std::mem::replace(&mut self.tp_akt, 0.0);
        dbtp(v)
    }
    /// höchster True Peak seit Reset in dBTP
    pub fn tp_max(&self) -> Option<f64> {
        dbtp(self.tp_max.max(self.tp_akt))
    }
}

pub fn dbtp(v: f64) -> Option<f64> {
    if v > 0.0 {
        Some(20.0 * v.log10())
    } else {
        None
    }
}

