//! Clock recovery: a high-quality fractional resampler driven by a control loop on buffer depth.
//!
//! The two ends of a link run from different crystals, so the sender produces audio slightly
//! faster or slower than the receiver plays it. Rather than dropping or inserting whole frames,
//! the receiver resamples by a tiny ratio (typically < ±100 ppm) so the buffer holds a constant
//! depth. That keeps the end-to-end delay fixed, which is what matters for top-of-hour timing.
//!
//! When both ends are locked to the same external clock (GPS word clock), the step is pinned
//! to exactly 1.0 and the resampler passes samples through bit-for-bit.

use std::f64::consts::PI;

/// Taps per output sample (window length). 48 taps = 24 samples (0.5 ms) of delay at 48 kHz.
const TAPS: usize = 48;
const HALF: usize = TAPS / 2;
/// Fractional-delay phases in the coefficient table (linearly interpolated between).
const PHASES: usize = 512;
/// Kaiser window beta: ~ -90 dB sidelobes.
const BETA: f64 = 9.0;

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..50 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < 1e-12 * sum {
            break;
        }
    }
    sum
}

/// Windowed-sinc fractional-delay resampler for interleaved audio.
pub struct Resampler {
    ch: usize,
    /// (PHASES + 1) rows of TAPS coefficients.
    table: Vec<f32>,
    /// Interleaved input history.
    buf: Vec<f32>,
    /// Read position in frames, relative to the start of `buf`.
    pos: f64,
    scratch: Vec<f32>,
}

impl Resampler {
    pub fn new(ch: usize) -> Self {
        let i0b = bessel_i0(BETA);
        let mut table = vec![0f32; (PHASES + 1) * TAPS];
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut table[p * TAPS..(p + 1) * TAPS];
            let mut sum = 0.0;
            let mut vals = [0f64; TAPS];
            for (k, v) in vals.iter_mut().enumerate() {
                // Distance from the output position to input tap k.
                let t = frac + (HALF - 1) as f64 - k as f64;
                let sinc = if t.abs() < 1e-12 { 1.0 } else { (PI * t).sin() / (PI * t) };
                let r = t / HALF as f64;
                let w = if r.abs() >= 1.0 { 0.0 } else { bessel_i0(BETA * (1.0 - r * r).sqrt()) / i0b };
                *v = sinc * w;
                sum += *v;
            }
            for (o, v) in row.iter_mut().zip(vals.iter()) {
                *o = (*v / sum) as f32; // unity DC gain at every phase
            }
        }
        // Phase 0 is an exact unit impulse: guarantees bit-exact passthrough at step 1.0.
        for (k, c) in table[..TAPS].iter_mut().enumerate() {
            *c = if k == HALF - 1 { 1.0 } else { 0.0 };
        }
        Self {
            ch,
            table,
            buf: vec![0.0; (HALF - 1) * ch], // pre-roll so the first output is aligned
            pos: (HALF - 1) as f64,
            scratch: vec![0.0; TAPS],
        }
    }

    pub fn channels(&self) -> usize {
        self.ch
    }

    pub fn push(&mut self, interleaved: &[f32]) {
        self.buf.extend_from_slice(interleaved);
    }

    fn frames(&self) -> usize {
        self.buf.len() / self.ch
    }

    /// Input frames buffered ahead of the read position.
    pub fn pending(&self) -> f64 {
        (self.frames() as f64 - self.pos - HALF as f64).max(0.0)
    }

    /// Can `n` output frames be produced at `step` without more input?
    pub fn can_produce(&self, n: usize, step: f64) -> bool {
        let last = self.pos + step * n as f64;
        (last.floor() as usize) + HALF < self.frames()
    }

    /// Produce `n` output frames, advancing by `step` input frames per output frame
    /// (step > 1 consumes input faster). Caller must check `can_produce` first.
    pub fn produce(&mut self, n: usize, step: f64, out: &mut impl Extend<f32>) {
        let ch = self.ch;
        for _ in 0..n {
            let base = self.pos.floor();
            let frac = self.pos - base;
            let start = base as usize + 1 - HALF; // first input frame under the window
            if frac == 0.0 {
                // Integer position: exact sample, no filtering.
                let i = (base as usize) * ch;
                out.extend(self.buf[i..i + ch].iter().copied());
            } else {
                let ph = frac * PHASES as f64;
                let p0 = ph.floor() as usize;
                let a = (ph - p0 as f64) as f32;
                let r0 = &self.table[p0 * TAPS..(p0 + 1) * TAPS];
                let r1 = &self.table[(p0 + 1) * TAPS..(p0 + 2) * TAPS];
                for k in 0..TAPS {
                    self.scratch[k] = r0[k] + (r1[k] - r0[k]) * a;
                }
                for c in 0..ch {
                    let mut acc = 0f32;
                    for k in 0..TAPS {
                        acc += self.buf[(start + k) * ch + c] * self.scratch[k];
                    }
                    out.extend(std::iter::once(acc));
                }
            }
            self.pos += step;
        }
        // Discard history no longer under the window.
        let keep_from = (self.pos.floor() as usize).saturating_sub(HALF);
        if keep_from > 0 {
            self.buf.drain(..keep_from * ch);
            self.pos -= keep_from as f64;
        }
    }
}

/// PI controller: holds the playout buffer at a target depth by trimming the resample step.
pub struct ClockCtrl {
    filt: f64,
    integ: f64,
    primed: bool,
    pub step: f64,
}

/// Max correction: ±500 ppm covers any sane pair of crystals.
const MAX_PPM: f64 = 500.0;
const KP: f64 = 1.0e-6; // step change per sample of (filtered) error
const KI: f64 = 2.0e-8; // per sample-second of accumulated error

impl Default for ClockCtrl {
    fn default() -> Self {
        Self { filt: 0.0, integ: 0.0, primed: false, step: 1.0 }
    }
}

impl ClockCtrl {
    /// `level` and `target` in samples; `dt` seconds since the last update.
    pub fn update(&mut self, level: f64, target: f64, dt: f64) -> f64 {
        let err = level - target;
        if !self.primed {
            self.filt = err;
            self.primed = true;
        }
        // ~2 s low-pass removes the sawtooth of frames arriving and network jitter.
        let alpha = (dt / 2.0).min(1.0);
        self.filt += (err - self.filt) * alpha;
        let lim = MAX_PPM * 1e-6;
        // Anti-windup: only integrate while not saturated.
        let trial = self.integ + self.filt * dt;
        let p = KP * self.filt;
        if (p + KI * trial).abs() < lim {
            self.integ = trial;
        }
        let adj = (p + KI * self.integ).clamp(-lim, lim);
        self.step = 1.0 + adj; // buffer too full -> consume faster
        self.step
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Current correction in parts per billion (positive = sender's clock is faster).
    pub fn ppb(&self) -> i64 {
        ((self.step - 1.0) * 1e9).round() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, n: usize, ch: usize) -> Vec<f32> {
        let mut v = Vec::with_capacity(n * ch);
        for i in 0..n {
            let s = (2.0 * PI * freq * i as f64 / 48000.0).sin() as f32 * 0.5;
            for _ in 0..ch {
                v.push(s);
            }
        }
        v
    }

    #[test]
    fn passthrough_is_bit_exact_at_unity() {
        let input = sine(1000.0, 4800, 2);
        let mut r = Resampler::new(2);
        let mut out: Vec<f32> = Vec::new();
        for chunk in input.chunks(240 * 2) {
            r.push(chunk);
            while r.can_produce(64, 1.0) {
                r.produce(64, 1.0, &mut out);
            }
        }
        assert!(out.len() > 4000);
        assert_eq!(&out[..], &input[..out.len()]);
    }

    fn snr_db(freq: f64, step: f64) -> f64 {
        let n = 48000;
        let input = sine(freq, n, 1);
        let mut r = Resampler::new(1);
        let mut out: Vec<f32> = Vec::new();
        for chunk in input.chunks(240) {
            r.push(chunk);
            while r.can_produce(32, step) {
                r.produce(32, step, &mut out);
            }
        }
        // Output j corresponds to input position j*step.
        let (mut sig, mut err) = (0.0, 0.0);
        for (j, &y) in out.iter().enumerate().skip(200) {
            let t = j as f64 * step;
            let ideal = (2.0 * PI * freq * t / 48000.0).sin() * 0.5;
            sig += ideal * ideal;
            err += (y as f64 - ideal).powi(2);
        }
        10.0 * (sig / err).log10()
    }

    #[test]
    fn high_quality_at_drift_ratios() {
        for step in [1.0001, 0.9999, 1.0005] {
            let s1 = snr_db(1000.0, step);
            let s15 = snr_db(15000.0, step);
            println!("step {step}: 1 kHz {s1:.1} dB, 15 kHz {s15:.1} dB");
            assert!(s1 > 90.0, "1 kHz SNR {s1}");
            assert!(s15 > 70.0, "15 kHz SNR {s15}");
        }
    }

    #[test]
    fn controller_tracks_drift_and_settles() {
        // Simulate: sender 80 ppm fast; buffer level integrates (in_rate - out_rate*step).
        let mut c = ClockCtrl::default();
        let target = 960.0;
        let mut level = target;
        let dt = 64.0 / 48000.0;
        let mut max_dev: f64 = 0.0;
        for _ in 0..(48000 * 300 / 64) {
            let step = c.update(level, target, dt);
            level += 64.0 * (1.0 + 80e-6) - 64.0 * step;
            max_dev = max_dev.max((level - target).abs());
        }
        assert!((c.ppb() - 80_000).abs() < 2_000, "ppb {}", c.ppb());
        assert!((level - target).abs() < 10.0, "level {level}");
        assert!(max_dev < 96.0, "delay moved {max_dev} samples while settling (> 2 ms)");
    }
}
