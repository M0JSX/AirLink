# Changelog

## 0.4.0
- **STL mode**: `--send` / `--receive` one-way operation. The receiver dials the sender, so
  the transmitter site needs no port forward; it uses under 1 kb/s upstream.
- **Clock recovery**: 48-tap windowed-sinc resampler + PI loop replaces frame drop/insert;
  `--clock locked` for GPS word-clock setups (bit-exact passthrough)
- **Fixed, measured delay**: RTT via report/echo, and a true end-to-end delay estimate shown at both ends
- **Dual-path bonding**: `--via` per local address; every packet on every path, first copy wins
- Shared key (`--key`) link token; multiple `--peer`s
- Monitoring: `--alarm-cmd` (link_up/down, silence, audio_ok), `--status-file` JSON, `--silence`
- GUI: presets, direction, connection mode, key, clock, advanced paths, delay readout, far-end
  health and an event log
- Protocol v2 (not compatible with 0.3.x)

## 0.3.0
- Installers: Windows (Inno Setup), macOS universal .app + DMG, Linux .deb (amd64/arm64)
- App icon, embedded Windows resources
- GitHub Actions: CI on all platforms, tagged releases publish installers

## 0.2.0
- Cross-platform GUI (egui): call/answer, codec settings, device pickers, meters, live stats
- Headless mode (`--headless`) for servers and racks

## 0.1.0
- Two-way P2P link: Opus CELT low-delay or 24-bit PCM over UDP
- Redundancy, adaptive jitter buffer with PLC and drift correction
