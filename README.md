# DABiS Recorder

Programmdokumentation (Dauermitschnitt) und Mitschnitte nach Regeln für die DABiS Cloud.
Die fertigen Dateien meldet der Recorder auf dem Bus, n8n verarbeitet sie weiter.

```
[Kreuzschiene] Senke vom Typ Recorder ──RTP L24/48k──▶ [Eingang mit Ringpuffer]
                                                        ├─▶ Doku: eine Datei je Stunde + Titel-Index
                                                        └─▶ Mitschnitte nach Regeln ──▶ recorder.<welle>.fertig ──▶ n8n
```

## Eingänge

Jeder Eingang ist eine Senke vom Typ **Recorder** in der Kreuzschiene. Sie meldet sich bei der
Multicast-Verwaltung als `kreuzschiene.<welle>.senke.recorder.<eingang>` an, der Recorder liest
die Liste dort (alle 60 s und nach `mcast.lease.*`) und empfängt die Adresse. Ohne Dienst gelten
nur feste Eingänge aus `EINGAENGE`.

Der Eingang mit dem Namen `DOKU_EINGANG` (Standard `doku`) wird dauerhaft dokumentiert.
Jeder Eingang hat einen Ringpuffer (`PUFFER_S`, Standard 120 s): daraus kommt der Vorlauf,
ein Mitschnitt kann also vor seinem Auslöser beginnen.

## Regeln (Oberfläche → Regeln, gespeichert in `regeln.json`)

| Auslöser | Start | Ende |
|---|---|---|
| trigger | `playout.<welle>.trigger`: Befehlsnummer, Triggername oder `drop:<id>` | Stopp-Trigger + Nachlauf oder Höchstdauer |
| sendeplan | `sendeplan.<welle>.faellig.<schlüssel>` (Zusatzfeld 2 `n8n:<schlüssel> -10`) | Elementdauer + Nachlauf |
| zeitplan | Wochentage, von (Ortszeit) | bis |
| pegel | Spitzenpegel des Eingangs `pegel_start_ms` lang über `pegel_start_db` (Vorgabe −30 dBFS, 500 ms); Beginn = erster lauter Moment minus Vorlauf | `pegel_stopp_ms` lang unter `pegel_stopp_db` (Vorgabe −45 dBFS, 10 000 ms) + Nachlauf. Nach Stopp von Hand erst nach einer ruhigen Phase wieder |
| bus | `cmd.recorder.start` mit `{ "regel": "<id>" }` | `cmd.recorder.stop` oder Höchstdauer |
| manuell | Oberfläche oder `POST api/aufnahmen` | Stopp oder Dauer |

## Bus

Schreibt `recorder.<welle>.{start,fertig,fehler,status,doku.luecke,doku.stille}` im üblichen Umschlag.
`fertig` enthält `datei`, `url` (für n8n: HTTP Request, Antwort als Datei), `smb`, `dauer_s`,
`loudness`, `dabis` (Sendeelement, Sendung, Sendeplan) und `rueckmeldung`.
n8n meldet über n8n-bus `n8n.<welle>.recorder.erledigt` bzw. `.fehlgeschlagen` mit `{ id, text, link }`.

`cmd.recorder.start` (Request/Reply): `{ welle, eingang, regel, name, dauer_s, vorlauf_s, format, n8n }` → `{ ok, id }`
`cmd.recorder.stop`: `{ id }` oder `{ regel, welle }`

## Ablage (`DATEN_DIR`, auf dem Server `/srv/dabis/audio/recorder`, Samba-Freigabe audio)

```
doku/<welle>/JJJJ/MM/TT/<welle>_JJJJ-MM-TT_HH-MM.opus  + .json (Titel, Trigger, Lücken, Stille, Lautheit)
mitschnitte/<welle>/JJJJ-MM-TT/<datum>_<zeit>_<regel>_<name>.wav
ausschnitte/<welle>_JJJJ-MM-TT_HHMMSS-HHMMSS.mp3
aufnahmen.json, regeln.json
```

Doku älter als `DOKU_TAGE` wird stündlich gelöscht (0 = nie); geschützte Abschnitte (`<datei>.schutz`) bleiben.

## Einstellungen

Oberfläche → **Einstellungen …** (`GET`/`PUT api/einstellungen`): Die Werte aus der Umgebung sind die Vorgaben,
Abweichungen speichert der Dienst in `einstellungen.json` (`null` = zurück auf die Vorgabe). Alles gilt sofort:
neue Doku-Qualität oder Dateilänge beginnt eine neue Datei, ein anderer Doku-Eingang beendet die alte Doku und
startet die neue. Nur der Puffer gilt erst nach einem Neustart (`POST api/neustart`, laufende Mitschnitte
werden abgeschlossen, Docker startet den Dienst neu). Nur in der Umgebung: `WELLE`, `NATS_URL`, `RTP_IFACE`,
`WEB_PORT`, `DATEN_DIR`, `FFMPEG`.

| Variable | Standard | |
|---|---|---|
| `WELLE` | welle1 | Standardwelle für Befehle ohne Welle |
| `NATS_URL` | – | Bus |
| `MULTICAST_URL` | http://multicast:9150 | leer = aus |
| `EINGAENGE` | – | feste Eingänge `welle/eingang=239.255.20.6:5004,…` |
| `RTP_IFACE` | – | Schnittstelle für den Multicast-Empfang |
| `PUFFER_S` | 120 | Ringpuffer je Eingang (Vorlauf) |
| `DOKU_EINGANG` | doku | |
| `DOKU_FORMAT` / `DOKU_KBPS` | opus / 96 | wav, flac, mp3, opus |
| `DOKU_MINUTEN` | 60 | Dateilänge, muss 1440 teilen |
| `DOKU_TAGE` | 92 | Aufbewahrung |
| `STILLE_DBFS` / `STILLE_S` | −50 / 30 | |
| `LUECKE_S` | 2 | ohne RTP-Pakete |
| `STANDARD_FORMAT` / `STANDARD_KBPS` | wav / 192 | für neue Regeln und Mitschnitte von Hand |
| `HTTP_BASIS` | http://recorder:8096 | Adresse für n8n in `url` |
| `SMB_BASIS` | \\\\dabiscloud\\audio\\recorder | nur Anzeige und `smb` |
| `WEB_PORT` | 8096 | |

## Entwickeln

```
cargo test
TZ=Europe/Berlin DATEN_DIR=/tmp/rec MULTICAST_URL= EINGAENGE="welle1/doku=239.255.20.6:5004" cargo run
```
