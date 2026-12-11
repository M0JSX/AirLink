//! The link engine: soundcards + codec + UDP + jitter buffer, shared by the GUI and the CLI.
//!
//! Directions:
//! - **Duplex**: two-way talkback link (both ends send and receive).
//! - **Send**: one-way sender, e.g. the studio end of an STL. Streams to fixed peers and/or to
//!   any receiver that registers by sending reports (so the receiver needs no port forward).
//! - **Receive**: one-way receiver, e.g. the transmitter end. Sends a small report to the sender
//!   every 250 ms, which opens NAT, measures round-trip time and carries health back.
//!
//! Multiple network paths: with `vias`, one socket is bound per local address (e.g. fibre and
//! 4G). Every audio packet goes out on every path; the receiver plays whichever copy of each
//! frame arrives first, so a path can fail completely without a glitch.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::audio;
use crate::codec::{CodecKind, Enc, SR};
use crate::jitter::{Jitter, Stats, StreamParams};
use crate::proto::{self, Packet, Report};
use crate::Res;

pub const DEFAULT_PORT: u16 = 5004;
const MAX_UDP_PAYLOAD: usize = 1472; // 1500 MTU minus IPv4 + UDP headers
pub const FRAME_SIZES_MS: [f32; 4] = [2.5, 5.0, 10.0, 20.0];
const REPORT_EVERY: Duration = Duration::from_millis(250);
const PEER_TIMEOUT_US: u64 = 3_000_000;
const RESAMPLER_US: u64 = 500;
/// -50 dBFS
const SILENCE_LEVEL: f32 = 0.003_16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    Duplex,
    Send,
    Receive,
}

impl Direction {
    pub fn sends(self) -> bool {
        self != Direction::Receive
    }
    pub fn receives(self) -> bool {
        self != Direction::Send
    }
    pub fn name(self) -> &'static str {
        match self {
            Direction::Duplex => "two-way",
            Direction::Send => "send only",
            Direction::Receive => "receive only",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClockMode {
    /// Resample to follow the sender's clock (works with any soundcard).
    Recover,
    /// Both ends share an external reference (GPS word clock): pass audio through untouched.
    Locked,
}

#[derive(Clone, Debug)]
pub struct LinkConfig {
    pub direction: Direction,
    pub bind: SocketAddr,
    /// Addresses to stream to / register with. Empty = wait to be contacted.
    pub peers: Vec<SocketAddr>,
    /// Local addresses to bind one socket each (one per network path). Empty = just `bind`.
    pub vias: Vec<IpAddr>,
    pub key: Option<String>,
    pub codec: CodecKind,
    pub bitrate: u32,
    pub frame_ms: f32,
    pub channels: usize,
    pub jitter_ms: f32,
    pub redundancy: usize,
    pub clock: ClockMode,
    pub input: Option<String>,
    pub output: Option<String>,
    pub buffer: Option<u32>,
    /// Shell command run on link/silence state changes (env: AIRLINK_EVENT, AIRLINK_DETAIL).
    pub alarm_cmd: Option<String>,
    /// JSON status written once a second (for monitoring, or for a pips generator to read the delay).
    pub status_file: Option<PathBuf>,
    pub silence_secs: f32,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            direction: Direction::Duplex,
            bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
            peers: Vec::new(),
            vias: Vec::new(),
            key: None,
            codec: CodecKind::Opus,
            bitrate: 256,
            frame_ms: 5.0,
            channels: 2,
            jitter_ms: 20.0,
            redundancy: 1,
            clock: ClockMode::Recover,
            input: None,
            output: None,
            buffer: None,
            alarm_cmd: None,
            status_file: None,
            silence_secs: 10.0,
        }
    }
}

impl LinkConfig {
    /// Low-latency STL settings (direction is chosen separately for each end).
    pub fn apply_stl_profile(&mut self) {
        self.codec = CodecKind::Opus;
        self.bitrate = 256;
        self.frame_ms = 5.0;
        self.channels = 2;
        self.jitter_ms = 20.0;
        self.redundancy = 1;
    }

    pub fn frame(&self) -> usize {
        (self.frame_ms * SR as f32 / 1000.0).round() as usize
    }

    pub fn validate(&self) -> Res<()> {
        if !FRAME_SIZES_MS.contains(&self.frame_ms) {
            return Err("frame size must be 2.5, 5, 10 or 20 ms".into());
        }
        if !(1..=2).contains(&self.channels) {
            return Err("channels must be 1 or 2".into());
        }
        if !(6..=510).contains(&self.bitrate) {
            return Err("bitrate must be 6-510 kb/s".into());
        }
        if self.redundancy > 3 {
            return Err("redundancy must be 0-3".into());
        }
        if !(0.0..=1000.0).contains(&self.jitter_ms) {
            return Err("jitter buffer must be 0-1000 ms".into());
        }
        if self.vias.len() > 4 {
            return Err("at most 4 network paths".into());
        }
        Ok(())
    }

    /// Payload rate of one copy of the stream, kb/s.
    pub fn kbps(&self) -> f32 {
        match self.codec {
            CodecKind::Opus => self.bitrate as f32,
            CodecKind::Pcm24 => (SR as usize * self.channels * 24) as f32 / 1000.0,
        }
    }

    pub fn packet_bytes(&self) -> usize {
        let payload = match self.codec {
            CodecKind::Pcm24 => self.frame() * self.channels * 3,
            CodecKind::Opus => (self.bitrate as usize * 1000 / 8) * self.frame() / SR as usize,
        };
        proto::AUDIO_HEADER_LEN + (self.redundancy + 1) * (2 + payload)
    }

    /// Bits per second on the wire per path, including IPv4/UDP headers.
    pub fn wire_kbps(&self) -> f32 {
        let pps = 1000.0 / self.frame_ms;
        (self.packet_bytes() + 28) as f32 * 8.0 * pps / 1000.0
    }
}

/// Resolve "host", "host:port", "1.2.3.4" or "[::1]:5004".
pub fn resolve(s: &str) -> Res<SocketAddr> {
    let s = s.trim();
    if s.is_empty() {
        return Err("enter the address of the other end".into());
    }
    if let Ok(mut it) = s.to_socket_addrs() {
        if let Some(a) = it.next() {
            return Ok(a);
        }
    }
    format!("{s}:{DEFAULT_PORT}")
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve '{s}': {e}"))?
        .next()
        .ok_or_else(|| format!("cannot resolve '{s}'").into())
}

pub struct LinkInfo {
    pub direction: Direction,
    pub send: Option<String>,
    pub input: Option<String>,
    pub output: Option<String>,
    /// Static part of the latency (everything but the network).
    pub base_latency_ms: f32,
    pub latency_detail: String,
    pub locals: Vec<SocketAddr>,
    pub warning: Option<String>,
}

#[derive(Clone, Copy)]
struct Learned {
    addr: SocketAddr,
    sock: usize,
    last_us: u64,
}

/// Where audio and reports go: configured peers (sent on every path) plus peers that
/// contacted us (answered on the path they came in on).
#[derive(Default)]
struct PeerTable {
    fixed: Vec<SocketAddr>,
    learned: Vec<Learned>,
}

impl PeerTable {
    fn learn(&mut self, addr: SocketAddr, sock: usize, now: u64) {
        if let Some(l) = self.learned.iter_mut().find(|l| l.addr == addr && l.sock == sock) {
            l.last_us = now;
        } else {
            self.learned.push(Learned { addr, sock, last_us: now });
        }
    }

    fn targets(&mut self, now: u64, nsock: usize, out: &mut Vec<(SocketAddr, usize)>) {
        out.clear();
        self.learned.retain(|l| now.saturating_sub(l.last_us) < PEER_TIMEOUT_US);
        for &a in &self.fixed {
            for s in 0..nsock {
                out.push((a, s));
            }
        }
        for l in &self.learned {
            if !self.fixed.contains(&l.addr) {
                out.push((l.addr, l.sock));
            }
        }
    }

    fn list(&self) -> Vec<SocketAddr> {
        let mut v = self.fixed.clone();
        for l in &self.learned {
            if !v.contains(&l.addr) {
                v.push(l.addr);
            }
        }
        v
    }
}

/// A running link. Dropping it stops everything.
pub struct Link {
    in_stream: Option<cpal::Stream>,
    out_stream: Option<cpal::Stream>,
    threads: Vec<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    start: Instant,
    pub stats: Arc<Stats>,
    peers: Arc<Mutex<PeerTable>>,
    pub events: Arc<Mutex<VecDeque<String>>>,
    pub info: LinkInfo,
}

fn now_us(start: Instant) -> u64 {
    start.elapsed().as_micros() as u64
}

impl Link {
    pub fn peers(&self) -> Vec<SocketAddr> {
        self.peers.lock().unwrap().list()
    }

    fn now(&self) -> u64 {
        now_us(self.start)
    }

    /// Is audio (or, for a sender, receiver reports) currently arriving?
    pub fn connected(&self) -> bool {
        link_up(&self.stats, self.info.direction, self.now())
    }

    /// Best estimate of total one-way delay in ms, if known.
    pub fn delay_ms(&self) -> Option<f32> {
        let d = self.stats.delay_us.load(Relaxed);
        (d > 0).then(|| d as f32 / 1000.0)
    }

    pub fn start(cfg: &LinkConfig) -> Res<Link> {
        cfg.validate()?;
        let dir = cfg.direction;
        let frame = cfg.frame();
        let ch = cfg.channels;
        let redundancy = cfg.redundancy;
        let params = StreamParams { codec: cfg.codec, channels: ch, frame };
        let tok = proto::token(cfg.key.as_deref());
        let start = Instant::now();

        let warning = (dir.sends() && cfg.packet_bytes() > MAX_UDP_PAYLOAD).then(|| {
            format!(
                "Packets are {} bytes and will be IP-fragmented. Use a smaller frame or less redundancy.",
                cfg.packet_bytes()
            )
        });

        // Sockets: one per network path.
        let bind_addrs: Vec<SocketAddr> = if cfg.vias.is_empty() {
            vec![cfg.bind]
        } else {
            cfg.vias.iter().map(|ip| SocketAddr::new(*ip, cfg.bind.port())).collect()
        };
        let mut socks = Vec::new();
        for a in &bind_addrs {
            // A previous link may still be releasing the port for a moment.
            let mut s = UdpSocket::bind(a);
            for _ in 0..10 {
                if s.is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
                s = UdpSocket::bind(a);
            }
            let s = s.map_err(|e| format!("cannot listen on {a}: {e}"))?;
            s.set_read_timeout(Some(Duration::from_millis(100)))?;
            socks.push(Arc::new(s));
        }
        let locals: Vec<SocketAddr> = socks.iter().filter_map(|s| s.local_addr().ok()).collect();
        let nsock = socks.len();

        let stats = Arc::new(Stats::with_paths(nsock));
        let stop = Arc::new(AtomicBool::new(false));
        let jitter = Arc::new(Mutex::new(Jitter::new(cfg.jitter_ms, stats.clone())));
        let peers = Arc::new(Mutex::new(PeerTable { fixed: cfg.peers.clone(), learned: Vec::new() }));
        let events = Arc::new(Mutex::new(VecDeque::new()));

        // Audio devices.
        let host = cpal::default_host();
        let buffer = cfg.buffer.unwrap_or(frame as u32);
        let mut threads = Vec::new();
        let (mut in_stream, mut out_stream) = (None, None);
        let (mut input_desc, mut output_desc) = (None, None);
        let (mut in_buf_ms, mut out_buf_ms) = (0.0, 0.0);
        let mut rx_frames = None;

        if dir.sends() {
            let (tx, rx) = mpsc::sync_channel::<Vec<f32>>(64);
            let dev = audio::find_device(&host, cfg.input.as_deref(), true)?;
            let (s, c, f) = audio::start_input(&dev, ch, frame, buffer, tx, stats.clone())?;
            in_buf_ms = audio::buffer_ms(&c).unwrap_or(0.0);
            input_desc = Some(audio::describe(&dev, &c, f));
            in_stream = Some(s);
            rx_frames = Some(rx);
        }
        if dir.receives() {
            let dev = audio::find_device(&host, cfg.output.as_deref(), false)?;
            let locked = cfg.clock == ClockMode::Locked;
            let (s, c, f) =
                audio::start_output(&dev, buffer, jitter.clone(), stats.clone(), locked)?;
            out_buf_ms = audio::buffer_ms(&c).unwrap_or(0.0);
            output_desc = Some(audio::describe(&dev, &c, f));
            out_stream = Some(s);
        }

        // Sender-side latency, told to the receiver in every echo.
        let sender_lat_us = if dir.sends() {
            ((in_buf_ms + cfg.frame_ms + cfg.codec.lookahead_ms()) * 1000.0) as u32
        } else {
            0
        };

        // Encode + send.
        if let Some(rx) = rx_frames {
            let socks = socks.clone();
            let peers = peers.clone();
            let stop = stop.clone();
            let mut enc = Enc::new(cfg.codec, ch, cfg.bitrate)?;
            threads.push(std::thread::Builder::new().name("airlink-tx".into()).spawn(move || {
                let mut hist: VecDeque<Vec<u8>> = VecDeque::with_capacity(redundancy + 1);
                let mut payload = Vec::with_capacity(4096);
                let mut pkt = Vec::with_capacity(8192);
                let mut targets = Vec::new();
                let mut seq: u64 = 0;
                while !stop.load(Relaxed) {
                    let frame = match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(f) => f,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if enc.encode(&frame, &mut payload).is_err() {
                        continue;
                    }
                    hist.push_front(payload.clone());
                    hist.truncate(redundancy + 1);
                    proto::build_audio(&mut pkt, tok, params, seq, &hist);
                    peers.lock().unwrap().targets(now_us(start), nsock, &mut targets);
                    for &(addr, s) in &targets {
                        let _ = socks[s].send_to(&pkt, addr);
                    }
                    seq += 1;
                }
            })?);
        }

        // One receive thread per path.
        let net = Arc::new(NetCtx {
            dir,
            tok,
            sender_lat_us,
            peers: peers.clone(),
            jitter: jitter.clone(),
            stats: stats.clone(),
        });
        for (i, sock) in socks.iter().enumerate() {
            let sock = sock.clone();
            let net = net.clone();
            let stop = stop.clone();
            threads.push(std::thread::Builder::new().name(format!("airlink-rx{i}")).spawn(
                move || {
                    let mut buf = vec![0u8; 65536];
                    let mut reply = Vec::with_capacity(64);
                    while !stop.load(Relaxed) {
                        let (n, src) = match sock.recv_from(&mut buf) {
                            Ok(r) => r,
                            Err(_) => continue, // timeout, or ICMP unreachable on Windows
                        };
                        if net.handle(&buf[..n], src, i, now_us(start), &mut reply) {
                            let _ = sock.send_to(&reply, src);
                        }
                    }
                },
            )?);
        }

        // Reports (receiving side): register with the sender, measure RTT, send health.
        if dir.receives() {
            let socks = socks.clone();
            let peers = peers.clone();
            let stats = stats.clone();
            let stop = stop.clone();
            let locked = cfg.clock == ClockMode::Locked;
            threads.push(std::thread::Builder::new().name("airlink-report".into()).spawn(
                move || {
                    let mut pkt = Vec::with_capacity(64);
                    let mut targets = Vec::new();
                    while !stop.load(Relaxed) {
                        let now = now_us(start);
                        let silent = f32::from_bits(stats.out_mon.load(Relaxed)) < SILENCE_LEVEL;
                        let r = Report {
                            t_us: now,
                            concealed: stats.concealed.load(Relaxed),
                            late: stats.late.load(Relaxed),
                            depth_us: stats.depth_us.load(Relaxed) as u32,
                            delay_us: stats.delay_us.load(Relaxed) as u32,
                            drift_ppb: stats.drift_ppb.load(Relaxed) as i32,
                            flags: (locked as u8) | ((silent as u8) << 1),
                        };
                        proto::build_report(&mut pkt, tok, &r);
                        peers.lock().unwrap().targets(now, nsock, &mut targets);
                        for &(addr, s) in &targets {
                            let _ = socks[s].send_to(&pkt, addr);
                        }
                        std::thread::sleep(REPORT_EVERY);
                    }
                },
            )?);
        }

        // Monitor: delay estimate, alarms, status file.
        {
            let stats = stats.clone();
            let stop = stop.clone();
            let peers = peers.clone();
            let events = events.clone();
            let alarm_cmd = cfg.alarm_cmd.clone();
            let status_file = cfg.status_file.clone();
            let silence_us = (cfg.silence_secs.max(1.0) * 1e6) as u64;
            let out_lat_us = ((out_buf_ms * 1000.0) as u64) + RESAMPLER_US;
            threads.push(std::thread::Builder::new().name("airlink-monitor".into()).spawn(
                move || {
                    let mut mon = Monitor::new(dir, silence_us);
                    let mut last_status = Instant::now() - Duration::from_secs(2);
                    while !stop.load(Relaxed) {
                        std::thread::sleep(REPORT_EVERY);
                        let now = now_us(start);
                        if dir.receives() {
                            let rtt = stats.rtt_us.load(Relaxed);
                            let d = stats.sender_lat_us.load(Relaxed)
                                + rtt / 2
                                + stats.target_us.load(Relaxed)
                                + out_lat_us;
                            if stats.rx_packets.load(Relaxed) > 0 {
                                stats.delay_us.store(d, Relaxed);
                            }
                        }
                        for (event, detail) in mon.tick(&stats, now) {
                            let line = format!("{} {event}: {detail}", clock_hms());
                            eprintln!("\n{line}");
                            {
                                let mut ev = events.lock().unwrap();
                                ev.push_front(line);
                                ev.truncate(20);
                            }
                            if let Some(cmd) = &alarm_cmd {
                                run_alarm(cmd, event, &detail);
                            }
                        }
                        if let Some(path) = &status_file {
                            if last_status.elapsed() >= Duration::from_secs(1) {
                                last_status = Instant::now();
                                let peers = peers.lock().unwrap().list();
                                let _ = write_status(path, dir, &stats, &mon, &peers);
                            }
                        }
                    }
                },
            )?);
        }

        let base_latency_ms = if dir.sends() { cfg.frame_ms + cfg.codec.lookahead_ms() } else { 0.0 }
            + in_buf_ms
            + if dir.receives() { cfg.jitter_ms + out_buf_ms + RESAMPLER_US as f32 / 1000.0 } else { 0.0 };
        let latency_detail = match dir {
            Direction::Send => format!(
                "this end: input {:.1} + frame {} + codec {} ms; the receiver adds network + its buffer",
                in_buf_ms,
                cfg.frame_ms,
                cfg.codec.lookahead_ms()
            ),
            Direction::Receive => format!(
                "this end: jitter {} + resampler 0.5 + output {:.1} ms; plus network + sender",
                cfg.jitter_ms, out_buf_ms
            ),
            Direction::Duplex => format!(
                "frame {} + codec {} + jitter {} + soundcards {:.1} ms",
                cfg.frame_ms,
                cfg.codec.lookahead_ms(),
                cfg.jitter_ms,
                in_buf_ms + out_buf_ms
            ),
        };
        let info = LinkInfo {
            direction: dir,
            send: dir.sends().then(|| {
                format!(
                    "{} {:.0} kb/s {}, {} ms frames, redundancy {} (~{:.0} kb/s per path)",
                    cfg.codec.name(),
                    cfg.kbps(),
                    if ch == 2 { "stereo" } else { "mono" },
                    cfg.frame_ms,
                    redundancy,
                    cfg.wire_kbps()
                )
            }),
            input: input_desc,
            output: output_desc,
            base_latency_ms,
            latency_detail,
            locals,
            warning,
        };

        Ok(Link { in_stream, out_stream, threads, stop, start, stats, peers, events, info })
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        self.in_stream.take();
        self.out_stream.take();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Everything a receive thread needs to act on one incoming packet.
struct NetCtx {
    dir: Direction,
    tok: u32,
    sender_lat_us: u32,
    peers: Arc<Mutex<PeerTable>>,
    jitter: Arc<Mutex<Jitter>>,
    stats: Arc<Stats>,
}

impl NetCtx {
    /// Handle one datagram that arrived on network path `path` from `src` at `now` (µs).
    /// Returns true if `reply` holds a packet to send straight back to `src`.
    fn handle(&self, buf: &[u8], src: SocketAddr, path: usize, now: u64, reply: &mut Vec<u8>) -> bool {
        let Some((t, pkt)) = proto::parse(buf) else { return false };
        if t != self.tok {
            return false;
        }
        let stats = &self.stats;
        match pkt {
            Packet::Audio { p, seq, blocks } if self.dir.receives() => {
                {
                    let mut pt = self.peers.lock().unwrap();
                    if pt.fixed.is_empty() {
                        pt.learn(src, path, now);
                    }
                }
                stats.rx_packets.fetch_add(1, Relaxed);
                stats.path_rx[path].fetch_add(1, Relaxed);
                stats.last_audio_us.store(now, Relaxed);
                let mut j = self.jitter.lock().unwrap();
                for (b, data) in blocks.iter().enumerate() {
                    if (b as u64) <= seq {
                        j.insert(p, seq - b as u64, data, b == 0);
                    }
                }
                false
            }
            Packet::Report(r) if self.dir.sends() => {
                {
                    let mut pt = self.peers.lock().unwrap();
                    if !pt.fixed.contains(&src) {
                        pt.learn(src, path, now);
                    }
                }
                stats.last_report_us.store(now, Relaxed);
                if self.dir == Direction::Send {
                    stats.delay_us.store(r.delay_us as u64, Relaxed);
                }
                *stats.remote.lock().unwrap() = Some(r);
                proto::build_echo(reply, self.tok, r.t_us, self.sender_lat_us);
                true
            }
            Packet::Echo { t_us, sender_lat_us } if self.dir.receives() => {
                let rtt = now.saturating_sub(t_us);
                let old = stats.rtt_us.load(Relaxed);
                let smooth = if old == 0 { rtt } else { (old * 7 + rtt) / 8 };
                stats.rtt_us.store(smooth, Relaxed);
                stats.sender_lat_us.store(sender_lat_us as u64, Relaxed);
                false
            }
            _ => false,
        }
    }
}

fn link_up(stats: &Stats, dir: Direction, now: u64) -> bool {
    if dir.receives() {
        stats.rx_packets.load(Relaxed) > 0
            && now.saturating_sub(stats.last_audio_us.load(Relaxed)) < 1_000_000
    } else {
        stats.last_report_us.load(Relaxed) > 0
            && now.saturating_sub(stats.last_report_us.load(Relaxed)) < 2_000_000
    }
}

/// Link-up/down and silence state machine.
struct Monitor {
    dir: Direction,
    silence_us: u64,
    up: bool,
    ever_up: bool,
    silent: bool,
    last_sound_us: u64,
}

impl Monitor {
    fn new(dir: Direction, silence_us: u64) -> Self {
        Self { dir, silence_us, up: false, ever_up: false, silent: false, last_sound_us: 0 }
    }

    fn tick(&mut self, stats: &Stats, now: u64) -> Vec<(&'static str, String)> {
        let mut ev = Vec::new();
        let up = link_up(stats, self.dir, now);
        if up != self.up {
            self.up = up;
            if up {
                self.ever_up = true;
                ev.push(("link_up", "audio is arriving".to_string()));
            } else if self.ever_up {
                ev.push(("link_down", "nothing received for over a second".to_string()));
            }
        }
        // Silence on what we play out (receiver) or what we send (sender-only).
        let mon = if self.dir.receives() { &stats.out_mon } else { &stats.in_mon };
        let peak = Stats::take_peak(mon);
        if peak >= SILENCE_LEVEL {
            self.last_sound_us = now;
        }
        let relevant = if self.dir.receives() { self.up } else { true };
        let silent = relevant && now.saturating_sub(self.last_sound_us) > self.silence_us;
        if silent != self.silent {
            self.silent = silent;
            if silent {
                ev.push((
                    "silence",
                    format!("below -50 dBFS for {} s", self.silence_us / 1_000_000),
                ));
            } else {
                ev.push(("audio_ok", "audio has returned".to_string()));
            }
        }
        ev
    }
}

fn clock_hms() -> String {
    let s = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("{:02}:{:02}:{:02}Z", (s / 3600) % 24, (s / 60) % 60, s % 60)
}

fn run_alarm(cmd: &str, event: &str, detail: &str) {
    #[cfg(windows)]
    let mut c = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", cmd]);
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    c.env("AIRLINK_EVENT", event).env("AIRLINK_DETAIL", detail);
    match c.spawn() {
        // Reap it in the background so it doesn't linger as a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("\nalarm command failed: {e}"),
    }
}

fn write_status(
    path: &PathBuf,
    dir: Direction,
    s: &Stats,
    mon: &Monitor,
    peers: &[SocketAddr],
) -> std::io::Result<()> {
    let ms = |us: u64| us as f64 / 1000.0;
    let remote = s.remote.lock().unwrap().map(|r| {
        format!(
            "{{\"delay_ms\":{:.2},\"buffer_ms\":{:.2},\"concealed\":{},\"late\":{},\"drift_ppm\":{:.3},\"locked\":{},\"silent\":{}}}",
            ms(r.delay_us as u64),
            ms(r.depth_us as u64),
            r.concealed,
            r.late,
            r.drift_ppb as f64 / 1000.0,
            r.flags & 1 != 0,
            r.flags & 2 != 0
        )
    });
    let paths: Vec<String> = s.path_rx.iter().map(|p| p.load(Relaxed).to_string()).collect();
    let peers: Vec<String> = peers.iter().map(|p| format!("\"{p}\"")).collect();
    let unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let json = format!(
        "{{\"time\":{unix},\"direction\":\"{}\",\"link_up\":{},\"silent\":{},\"delay_ms\":{:.2},\"rtt_ms\":{:.2},\"buffer_ms\":{:.2},\"drift_ppm\":{:.3},\"rx_packets\":{},\"concealed\":{},\"late\":{},\"underruns\":{},\"path_rx\":[{}],\"peers\":[{}],\"remote\":{}}}\n",
        dir.name(),
        mon.up,
        mon.silent,
        ms(s.delay_us.load(Relaxed)),
        ms(s.rtt_us.load(Relaxed)),
        ms(s.depth_us.load(Relaxed)),
        s.drift_ppb.load(Relaxed) as f64 / 1000.0,
        s.rx_packets.load(Relaxed),
        s.concealed.load(Relaxed),
        s.late.load(Relaxed),
        s.underruns.load(Relaxed),
        paths.join(","),
        peers.join(","),
        remote.unwrap_or_else(|| "null".into())
    );
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_table_fixed_on_all_paths_learned_on_their_path() {
        let a: SocketAddr = "192.0.2.1:5004".parse().unwrap();
        let b: SocketAddr = "198.51.100.7:40000".parse().unwrap();
        let mut pt = PeerTable { fixed: vec![a], learned: Vec::new() };
        pt.learn(b, 1, 0);
        let mut t = Vec::new();
        pt.targets(1_000, 2, &mut t);
        assert_eq!(t, vec![(a, 0), (a, 1), (b, 1)]);
        pt.targets(PEER_TIMEOUT_US + 1, 2, &mut t);
        assert_eq!(t, vec![(a, 0), (a, 1)]); // learned peer expired
    }

    #[test]
    fn wire_rate_matches_hand_calculation() {
        let c = LinkConfig::default(); // Opus 256k stereo 5 ms, redundancy 1
        // payload 160 B; packet 22 + 2*(2+160) = 346; +28 IP/UDP = 374 B * 200/s
        assert!((c.wire_kbps() - 598.4).abs() < 0.5, "{}", c.wire_kbps());
    }

    #[test]
    fn report_echo_exchange_learns_peer_and_measures_rtt() {
        let studio: SocketAddr = "192.0.2.10:5004".parse().unwrap();
        let tx_site: SocketAddr = "198.51.100.20:40001".parse().unwrap();
        let tok = proto::token(Some("s3cret"));
        let mk = |dir, fixed: Vec<SocketAddr>| {
            let stats = Arc::new(Stats::with_paths(2));
            NetCtx {
                dir,
                tok,
                sender_lat_us: 8_000,
                peers: Arc::new(Mutex::new(PeerTable { fixed, learned: Vec::new() })),
                jitter: Arc::new(Mutex::new(Jitter::new(20.0, stats.clone()))),
                stats,
            }
        };
        let sender = mk(Direction::Send, vec![]); // studio: waits to be contacted
        let receiver = mk(Direction::Receive, vec![studio]); // transmitter: dials the studio

        // Transmitter reports at t=1000 µs; studio learns it on path 1 and echoes.
        let mut pkt = Vec::new();
        let r = Report { t_us: 1_000, delay_us: 37_000, ..Default::default() };
        proto::build_report(&mut pkt, tok, &r);
        let mut reply = Vec::new();
        assert!(sender.handle(&pkt, tx_site, 1, 50, &mut reply));
        let mut targets = Vec::new();
        sender.peers.lock().unwrap().targets(60, 2, &mut targets);
        assert_eq!(targets, vec![(tx_site, 1)]);
        assert_eq!(sender.stats.delay_us.load(Relaxed), 37_000);

        // Echo arrives back at t=31000 µs: RTT 30 ms; sender latency passed through.
        assert!(!receiver.handle(&reply, studio, 0, 31_000, &mut Vec::new()));
        assert_eq!(receiver.stats.rtt_us.load(Relaxed), 30_000);
        assert_eq!(receiver.stats.sender_lat_us.load(Relaxed), 8_000);

        // Audio from the studio lands in the receiver's jitter buffer and counts per path.
        let p = StreamParams { codec: CodecKind::Pcm24, channels: 2, frame: 240 };
        let mut hist = VecDeque::new();
        hist.push_back(vec![0u8; 1440]);
        proto::build_audio(&mut pkt, tok, p, 7, &hist);
        receiver.handle(&pkt, studio, 1, 40_000, &mut reply);
        assert_eq!(receiver.stats.path_rx[1].load(Relaxed), 1);
        assert_eq!(receiver.stats.last_audio_us.load(Relaxed), 40_000);
    }

    #[test]
    fn wrong_key_is_ignored() {
        let stats = Arc::new(Stats::with_paths(1));
        let ctx = NetCtx {
            dir: Direction::Send,
            tok: proto::token(Some("right")),
            sender_lat_us: 0,
            peers: Arc::new(Mutex::new(PeerTable::default())),
            jitter: Arc::new(Mutex::new(Jitter::new(20.0, stats.clone()))),
            stats,
        };
        let mut pkt = Vec::new();
        proto::build_report(&mut pkt, proto::token(Some("wrong")), &Report::default());
        let src: SocketAddr = "203.0.113.5:9999".parse().unwrap();
        assert!(!ctx.handle(&pkt, src, 0, 0, &mut Vec::new()));
        assert!(ctx.peers.lock().unwrap().list().is_empty(), "stranger must not become a peer");
    }

    #[test]
    fn monitor_reports_link_and_silence_transitions() {
        let s = Stats::with_paths(1);
        let mut m = Monitor::new(Direction::Receive, 2_000_000);
        assert!(m.tick(&s, 0).is_empty());
        s.rx_packets.store(10, Relaxed);
        s.last_audio_us.store(100_000, Relaxed);
        s.bump_out(0.5);
        let ev = m.tick(&s, 200_000);
        assert_eq!(ev.iter().map(|e| e.0).collect::<Vec<_>>(), vec!["link_up"]);
        s.last_audio_us.store(2_200_000, Relaxed);
        let ev = m.tick(&s, 2_400_000); // up, but silent > 2 s
        assert_eq!(ev.iter().map(|e| e.0).collect::<Vec<_>>(), vec!["silence"]);
        let ev = m.tick(&s, 4_000_000); // nothing for 1.8 s
        assert_eq!(ev.iter().map(|e| e.0).collect::<Vec<_>>(), vec!["link_down", "audio_ok"]);
    }
}
