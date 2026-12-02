//! De-plosive (design/dsp/depop.md): pops (a p or b blowing into the mic) as events, everything under `split` Hz cut
//! by `cut_db` over each. After the music repo's vocaledit.depop_sung (2026-11-28, on a sung demo's 15 pops), made to
//! run live:
//!
//!   detector  the band under 150 Hz against the voice band (300 Hz-3 kHz), both as power envelopes (attack 1 ms,
//!             release 15 ms); a pop starts where the lows stand `on_db` over the voice and are loud (within 24 dB
//!             of the voice's loud level), or come within 12 dB of the loud level standing 3 dB over the voice (a
//!             strongly aspirated p fills the voice band too); it lasts until they are back to 0 dB, at most 150 ms
//!   split     a linear-phase FIR low pass (`fir_ms` long, delay half that): the rest is the input delayed by as much
//!             minus it, exactly, so where nothing is cut the output is the input, only later
//!   cut       from `pre_ms` before the pop to 12 ms after, 2 ms raised-cosine edges
//!
//! The detector hears the mic itself (`detect`), the cut acts on what the stage is given (`x`), which may lag the mic
//! (`lag` samples: denoise before it): the pop is then known that much early and the cut can start `pre_ms` before
//! it. Offline the cut started 3 ms early with zero-phase filters; live with one-way filters the detector is later,
//! and starting 8 ms early (within the lag plus the FIR's delay) gave the offline result (depop_live.py, 15 pops:
//! 90-125 Hz +5.0 dB over the vowel after against +5.3 offline and +29.4 untouched).
//!
//! The voice's loud level, which offline is the whole take's 95th percentile of 10 ms frames, follows the loud
//! frames here: up at once, down 0.5 dB a second, frames inside a pop left out.
use crate::svf::{Coefs, Kind, Svf};
use crate::Stage;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DepopParams {
    pub cut_db: f64,
    pub split_hz: f64,
    pub on_db: f64,
    pub pre_ms: f64,
    pub fir_ms: f64,
}

impl Default for DepopParams {
    fn default() -> Self {
        DepopParams { cut_db: 30.0, split_hz: 300.0, on_db: 9.0, pre_ms: 8.0, fir_ms: 10.0 }
    }
}

const DETECT_HZ: f64 = 150.0;
const ATT_MS: f64 = 1.0;
const REL_MS: f64 = 15.0;
const OFF_DB: f64 = 0.0;
const FLOOR_DB: f64 = -24.0;
const NEAR_LOUD_DB: f64 = 12.0;
const NEAR_OVER_DB: f64 = 3.0;
const POST_MS: f64 = 12.0;
const RAMP_MS: f64 = 2.0;
const MAX_MS: f64 = 150.0;
const FRAME_MS: f64 = 10.0;
/// how fast the loud level comes down, dB a second
const LOUD_FALL: f64 = 0.5;
const EVENTS: usize = 8;

fn alpha(ms: f64, fs: f64) -> f64 {
    (-1.0 / (ms * 1e-3 * fs)).exp()
}

#[derive(Clone, Debug)]
pub struct Depop {
    p: DepopParams,
    fs: f64,
    // the detector
    lo: [Svf; 2],
    vh: Svf,
    vl: Svf,
    att: f64,
    rel: f64,
    e_lo: f64,
    e_v: f64,
    loud: f64,
    frame: f64,
    frame_n: usize,
    frame_len: usize,
    in_pop: bool,
    pop_len: usize,
    // the split: FIR taps, the input's history (a ring twice as long, so a window is one slice)
    taps: Vec<f64>,
    hist: Vec<f64>,
    pos: usize,
    // the cut's events, in steps (samples processed): (start, end; u64::MAX while the pop goes on)
    events: [(u64, u64); EVENTS],
    step: u64,
    lag: usize,
}

impl Depop {
    pub fn new(p: DepopParams) -> Depop {
        let mut d = Depop {
            p, fs: 48000.0, lo: [Svf::default(), Svf::default()], vh: Svf::default(), vl: Svf::default(), att: 0.0, rel: 0.0,
            e_lo: 0.0, e_v: 0.0, loud: -40.0, frame: 0.0, frame_n: 0, frame_len: 480, in_pop: false, pop_len: 0,
            taps: Vec::new(), hist: Vec::new(), pos: 0, events: [(u64::MAX, u64::MAX); EVENTS], step: 0, lag: 0,
        };
        d.design();
        d
    }

    pub fn set_params(&mut self, p: DepopParams) {
        let refir = p.fir_ms != self.p.fir_ms || p.split_hz != self.p.split_hz;
        self.p = p;
        if refir {
            self.design();
        }
    }

    /// how far behind the mic the signal given to `process_from` is, samples (denoise's latency, or 0)
    pub fn set_lag(&mut self, lag: usize) {
        self.lag = lag;
    }

    fn design(&mut self) {
        let fs = self.fs;
        // Butterworth 4th order low pass at 150 Hz (two sections), the voice band 300 Hz-3 kHz (2nd order each way)
        self.lo[0].set_now(Coefs::design(Kind::LowPass, DETECT_HZ, 0.541_196_1, 0.0, fs));
        self.lo[1].set_now(Coefs::design(Kind::LowPass, DETECT_HZ, 1.306_563, 0.0, fs));
        self.vh.set_now(Coefs::design(Kind::HighPass, 300.0, std::f64::consts::FRAC_1_SQRT_2, 0.0, fs));
        self.vl.set_now(Coefs::design(Kind::LowPass, 3000.0, std::f64::consts::FRAC_1_SQRT_2, 0.0, fs));
        self.att = alpha(ATT_MS, fs);
        self.rel = alpha(REL_MS, fs);
        self.frame_len = (FRAME_MS * 1e-3 * fs) as usize;
        // a windowed-sinc low pass (Hamming, as scipy's firwin), odd length, unity at DC
        let n = ((self.p.fir_ms * 1e-3 * fs) as usize) | 1;
        let m = (n / 2) as f64;
        let fc = self.p.split_hz / fs;
        let mut t: Vec<f64> = (0..n)
            .map(|i| {
                let x = i as f64 - m;
                let s = if x == 0.0 { 2.0 * fc } else { (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x) };
                s * (0.54 - 0.46 * (2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64).cos())
            })
            .collect();
        let sum: f64 = t.iter().sum();
        t.iter_mut().for_each(|v| *v /= sum);
        self.taps = t;
        self.hist = vec![0.0; 2 * n];
        self.pos = 0;
    }

    /// the FIR's delay, samples
    fn delay(&self) -> usize {
        self.taps.len() / 2
    }

    /// The cut's gain (dB, <= 0) at step `t`
    fn gain_at(&self, t: u64) -> f64 {
        let r = (RAMP_MS * 1e-3 * self.fs) as u64;
        let cut = self.p.cut_db;
        let mut g: f64 = 0.0;
        for &(s, e) in &self.events {
            if s == u64::MAX || t < s || t >= e {
                continue;
            }
            let k = if t - s < r {
                0.5 - 0.5 * (std::f64::consts::PI * (t - s) as f64 / r as f64).cos()
            } else if e != u64::MAX && e - t <= r {
                0.5 - 0.5 * (std::f64::consts::PI * (e - t) as f64 / r as f64).cos()
            } else {
                1.0
            };
            g = g.min(-cut * k);
        }
        g
    }

    /// One block: `detect` the mic (None: `x` itself), `x` the signal to cut (the mic `lag` samples ago), in place.
    pub fn process_from(&mut self, detect: Option<&[f32]>, x: &mut [f32]) {
        let n_taps = self.taps.len();
        let d = self.delay() as u64;
        // the pop at the mic now is in the output after the lag and the FIR's delay; the cut may start this early
        let ahead = self.lag as u64 + d;
        let pre = ((self.p.pre_ms * 1e-3 * self.fs) as u64).min(ahead);
        let post = (POST_MS * 1e-3 * self.fs) as u64;
        let max_len = (MAX_MS * 1e-3 * self.fs) as usize;
        let fall = LOUD_FALL * FRAME_MS * 1e-3;
        for (i, s) in x.iter_mut().enumerate() {
            // the detector, on the mic
            let m = match detect {
                Some(dt) => dt[i] as f64,
                None => *s as f64,
            };
            let l0 = self.lo[0].tick(m);
            let lo = self.lo[1].tick(l0);
            let v = self.vl.tick(self.vh.tick(m));
            let follow = |e: f64, p: f64, a: f64, r: f64| if p > e { a * e + (1.0 - a) * p } else { r * e + (1.0 - r) * p };
            self.e_lo = follow(self.e_lo, lo * lo, self.att, self.rel);
            self.e_v = follow(self.e_v, v * v, self.att, self.rel);
            let lo_db = 10.0 * (self.e_lo + 1e-20).log10();
            let over = lo_db - 10.0 * (self.e_v + 1e-20).log10();
            let trig = (over > self.p.on_db && lo_db > self.loud + FLOOR_DB) || (lo_db > self.loud - NEAR_LOUD_DB && over > NEAR_OVER_DB);
            if self.in_pop {
                self.pop_len += 1;
                if over <= OFF_DB || self.pop_len >= max_len {
                    self.in_pop = false;
                    let end = self.step + ahead + post;
                    if let Some(ev) = self.events.iter_mut().find(|ev| ev.0 != u64::MAX && ev.1 == u64::MAX) {
                        ev.1 = end;
                    }
                }
            } else if trig {
                self.in_pop = true;
                self.pop_len = 0;
                let start = self.step + ahead - pre;
                // a free slot (or the oldest)
                let k = self.events.iter().position(|ev| ev.0 == u64::MAX || (ev.1 != u64::MAX && ev.1 <= self.step)).unwrap_or(0);
                self.events[k] = (start, u64::MAX);
            }
            // the loud level, from 10 ms frames of the mic outside pops
            self.frame += m * m;
            self.frame_n += 1;
            if self.frame_n == self.frame_len {
                let f = 10.0 * (self.frame / self.frame_len as f64 + 1e-20).log10();
                if !self.in_pop && f > -70.0 {
                    self.loud = if f > self.loud { f } else { self.loud - fall };
                }
                self.frame = 0.0;
                self.frame_n = 0;
            }
            // the split and the cut, on x
            let xv = *s as f64;
            self.hist[self.pos] = xv;
            self.hist[self.pos + n_taps] = xv;
            // the window: the newest n_taps samples, oldest first
            let w = &self.hist[self.pos + 1..self.pos + 1 + n_taps];
            let low: f64 = w.iter().zip(&self.taps).map(|(a, b)| a * b).sum();
            let mid = w[n_taps / 2];
            self.pos = (self.pos + 1) % n_taps;
            let g = self.gain_at(self.step);
            *s = if g < 0.0 { (mid + low * (crate::m::undb(g) - 1.0)) as f32 } else { mid as f32 };
            // events over are freed
            for ev in self.events.iter_mut() {
                if ev.1 != u64::MAX && ev.1 <= self.step {
                    *ev = (u64::MAX, u64::MAX);
                }
            }
            self.step += 1;
        }
    }
}

impl Stage for Depop {
    fn prepare(&mut self, fs: f64, _max_block: usize) {
        self.fs = fs;
        self.design();
        self.reset();
    }

    /// on its own the stage hears what it cuts (no lag)
    fn process(&mut self, x: &mut [f32]) {
        self.process_from(None, x);
    }

    fn reset(&mut self) {
        for f in self.lo.iter_mut() {
            f.reset();
        }
        self.vh.reset();
        self.vl.reset();
        self.e_lo = 0.0;
        self.e_v = 0.0;
        self.loud = -40.0;
        self.frame = 0.0;
        self.frame_n = 0;
        self.in_pop = false;
        self.hist.iter_mut().for_each(|v| *v = 0.0);
        self.pos = 0;
        self.events = [(u64::MAX, u64::MAX); EVENTS];
        self.step = 0;
    }

    fn latency(&self) -> usize {
        self.delay()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48000.0;

    /// a sung vowel (220 Hz with harmonics up to 3 kHz) with, at 1 s, a pop: a 15 ms burst of 60-120 Hz, 20 dB over
    /// the vowel's lows
    fn take() -> (Vec<f32>, usize) {
        let n = (2.0 * FS) as usize;
        let pop = FS as usize;
        let x = (0..n)
            .map(|i| {
                let t = i as f64 / FS;
                let vowel: f64 = (1..14).map(|k| 0.05 / k as f64 * (2.0 * std::f64::consts::PI * 220.0 * k as f64 * t).sin()).sum();
                let d = i as f64 - pop as f64;
                let burst = if (0.0..720.0).contains(&d) {
                    let e = (std::f64::consts::PI * d / 720.0).sin();
                    0.5 * e * ((2.0 * std::f64::consts::PI * 80.0 * t).sin() + 0.6 * (2.0 * std::f64::consts::PI * 110.0 * t).sin())
                } else {
                    0.0
                };
                (vowel + burst) as f32
            })
            .collect();
        (x, pop)
    }

    fn low_db(x: &[f32]) -> f64 {
        // the level under 150 Hz: a crude two-pole low pass run over it
        let mut f = Svf::default();
        f.set_now(Coefs::design(Kind::LowPass, 150.0, std::f64::consts::FRAC_1_SQRT_2, 0.0, FS));
        let e: f64 = x.iter().map(|&v| f.tick(v as f64).powi(2)).sum::<f64>() / x.len() as f64;
        10.0 * (e + 1e-20).log10()
    }

    #[test]
    fn a_pop_is_cut_and_the_rest_is_the_input_later() {
        let (x, pop) = take();
        let mut d = Depop::new(DepopParams::default());
        d.prepare(FS, 480);
        let lat = d.latency();
        let mut y = x.clone();
        for b in y.chunks_mut(480) {
            d.process(b);
        }
        // aligned back
        let y = &y[lat..];
        let w = |s: &[f32]| low_db(&s[pop..pop + 720]);
        let before = w(&x);
        let after = w(y);
        assert!(before - after > 15.0, "the pop's lows down {:.1} dB only", before - after);
        // well before the pop and well after it: the input, sample for sample
        for i in (2000..pop - 2000).chain(pop + 6000..x.len() - lat) {
            assert!((y[i] - x[i]).abs() < 1e-6, "sample {i}: {} against {}", y[i], x[i]);
        }
    }

    #[test]
    fn block_size_does_not_change_it() {
        let (x, _) = take();
        let run = |b: usize| {
            let mut d = Depop::new(DepopParams::default());
            d.prepare(FS, b);
            let mut y = x.clone();
            for c in y.chunks_mut(b) {
                d.process(c);
            }
            y
        };
        let want = run(1);
        for b in [64, 480, 4096] {
            assert!(run(b) == want, "block {b}");
        }
    }
}
