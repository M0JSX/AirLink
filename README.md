# AirLink

Low-latency, high-fidelity IP audio link for broadcast: two-way talkback, or a one-way
studio-to-transmitter link (STL). Both ends run the same binary, with a GUI or headless.

**Highlights**
- Opus low-delay (2.5 ms codec delay) or bit-perfect 24-bit PCM
- About 30–45 ms end to end on fibre, held at a **fixed, known delay** so the top of the hour lands right
- **Clock recovery** by high-quality resampling (no dropped frames), or bit-exact passthrough when both ends are GPS-locked
- **Dual-path bonding**: send over fibre and 4G at once; the receiver plays whichever copy arrives first
- The transmitter end dials the studio, so it needs **no port forward**
- Round-trip and end-to-end delay measurement, silence/link alarms, and a JSON status file

## Codec choice

| Mode | What it is | Codec delay | Bandwidth (stereo) | Use it for |
|---|---|---|---|---|
| `--codec opus` (default) | Opus, CELT-only restricted low-delay mode, CBR | 2.5 ms lookahead | 256 kb/s (up to 510) | Internet links, perceptually transparent at 256k+ |
| `--codec pcm` | Linear 24-bit / 48 kHz (L24) | 0 ms | 2.3 Mb/s | LAN or fat, clean links, bit-perfect audio |

The default is 5 ms frames, a 20 ms jitter buffer and 1× redundancy, which gives about 27.5 ms
one-way plus network and soundcard buffers. On a LAN, `--frame 2.5 --jitter 5` gets you under
10 ms.

## Install

Download from the GitHub Releases page:

| Platform | File | Notes |
|---|---|---|
| Windows 10/11 x64 | `AirLink-<ver>-windows-x64-setup.exe` | Setup wizard with Start Menu shortcut and uninstaller. Optionally adds a firewall rule so you can answer calls. |
| macOS 11+ (Apple Silicon + Intel) | `AirLink-<ver>-macos-universal.dmg` | Drag AirLink to Applications. Asks for microphone access on first call. |
| Debian/Ubuntu/Pi OS (amd64, arm64) | `airlink_<ver>-1_<arch>.deb` | `sudo apt install ./airlink_*.deb`. Adds a menu entry. `airlink --headless` for servers. |

**Unsigned builds:** until the app is code-signed, macOS will say it "can't be checked". Right-click
AirLink.app and choose **Open** once, or run `xattr -dr com.apple.quarantine /Applications/AirLink.app`.
On Windows, SmartScreen will ask you to confirm: click **More info → Run anyway**.

## Building installers

Push a tag to have GitHub Actions build every installer and publish a Release:

```sh
git tag v0.3.0 && git push origin v0.3.0
```

Or build locally:

```sh
# macOS -> dist/AirLink-<ver>-macos-universal.dmg
brew install cmake
./packaging/macos/build.sh
# Apple Silicon only (faster):  ARCHS=aarch64 ./packaging/macos/build.sh
# Signed + notarised: set MACOS_SIGN_IDENTITY, APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD
```

```powershell
# Windows -> dist\AirLink-<ver>-windows-x64-setup.exe
winget install Kitware.CMake JRSoftware.InnoSetup
.\packaging\windows\build.ps1
```

```sh
# Linux -> target/debian/airlink_<ver>-1_<arch>.deb
sudo apt install libasound2-dev libopus-dev pkg-config cmake \
  libxkbcommon-dev libgl1-mesa-dev libwayland-dev libx11-dev
cargo install cargo-deb
cargo deb
```

The macOS and Windows builds compile libopus from source and link it statically, so they
have no external dependencies. The .deb depends on the system `libopus0` and `libasound2`.

## Build from source

```sh
cargo build --release && ./target/release/airlink
```
(Install the same dependencies as above first.)

## Using it as an STL

Studio (send only; needs UDP 5004 reachable, either a forwarded port or a public IP):
```sh
airlink --send --stl --key s3cret -i "Scarlett"
```
Transmitter site (receive only; works behind NAT or 4G CGNAT because it dials out):
```sh
airlink --receive --stl --key s3cret --peer studio.example.com -o "USB Audio"
```
`--stl` = Opus 256k stereo, 5 ms frames, a 20 ms fixed buffer and redundancy 1, about **600 kb/s up
from the studio** per path and under 1 kb/s back.

### Dual path (fibre + 4G)

Give the transmitter end one `--via` per local address. Every packet goes out on every path,
and a path can drop entirely without a glitch:
```sh
airlink --receive --stl --key s3cret --peer studio.example.com \
        --via 192.168.1.20 --via 10.64.12.7
```
macOS and Windows send each socket out of the interface that owns its address. **On Linux,** add
source-based routing so the 4G-addressed socket really uses the 4G link (example for `wwan0`):
```sh
sudo ip route add default dev wwan0 table 100
sudo ip rule add from 10.64.12.7 table 100
```
Set the buffer for the slower path: a fibre-only buffer of 20 ms is fine, but bonded with 4G
use about 60–100 ms.

### Clock

- `--clock recover` (default): the receiver follows the sender's crystal with a 48-tap
  windowed-sinc resampler (> 95 dB SNR) under a slow control loop, so the delay stays
  fixed to within about a millisecond and nothing is dropped.
- `--clock locked`: both soundcards are on the same external reference (for example GPS word
  clock). Audio passes through bit-exact.

### Delay, monitoring and the pips

The receiver measures round-trip time every 250 ms and computes the true end-to-end delay
(sender input + frame + codec + network + buffer + output). Both ends show it, and both can write it:
```sh
airlink --send --stl --key s3cret --status-file /run/airlink.json \
        --alarm-cmd 'curl -s -d "$AIRLINK_EVENT: $AIRLINK_DETAIL" ntfy.sh/my-stl'
```
`/run/airlink.json` (rewritten every second):
```json
{"time":1765443600,"direction":"send only","link_up":true,"silent":false,"delay_ms":37.42,
 "rtt_ms":0.00,"buffer_ms":0.00,"drift_ppm":0.000,…,"remote":{"delay_ms":37.42,"buffer_ms":19.98,
 "concealed":0,"late":0,"drift_ppm":-12.410,"locked":false,"silent":false}}
```
A pips generator can read `delay_ms` and fire that much early, so the pips leave the transmitter on time.
Alarm events: `link_up`, `link_down`, `silence` (below -50 dBFS for `--silence` seconds) and `audio_ok`.

## GUI

- Presets: **Two-way talkback** and **STL (low latency)**
- Direction (two-way, send or receive), connect to a peer or wait to be contacted, shared key
- Codec, bitrate, frame size, channels, buffer, clock mode, redundancy and devices
- Advanced: local port, a second peer, and network paths (local IPs for bonding)
- Big **link delay** readout, round trip, buffer vs target, clock drift (ppm), packets per path,
  concealed/late, the far end's health (when sending), and an event log

## Headless

```sh
airlink --list
airlink --help      # all options
```

### Useful presets

```sh
# LAN, bit-perfect, lowest latency
airlink --peer 192.168.1.50 --codec pcm --frame 2.5 --jitter 5

# Internet, transparent stereo
airlink --peer studio.example.com --bitrate 256 --frame 5 --jitter 20 --redundancy 1

# Lossy 4G, tougher
airlink --peer studio.example.com --bitrate 192 --frame 10 --jitter 60 --redundancy 2
```

## How it works

- **Capture**: the soundcard callback slices audio into frames (2.5/5/10/20 ms) and hands them
  to the encoder thread without blocking.
- **Transport (protocol v2)**: UDP. Audio packets have a 22-byte header with a 64-bit sequence number,
  plus `--redundancy N` copies of the previous frames. The receiver sends a report every 250 ms.
  That registers it with the sender (opening NAT), measures RTT through an echo, and carries its
  buffer, loss, drift and delay back. A link token derived from `--key` rejects strangers.
  (Protocol v2 does not talk to 0.3.x.)
- **Paths**: one socket per `--via`. Audio goes out on all of them; frames are de-duplicated by
  sequence number in the jitter buffer.
- **Jitter buffer**: fixed target depth. Gaps are concealed with Opus PLC. Frame drop is a backstop only.
- **Clock recovery**: a PI controller trims the resample ratio (±500 ppm max) to hold buffer + resampler
  depth at target; it settles within a couple of minutes and holds the delay to within about 1 ms.

## Roadmap

- Retransmission requests when the round trip fits inside the buffer
- Silence failover to a local emergency audio file at the transmitter
- Encryption (Noise/ChaCha20)
- Directory/rendezvous server and NAT hole-punching
- EBU 3326 SIP mode for Comrex/Tieline interop
- Code signing (Apple Developer ID, Windows Authenticode)
- Saved settings and remote phonebook in the GUI
- Web UI for headless boxes (shared with AirSwitch)
