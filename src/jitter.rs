//! Fixed-latency jitter buffer and the playout side of the link.
//!
//! Network threads insert encoded frames by sequence number (duplicates from a second path or
//! from redundancy are discarded). The audio output callback pulls frames, decodes them, and
//! runs them through the clock-recovery resampler, which holds the buffer at a constant depth.
//! Missing frames are concealed (Opus PLC). Dropping or inserting whole frames remains only as
//! a last-resort backstop if the buffer is pushed far out of range.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::codec::{CodecKind, Dec, SR};
use crate::proto::Report;
use crate::resample::{ClockCtrl, Resampler};

#[derive(Default)]
pub struct Stats {
    // Receive side
    pub rx_packets: AtomicU64,
    pub concealed: AtomicU64,
    pub late: AtomicU64,
    pub underruns: AtomicU64,
    pub drift_adjust: AtomicU64,
    pub depth_us: AtomicU64,
    pub target_us: AtomicU64,
    pub drift_ppb: AtomicI64,
    /// Packets received per network path (socket).
    pub path_rx: Vec<AtomicU64>,
    /// µs since link start of the last audio packet / last report from the far end.
    pub last_audio_us: AtomicU64,
    pub last_report_us: AtomicU64,
    /// Round-trip time measured by report/echo (µs), and the sender-side latency it told us.
    pub rtt_us: AtomicU64,
    pub sender_lat_us: AtomicU64,
    /// Our estimate of the total one-way delay, studio input to this output (µs).
    pub delay_us: AtomicU64,
    /// Latest health report from the receiving end (sender side only).
    pub remote: Mutex<Option<Report>>,
    // Meters: peak since last read. `*_peak` is for the GUI, `*_mon` for silence detection.
    pub in_peak: AtomicU32,
    pub out_peak: AtomicU32,
    pub in_mon: AtomicU32,
    pub out_mon: AtomicU32,
}

impl Stats {
    pub fn with_paths(n: usize) -> Self {
        Self { path_rx: (0..n).map(|_| AtomicU64::new(0)).collect(), ..Default::default() }
    }

    fn bump(a: &AtomicU32, v: f32) {
        if v > f32::from_bits(a.load(Relaxed)) {
            a.store(v.to_bits(), Relaxed);
        }
    }

    pub fn bump_in(&self, v: f32) {
        Self::bump(&self.in_peak, v);
        Self::bump(&self.in_mon, v);
    }

    pub fn bump_out(&self, v: f32) {
        Self::bump(&self.out_peak, v);
        Self::bump(&self.out_mon, v);
    }

    pub fn take_peak(a: &AtomicU32) -> f32 {
        f32::from_bits(a.swap(0, Relaxed))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct StreamParams {
    pub codec: CodecKind,
    pub channels: usize,
    /// Samples per channel per frame.
    pub frame: usize,
}

impl StreamParams {
    pub fn frame_us(&self) -> u64 {
        self.frame as u64 * 1_000_000 / SR as u64
    }
}

pub enum Slot {
    Frame(Vec<u8>),
    Lost,
    Silence,
}

/// Pops the buffer must stay far out of range before the backstop drops a frame.
const BACKSTOP_PATIENCE: usize = 1000;

pub struct Jitter {
    pkts: BTreeMap<u64, Vec<u8>>,
    params: Option<StreamParams>,
    next: Option<u64>,
    target_us: u64,
    target: usize,
    high_run: usize,
    empty_run: usize,
    stats: Arc<Stats>,
}

impl Jitter {
    pub fn new(target_ms: f32, stats: Arc<Stats>) -> Self {
        Self {
            pkts: BTreeMap::new(),
            params: None,
            next: None,
            target_us: (target_ms * 1000.0) as u64,
            target: 1,
            high_run: 0,
            empty_run: 0,
            stats,
        }
    }

    fn reset(&mut self) {
        self.pkts.clear();
        self.next = None;
        self.high_run = 0;
        self.empty_run = 0;
    }

    fn max_frames(&self) -> usize {
        self.target * 4 + 50
    }

    pub fn insert(&mut self, p: StreamParams, seq: u64, data: &[u8], primary: bool) {
        if self.params != Some(p) {
            // New peer or the peer changed codec/format: start clean.
            self.params = Some(p);
            self.reset();
            let fu = p.frame_us();
            self.target = (self.target_us.div_ceil(fu) as usize).max(1);
            self.stats.target_us.store(self.target as u64 * fu, Relaxed);
        }
        if let Some(n) = self.next {
            if seq < n {
                if primary && n - seq > 1000 {
                    self.reset(); // sequence went far backwards: the sender restarted
                } else {
                    if primary {
                        self.stats.late.fetch_add(1, Relaxed);
                    }
                    return; // already played, or a duplicate from redundancy / another path
                }
            }
        }
        self.pkts.entry(seq).or_insert_with(|| data.to_vec());
        while self.pkts.len() > self.max_frames() {
            if let Some((k, _)) = self.pkts.pop_first() {
                if let Some(n) = self.next {
                    if k >= n {
                        self.next = Some(k + 1);
                    }
                }
            }
        }
    }

    fn span(&self, n: u64) -> usize {
        match self.pkts.keys().next_back() {
            Some(&last) if last >= n => (last - n + 1) as usize,
            _ => 0,
        }
    }

    pub fn pop(&mut self) -> (Option<StreamParams>, Slot) {
        let Some(p) = self.params else {
            return (None, Slot::Silence);
        };
        let fu = p.frame_us();

        let mut n = match self.next {
            Some(n) => n,
            None => {
                // Pre-buffering: wait until the target depth is reached.
                if self.pkts.len() >= self.target {
                    *self.pkts.keys().next().unwrap()
                } else {
                    self.stats.depth_us.store(self.pkts.len() as u64 * fu, Relaxed);
                    return (Some(p), Slot::Silence);
                }
            }
        };

        // Jump over a huge gap rather than concealing for seconds.
        if let Some(&first) = self.pkts.keys().next() {
            if first > n + self.max_frames() as u64 {
                n = first;
            }
        }

        // Backstop only: clock recovery normally keeps the span near target.
        let span = self.span(n);
        self.high_run = if span > 2 * self.target + 4 { self.high_run + 1 } else { 0 };
        if self.high_run > BACKSTOP_PATIENCE {
            self.pkts.remove(&n);
            n += 1;
            self.high_run = 0;
            self.stats.drift_adjust.fetch_add(1, Relaxed);
        }

        self.next = Some(n + 1);
        let slot = match self.pkts.remove(&n) {
            Some(d) => {
                self.empty_run = 0;
                Slot::Frame(d)
            }
            None => {
                self.stats.concealed.fetch_add(1, Relaxed);
                if self.pkts.is_empty() {
                    self.empty_run += 1;
                    if self.empty_run == 1 {
                        self.stats.underruns.fetch_add(1, Relaxed);
                    }
                    // Nothing arriving for 200 ms: stop concealing and re-buffer.
                    if self.empty_run as u64 * fu > 200_000 {
                        self.reset();
                    }
                }
                Slot::Lost
            }
        };
        let depth = self.next.map(|n| self.span(n)).unwrap_or(0);
        self.stats.depth_us.store(depth as u64 * fu, Relaxed);
        (Some(p), slot)
    }
}

/// Output frames produced per resampler step (1.33 ms at 48 kHz).
const BLOCK: usize = 64;

/// Lives inside the audio output callback: pulls frames from the jitter buffer, decodes them,
/// recovers the sender's clock, and hands out one stereo sample pair at a time.
pub struct Player {
    jitter: Arc<Mutex<Jitter>>,
    stats: Arc<Stats>,
    dec: Option<(StreamParams, Dec)>,
    rs: Resampler,
    ctrl: ClockCtrl,
    locked: bool,
    playing: bool,
    out: VecDeque<f32>,
    buf: Vec<f32>,
}

impl Player {
    /// `locked`: both ends share an external clock (GPS word clock) — no resampling.
    pub fn new(jitter: Arc<Mutex<Jitter>>, stats: Arc<Stats>, locked: bool) -> Self {
        Self {
            jitter,
            stats,
            dec: None,
            rs: Resampler::new(2),
            ctrl: ClockCtrl::default(),
            locked,
            playing: false,
            out: VecDeque::with_capacity(4096),
            buf: Vec::with_capacity(4096),
        }
    }

    /// Next output sample as (left, right).
    pub fn next(&mut self) -> (f32, f32) {
        let ch = self.rs.channels();
        if self.out.len() < ch {
            self.fill();
        }
        if ch == 1 {
            let s = self.out.pop_front().unwrap_or(0.0);
            (s, s)
        } else {
            let l = self.out.pop_front().unwrap_or(0.0);
            let r = self.out.pop_front().unwrap_or(0.0);
            (l, r)
        }
    }

    fn fill(&mut self) {
        let mut step = if self.locked { 1.0 } else { self.ctrl.step };
        let mut pulls = 0;
        while !self.rs.can_produce(BLOCK, step) {
            if pulls >= 8 {
                // Shouldn't happen; keep the callback fed regardless.
                self.out.extend(std::iter::repeat(0.0).take(BLOCK * self.rs.channels()));
                return;
            }
            self.pull_frame();
            pulls += 1;
            if !self.locked {
                step = self.ctrl.step;
            }
        }
        if self.playing && !self.locked {
            let depth = self.stats.depth_us.load(Relaxed) as f64 * SR as f64 / 1e6;
            let target = self.stats.target_us.load(Relaxed) as f64 * SR as f64 / 1e6;
            let level = depth + self.rs.pending();
            step = self.ctrl.update(level, target, BLOCK as f64 / SR as f64);
            if !self.rs.can_produce(BLOCK, step) {
                step = 1.0_f64.min(step); // never read past the input we have
            }
        }
        self.stats.drift_ppb.store(if self.locked { 0 } else { self.ctrl.ppb() }, Relaxed);
        self.rs.produce(BLOCK, step, &mut self.out);
    }

    /// Pull one frame from the jitter buffer into the resampler.
    fn pull_frame(&mut self) {
        let (params, slot) = match self.jitter.lock() {
            Ok(mut j) => j.pop(),
            Err(_) => (None, Slot::Silence),
        };
        let Some(p) = params else {
            self.playing = false;
            let ch = self.rs.channels();
            self.buf.clear();
            self.buf.resize(240 * ch, 0.0);
            self.rs.push(&self.buf);
            return;
        };
        if self.dec.as_ref().map(|(dp, _)| *dp != p).unwrap_or(true) {
            match Dec::new(p.codec, p.channels) {
                Ok(d) => self.dec = Some((p, d)),
                Err(_) => {
                    self.buf.clear();
                    self.buf.resize(p.frame * self.rs.channels(), 0.0);
                    self.rs.push(&self.buf);
                    return;
                }
            }
            if self.rs.channels() != p.channels {
                self.rs = Resampler::new(p.channels);
                self.out.clear();
            }
            self.ctrl.reset();
        }
        self.buf.clear();
        self.buf.resize(p.frame * p.channels, 0.0);
        let dec = &mut self.dec.as_mut().unwrap().1;
        match slot {
            Slot::Frame(d) => {
                self.playing = true;
                dec.decode(Some(&d), &mut self.buf, p.channels)
            }
            Slot::Lost => dec.decode(None, &mut self.buf, p.channels),
            Slot::Silence => {
                self.playing = false;
                self.buf.fill(0.0)
            }
        }
        self.rs.push(&self.buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> StreamParams {
        StreamParams { codec: CodecKind::Pcm24, channels: 2, frame: 240 }
    }

    #[test]
    fn buffers_then_plays_in_order_and_conceals_gaps() {
        let stats = Arc::new(Stats::default());
        let mut j = Jitter::new(15.0, stats.clone()); // 3 frames of 5 ms
        j.insert(params(), 10, &[1], true);
        assert!(matches!(j.pop().1, Slot::Silence));
        j.insert(params(), 12, &[3], true);
        j.insert(params(), 11, &[2], true);
        assert!(matches!(j.pop().1, Slot::Frame(ref d) if d == &[1]));
        assert!(matches!(j.pop().1, Slot::Frame(ref d) if d == &[2]));
        assert!(matches!(j.pop().1, Slot::Frame(ref d) if d == &[3]));
        j.insert(params(), 15, &[6], true);
        assert!(matches!(j.pop().1, Slot::Lost)); // 13 missing
        j.insert(params(), 13, &[4], true); // too late now
        assert_eq!(stats.late.load(Relaxed), 1);
        assert!(matches!(j.pop().1, Slot::Lost)); // 14
        assert!(matches!(j.pop().1, Slot::Frame(ref d) if d == &[6]));
        assert_eq!(stats.target_us.load(Relaxed), 15_000);
    }

    #[test]
    fn duplicate_from_second_path_is_ignored_and_fills_hole() {
        let stats = Arc::new(Stats::default());
        let mut j = Jitter::new(5.0, stats.clone());
        j.insert(params(), 0, &[0], true);
        j.insert(params(), 0, &[9], true); // path B duplicate: first copy wins
        j.insert(params(), 2, &[2], true);
        j.insert(params(), 1, &[1], false); // redundant copy fills the hole
        assert!(matches!(j.pop().1, Slot::Frame(ref d) if d == &[0]));
        assert!(matches!(j.pop().1, Slot::Frame(ref d) if d == &[1]));
        assert!(matches!(j.pop().1, Slot::Frame(ref d) if d == &[2]));
        j.insert(params(), 2, &[2], true); // late duplicate of an already-played frame
        assert_eq!(stats.late.load(Relaxed), 1);
    }

    /// End-to-end playout: a sender 100 ppm fast feeds the jitter buffer in real time and the
    /// player must hold the buffer at target without backstop drops.
    #[test]
    fn player_recovers_clock_without_drops() {
        let stats = Arc::new(Stats::default());
        let jitter = Arc::new(Mutex::new(Jitter::new(20.0, stats.clone())));
        let mut player = Player::new(jitter.clone(), stats.clone(), false);
        let p = params();
        let frame_samples = 240.0 * (1.0 - 100e-6); // sender frames arrive slightly early
        let mut seq = 0u64;
        let mut next_arrival = 0.0f64; // in output-sample time
        let secs = 240;
        for t in 0..(48_000 * secs) {
            while (t as f64) >= next_arrival {
                let pcm = vec![0u8; 240 * 2 * 3];
                jitter.lock().unwrap().insert(p, seq, &pcm, true);
                seq += 1;
                next_arrival += frame_samples;
            }
            player.next();
        }
        let ppb = stats.drift_ppb.load(Relaxed);
        let depth = stats.depth_us.load(Relaxed);
        assert_eq!(stats.drift_adjust.load(Relaxed), 0, "backstop fired");
        assert!((ppb - 100_000).abs() < 5_000, "drift {ppb} ppb");
        assert!(depth <= 25_000, "depth {depth} us");
        assert_eq!(stats.underruns.load(Relaxed), 0);
    }
}
