# DABiS Recorder: Programmdokumentation und Mitschnitte
# Bauen:  docker compose build

# ---- 1. Programm bauen -------------------------------------------------------
FROM rust:1-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY ui ./ui
RUN cargo build --release

# ---- 2. Laufzeit-Image -------------------------------------------------------
# ffmpeg: Dateien schreiben (WAV, FLAC, MP3, Opus) und Ausschnitte schneiden
# tzdata: Dateinamen, Zeitpläne und Suche in Ortszeit (TZ=Europe/Berlin)
FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg tzdata \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10007 --home /data recorder \
 && mkdir -p /data && chown recorder /data
COPY --from=build /src/target/release/dabis-recorder /usr/local/bin/dabis-recorder
USER recorder
WORKDIR /data
ENV DATEN_DIR=/data WEB_PORT=8096 TZ=Europe/Berlin
EXPOSE 8096/tcp
HEALTHCHECK --interval=15s --timeout=5s --start-period=10s --retries=3 CMD ["dabis-recorder", "healthcheck"]
ENTRYPOINT ["dabis-recorder"]
