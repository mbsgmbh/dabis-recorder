//! Dateien schreiben: Abtastwerte aus dem Ringpuffer per stdin an ffmpeg.
//! Geschrieben wird in eine versteckte .part-Datei, fertig wird sie umbenannt.

use crate::eingang::{Eingang, CH, RATE};
use crate::loudness::Messer;
use crate::log;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

pub const FORMATE: [&str; 4] = ["wav", "flac", "mp3", "opus"];

pub fn endung(format: &str) -> &'static str {
    match format {
        "wav" => "wav",
        "flac" => "flac",
        "mp3" => "mp3",
        _ => "opus",
    }
}

pub fn mime(pfad: &str) -> &'static str {
    match pfad.rsplit('.').next().unwrap_or("") {
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "opus" | "ogg" => "audio/ogg",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

/// ffmpeg-Argumente für die Ausgabe
pub fn ausgabe_args(format: &str, kbps: u32) -> Vec<String> {
    let k = format!("{}k", kbps.clamp(32, 320));
    let v: Vec<&str> = match format {
        "wav" => vec!["-c:a", "pcm_s24le", "-rf64", "auto", "-f", "wav"],
        "flac" => vec!["-c:a", "flac", "-sample_fmt", "s32", "-bits_per_raw_sample", "24", "-f", "flac"],
        "mp3" => vec!["-c:a", "libmp3lame", "-b:a", &k, "-f", "mp3"],
        _ => vec!["-c:a", "libopus", "-b:a", &k, "-application", "audio", "-f", "ogg"],
    };
    v.into_iter().map(String::from).collect()
}

pub fn part(pfad: &Path) -> PathBuf {
    let n = pfad.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    pfad.with_file_name(format!(".{n}.part"))
}

pub struct Ausgabe {
    pub pfad: PathBuf,
    kind: Child,
    stdin: Option<ChildStdin>,
    pub messer: Messer,
    pub rahmen: u64,
    pub fehler: Option<String>,
}

impl Ausgabe {
    pub fn oeffnen(ffmpeg: &str, pfad: &Path, format: &str, kbps: u32, meta: &[(String, String)]) -> Result<Ausgabe, String> {
        if let Some(d) = pfad.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let tmp = part(pfad);
        let mut c = Command::new(ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "pipe:0"]);
        for (k, v) in meta {
            c.arg("-metadata").arg(format!("{k}={v}"));
        }
        c.args(ausgabe_args(format, kbps)).arg(&tmp);
        c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut kind = c.spawn().map_err(|e| format!("ffmpeg starten: {e}"))?;
        let stdin = kind.stdin.take();
        Ok(Ausgabe { pfad: pfad.to_path_buf(), kind, stdin, messer: Messer::new(), rahmen: 0, fehler: None })
    }

    pub fn schreiben(&mut self, s: &[f32]) {
        if s.is_empty() || self.fehler.is_some() {
            return;
        }
        self.messer.block(s);
        self.rahmen += (s.len() / CH) as u64;
        let mut b = Vec::with_capacity(s.len() * 4);
        for x in s {
            b.extend_from_slice(&x.to_le_bytes());
        }
        if let Some(w) = self.stdin.as_mut() {
            if let Err(e) = w.write_all(&b) {
                self.fehler = Some(format!("ffmpeg schreibt nicht mehr: {e}"));
            }
        }
    }

    pub fn dauer_s(&self) -> f64 {
        self.rahmen as f64 / RATE as f64
    }

    /// Datei abschließen; Ok(Größe in Bytes)
    pub fn schliessen(mut self) -> Result<u64, String> {
        drop(self.stdin.take());
        let out = self.kind.wait_with_output().map_err(|e| e.to_string())?;
        let tmp = part(&self.pfad);
        if !out.status.success() {
            let t = String::from_utf8_lossy(&out.stderr).trim().lines().last().unwrap_or("").to_string();
            let _ = std::fs::remove_file(&tmp);
            return Err(self.fehler.unwrap_or_else(|| format!("ffmpeg: {}", if t.is_empty() { out.status.to_string() } else { t })));
        }
        std::fs::rename(&tmp, &self.pfad).map_err(|e| format!("{}: {e}", self.pfad.display()))?;
        if let Some(f) = self.fehler {
            log!("{}: {f}", self.pfad.display());
        }
        Ok(std::fs::metadata(&self.pfad).map(|m| m.len()).unwrap_or(0))
    }
}

/// Rahmen ab `pos` lesen, höchstens bis `bis` (Rahmenposition); Rückgabe neue Position
pub fn nachlesen(e: &Eingang, pos: u64, bis: Option<u64>, out: &mut Vec<f32>) -> u64 {
    out.clear();
    let ring = e.ring.lock().unwrap();
    let max = match bis {
        Some(b) => b.saturating_sub(pos.max(ring.anfang())) as usize,
        None => usize::MAX,
    };
    ring.lesen(pos, max.min(RATE as usize * 2), out)
}

/// Abschnitt aus vorhandenen Dateien schneiden (Doku → Ausschnitt): Liste (Datei, ab Sekunde)
pub fn schneiden(ffmpeg: &str, teile: &[(PathBuf, f64)], dauer_s: f64, ziel: &Path, format: &str, kbps: u32, meta: &[(String, String)]) -> Result<u64, String> {
    if teile.is_empty() {
        return Err("keine Doku-Datei für diesen Zeitraum".into());
    }
    if let Some(d) = ziel.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let tmp = part(ziel);
    let mut c = Command::new(ffmpeg);
    c.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
    for (p, ab) in teile {
        if *ab > 0.0 {
            c.arg("-ss").arg(format!("{ab:.3}"));
        }
        c.arg("-i").arg(p);
    }
    let n = teile.len();
    let filt = format!("{}concat=n={n}:v=0:a=1[a]", (0..n).map(|i| format!("[{i}:a]")).collect::<String>());
    c.args(["-filter_complex", &filt, "-map", "[a]", "-ar", "48000", "-ac", "2"]).arg("-t").arg(format!("{dauer_s:.3}"));
    for (k, v) in meta {
        c.arg("-metadata").arg(format!("{k}={v}"));
    }
    c.args(ausgabe_args(format, kbps)).arg(&tmp);
    let out = c.output().map_err(|e| format!("ffmpeg: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("ffmpeg: {}", String::from_utf8_lossy(&out.stderr).trim().lines().last().unwrap_or("Fehler")));
    }
    std::fs::rename(&tmp, ziel).map_err(|e| e.to_string())?;
    Ok(std::fs::metadata(ziel).map(|m| m.len()).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ffmpeg_schreibt_alle_formate() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let d = std::env::temp_dir().join(format!("rec-test-{}", std::process::id()));
        for f in FORMATE {
            let p = d.join(format!("t.{}", endung(f)));
            let mut a = Ausgabe::oeffnen("ffmpeg", &p, f, 128, &[("title".into(), "Test".into())]).unwrap();
            let s: Vec<f32> = (0..48_000 * 2).map(|i| ((i / 2) as f32 * 0.05).sin() * 0.3).collect();
            a.schreiben(&s);
            assert!((a.dauer_s() - 1.0).abs() < 1e-9);
            let n = a.schliessen().unwrap();
            assert!(n > 1000, "{f}: {n}");
            assert!(!part(&p).exists());
        }
        let z = d.join("aus.mp3");
        schneiden("ffmpeg", &[(d.join("t.flac"), 0.5), (d.join("t.wav"), 0.0)], 1.2, &z, "mp3", 128, &[]).unwrap();
        assert!(z.exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
