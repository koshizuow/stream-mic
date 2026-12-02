//! Compressor and downward expander (design/dsp/dynamics.md, measurements.md).
//!
//! Compressor: Giannoulis, Massberg, Reiss 2012, the design they recommend: feed-forward, level in
//! dB, gain computer first, then a smooth decoupled peak detector on the gain reduction. Matches
//! tools/refcomp.py (and Calf MonoCompressor). Optional sidechain high pass so a 100 Hz voice
//! fundamental does not make the gain follow the waveform.
//!
//! Optical style (comp-styles.md, from an LA-2A model probed 2026-11-11): the gain reduction rises with an attack
//! that gets faster the more it reduces (halves every 5 dB), and falls in two stages, a fast share and a slow one; the longer it has
//! been reducing, the slower the slow stage (a memory that charges in about 10 s). Off unless `rel2_ms` > 0 or
//! `att_auto`, and then the same as before.
//!
//! FET style (comp-styles.md, after the music repo's fx.compressor style 'fet', 2026-11-30, from Moore 2017's 1176
//! measurements): the plain engine with fast times, three additions, each off at 0. The reduction levels off at
//! `cap_db` (soft over 2 dB: a very loud input goes back to 1:1). The release is program-dependent: a slow part
//! charges (300 ms) while the reduction is held and lets go over `prog_rel_ms`; the reduction is the larger of the two,
//! so a short peak recovers fast and a sustained stretch slowly. And it colours while it compresses: a second and a
//! third harmonic (`h3` times the second's level), together `thd10` of the signal at 10 dB of reduction at 4:1,
//! following Moore's curve over the reduction and the ratio, none without reduction.
//!
//! Expander: the detector only says how loud it is; how fast the gain opens and closes is set on
//! the gain itself, in dB per time, with a hold. Plugin expanders close later the louder you spoke
//! (the detector falls from your level to the threshold), measured 170 to 480 ms for "100 ms".
//! Matches tools/refexp.py.

use crate::svf::{Coefs, Kind, Svf};
use crate::Stage;

const LOG_EPS: f64 = 1e-12;

#[inline]
fn db(x: f64) -> f64 {
    20.0 * crate::m::log10(x.abs() + LOG_EPS)
}

#[inline]
fn undb(d: f64) -> f64 {
    crate::m::undb(d)
}

/// One-pole coefficient for time constant `ms` (reaches 1 - 1/e after `ms`).
fn alpha(ms: f64, fs: f64) -> f64 {
    if ms <= 0.0 {
        0.0
    } else {
        (-1.0 / (ms * 1e-3 * fs)).exp()
    }
}

/// Giannoulis eq. 4: output level for input level `x` (dB), threshold `t`, ratio `r`, knee width `w`.
pub fn compress_curve(x: f64, t: f64, r: f64, w: f64) -> f64 {
    let over = 2.0 * (x - t);
    if over < -w {
        x
    } else if over <= w && w > 0.0 {
        x + (1.0 / r - 1.0) * (x - t + w / 2.0).powi(2) / (2.0 * w)
    } else {
        t + (x - t) / r
    }
}

/// Expander gain (dB, <= 0) for level `x`: below `t` the gain falls (r - 1) dB per dB, with a
/// quadratic knee of width `w` centred on `t`, and never below -`range`.
pub fn expand_gain(x: f64, t: f64, r: f64, w: f64, range: f64) -> f64 {
    let d = x - t;
    let g = if 2.0 * d > w {
        0.0
    } else if 2.0 * d >= -w && w > 0.0 {
        -(r - 1.0) * (d - w / 2.0).powi(2) / (2.0 * w)
    } else {
        (r - 1.0) * d
    };
    g.max(-range)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompParams {
    pub thr_db: f64,
    pub ratio: f64,
    pub knee_db: f64,
    pub att_ms: f64,
    pub rel_ms: f64,
    pub makeup_db: f64,
    /// Sidechain high pass corner, 0 = off.
    pub sc_hp_hz: f64,
    /// A slow second release stage, ms; 0 = one stage (`rel_ms`) only.
    pub rel2_ms: f64,
    /// The slow stage's share of the release, 0..1.
    pub slow: f64,
    /// After long reduction the slow stage is up to 1 + `memory` times slower, 0 = never.
    pub memory: f64,
    /// The attack time is `att_ms` at no reduction and halves for every 5 dB of reduction it heads for (the probed
    /// model: half way in about 30 ms at 5 dB, 12 ms at 12 dB, 5 ms at 20 dB).
    pub att_auto: bool,
    /// A measured static curve in place of threshold, ratio and knee (the two-knob optical mode).
    pub curve: Option<GrCurve>,
    /// The FET style's: the reduction levels off at this many dB (soft), 0 = no limit.
    pub cap_db: f64,
    /// The FET style's program-dependent release: the slow part's release, ms; 0 = off.
    pub prog_rel_ms: f64,
    /// The FET style's colour: THD at 10 dB of reduction at 4:1 (a fraction, Moore measured 0.003); 0 = clean.
    pub thd10: f64,
    /// The colour's third harmonic against the second (1: equal).
    pub h3: f64,
}

/// Gain reduction (dB, >= 0) at evenly spaced input levels; straight lines between them, the ends held.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrCurve {
    /// the first point's level, dBFS
    pub lo: f64,
    pub step: f64,
    pub gr: [f64; GR_POINTS],
}

pub const GR_POINTS: usize = 34;

impl GrCurve {
    pub fn at(&self, x: f64) -> f64 {
        let f = ((x - self.lo) / self.step).clamp(0.0, (GR_POINTS - 1) as f64);
        let i = (f as usize).min(GR_POINTS - 2);
        let t = f - i as f64;
        self.gr[i] + t * (self.gr[i + 1] - self.gr[i])
    }
}

impl Default for CompParams {
    /// The talk preset.
    fn default() -> Self {
        CompParams { thr_db: -24.0, ratio: 3.0, knee_db: 6.0, att_ms: 10.0, rel_ms: 120.0, makeup_db: 6.0, sc_hp_hz: 100.0, rel2_ms: 0.0, slow: 0.0, memory: 0.0, att_auto: false, curve: None, cap_db: 0.0, prog_rel_ms: 0.0, thd10: 0.0, h3: 1.0 }
    }
}

impl CompParams {
    fn opto(&self) -> bool {
        self.rel2_ms > 0.0 || self.att_auto
    }

    /// how much to reduce (dB, >= 0) for a sidechain level `xg`
    #[inline]
    fn reduce(&self, xg: f64) -> f64 {
        let g = match &self.curve {
            Some(c) => c.at(xg),
            None => xg - compress_curve(xg, self.thr_db, self.ratio, self.knee_db),
        };
        if self.cap_db > 0.0 && g > self.cap_db - 8.0 * CAP_KNEE {
            // a smooth minimum of g and the cap
            self.cap_db - CAP_KNEE * (1.0 + crate::m::exp((self.cap_db - g) / CAP_KNEE)).ln()
        } else {
            g
        }
    }
}

/// how softly the FET style's reduction levels off at its cap, dB
const CAP_KNEE: f64 = 2.0;
/// the FET style's slow release part charges this fast while the reduction is held, ms
const PROG_CHARGE_MS: f64 = 300.0;
/// the colour's level detector, ms (an RMS over about this long)
const COLOR_ENV_MS: f64 = 10.0;

/// Moore (2017) fig. 6-17: THD (%) of a 1 kHz tone through an 1176 against its reduction (dB), per ratio
const FET_GR: [f64; 7] = [0.0, 1.0, 3.0, 5.0, 7.0, 10.0, 20.0];
const FET_THD: [(f64, [f64; 7]); 4] = [
    (4.0, [0.0, 0.11, 0.15, 0.19, 0.23, 0.30, 0.47]),
    (8.0, [0.0, 0.16, 0.23, 0.28, 0.33, 0.39, 0.54]),
    (12.0, [0.0, 0.20, 0.28, 0.33, 0.39, 0.47, 0.60]),
    (20.0, [0.0, 0.29, 0.36, 0.41, 0.47, 0.57, 0.67]),
];

fn interp(x: f64, xs: &[f64; 7], ys: &[f64; 7]) -> f64 {
    let x = x.clamp(xs[0], xs[6]);
    let i = xs.iter().rposition(|&v| v <= x).unwrap_or(0).min(5);
    ys[i] + (ys[i + 1] - ys[i]) * (x - xs[i]) / (xs[i + 1] - xs[i])
}

/// The FET style's distortion (a fraction) at `gr` dB of reduction: Moore's curve, between the measured ratios
/// (clamped to 4..20), scaled so 4:1 at 10 dB is `thd10`
pub fn fet_thd(gr: f64, ratio: f64, thd10: f64) -> f64 {
    let r = ratio.clamp(4.0, 20.0);
    let hi = FET_THD.iter().position(|(q, _)| *q >= r).unwrap_or(3);
    let lo = FET_THD.iter().rposition(|(q, _)| *q <= r).unwrap_or(0);
    let c = |k: usize| interp(gr.max(0.0), &FET_GR, &FET_THD[k].1) / 100.0;
    let t = if hi == lo { c(lo) } else { c(lo) + (c(hi) - c(lo)) * (r - FET_THD[lo].0) / (FET_THD[hi].0 - FET_THD[lo].0) };
    t * (thd10 / 0.003)
}

impl CompParams {
}

/// how fast the optical memory charges (while reducing more than 1 dB) and empties again, s
const MEM_S: f64 = 10.0;
/// ln 2 / 5 dB: the automatic attack halves every 5 dB
const ATT_HALVE: f64 = std::f64::consts::LN_2 / 5.0;

#[derive(Clone, Debug)]
pub struct Compressor {
    p: CompParams,
    fs: f64,
    aa: f64,
    ar: f64,
    sc: Svf,
    y1: f64,
    yl: f64,
    // the optical style's: the slow stage's release coefficient, the fast and slow states, the memory 0..1
    ar2: f64,
    yf: f64,
    ys: f64,
    mem: f64,
    km: f64,
    // the FET style's: the slow release part's charge and release coefficients and state; the colour's detector,
    // its coefficient and the 20 Hz high pass on its second harmonic
    ac: f64,
    ap: f64,
    yp: f64,
    ae: f64,
    e2: f64,
    hp: Svf,
}

impl Compressor {
    pub fn new(p: CompParams) -> Self {
        let mut c = Compressor { p, fs: 48000.0, aa: 0.0, ar: 0.0, sc: Svf::default(), y1: 0.0, yl: 0.0, ar2: 0.0, yf: 0.0, ys: 0.0, mem: 0.0, km: 0.0, ac: 0.0, ap: 0.0, yp: 0.0, ae: 0.0, e2: 0.0, hp: Svf::default() };
        c.update();
        c
    }

    fn update(&mut self) {
        self.aa = alpha(self.p.att_ms, self.fs);
        self.ar = alpha(self.p.rel_ms, self.fs);
        self.ar2 = alpha(self.p.rel2_ms, self.fs);
        self.km = 1.0 / (MEM_S * self.fs);
        self.ac = alpha(PROG_CHARGE_MS, self.fs);
        self.ap = alpha(self.p.prog_rel_ms, self.fs);
        self.ae = alpha(COLOR_ENV_MS, self.fs);
        self.hp.set_now(Coefs::design(Kind::HighPass, 20.0, std::f64::consts::FRAC_1_SQRT_2, 0.0, self.fs));
        let kind = if self.p.sc_hp_hz > 0.0 { Kind::HighPass } else { Kind::Off };
        // The detector state carries over, so a change takes effect smoothly on its own.
        self.sc.set_now(Coefs::design(kind, self.p.sc_hp_hz, std::f64::consts::FRAC_1_SQRT_2, 0.0, self.fs));
    }

    pub fn set_params(&mut self, p: CompParams) {
        self.p = p;
        self.update();
    }

    /// Current gain reduction in dB (<= 0), for the meter.
    pub fn reduction_db(&self) -> f64 {
        -self.yl
    }
}

impl Stage for Compressor {
    fn prepare(&mut self, fs: f64, _max_block: usize) {
        self.fs = fs;
        self.update();
        self.reset();
    }

    fn process(&mut self, x: &mut [f32]) {
        let p = self.p;
        if p.opto() {
            return self.process_opto(x);
        }
        let color = p.thd10 > 0.0;
        let (k2n, k3n) = (1.0 / (1.0 + p.h3 * p.h3).sqrt(), p.h3 / (1.0 + p.h3 * p.h3).sqrt());
        for s in x.iter_mut() {
            let v = *s as f64;
            let xg = db(self.sc.tick(v));
            let xl = p.reduce(xg);
            self.y1 = xl.max(self.ar * self.y1 + (1.0 - self.ar) * xl);
            let mut g = self.y1;
            if p.prog_rel_ms > 0.0 {
                let a = if self.y1 > self.yp { self.ac } else { self.ap };
                self.yp = a * self.yp + (1.0 - a) * self.y1;
                g = g.max(self.yp);
            }
            self.yl = self.aa * self.yl + (1.0 - self.aa) * g;
            let mut w = v * undb(p.makeup_db - self.yl);
            if color {
                // the signal over its own envelope u through T2 = 2u^2 - 1 and T3 = 4u^3 - 3u: a sine gives exactly
                // its second and third harmonic at its own amplitude; the second's DC taken off by the high pass
                self.e2 = self.ae * self.e2 + (1.0 - self.ae) * w * w;
                let env = self.e2.sqrt() * std::f64::consts::SQRT_2 + 1e-9;
                let u = (w / env).clamp(-1.0, 1.0);
                let t = fet_thd(self.yl, p.ratio, p.thd10);
                w += t * k2n * self.hp.tick(env * (2.0 * u * u - 1.0)) - t * k3n * env * (4.0 * u * u * u - 3.0 * u);
            }
            *s = w as f32;
        }
    }

    fn reset(&mut self) {
        self.sc.reset();
        self.y1 = 0.0;
        self.yl = 0.0;
        self.yf = 0.0;
        self.ys = 0.0;
        self.mem = 0.0;
        self.yp = 0.0;
        self.e2 = 0.0;
        self.hp.reset();
    }
}

impl Compressor {
    /// The optical style: both stages rise together with the attack; falling, the fast one with `rel_ms`, the slow
    /// one with `rel2_ms` stretched by the memory.
    fn process_opto(&mut self, x: &mut [f32]) {
        let p = self.p;
        // switched over from the plain style: carry on from its reduction
        if self.yf == 0.0 && self.ys == 0.0 && self.yl != 0.0 {
            (self.yf, self.ys) = (self.yl, self.yl);
        }
        let slow = if p.rel2_ms > 0.0 { p.slow.clamp(0.0, 1.0) } else { 0.0 };
        let att_n = (p.att_ms * 1e-3 * self.fs).max(1.0);
        let (ar, ar2) = (self.ar, self.ar2);
        for s in x.iter_mut() {
            let v = *s as f64;
            let xg = db(self.sc.tick(v));
            let xl = p.reduce(xg);
            // the attack: one pole, its time constant shortened by the reduction it is heading for
            let ka = if p.att_auto { (crate::m::exp(xl.max(0.0) * ATT_HALVE) / att_n).min(1.0) } else { 1.0 - self.aa };
            if xl > self.yf {
                self.yf += ka * (xl - self.yf);
            } else {
                self.yf = ar * self.yf + (1.0 - ar) * xl;
            }
            if xl > self.ys {
                self.ys += ka * (xl - self.ys);
            } else {
                // the memory makes the slow stage's steps up to 1 + memory times smaller
                self.ys += (1.0 - ar2) / (1.0 + p.memory * self.mem) * (xl - self.ys);
            }
            self.yl = (1.0 - slow) * self.yf + slow * self.ys;
            self.mem += self.km * (if self.yl > 1.0 { 1.0 } else { 0.0 } - self.mem);
            *s = (v * undb(p.makeup_db - self.yl)) as f32;
        }
        if slow == 0.0 {
            self.ys = self.yf;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExpParams {
    pub thr_db: f64,
    /// Slope below the threshold is 1:ratio (gain falls ratio - 1 dB per dB).
    pub ratio: f64,
    pub range_db: f64,
    pub knee_db: f64,
    /// Time to open across the whole range.
    pub att_ms: f64,
    /// How long the gain stays open after the level last needed it.
    pub hold_ms: f64,
    /// Time to close across the whole range.
    pub rel_ms: f64,
    /// Level detector's peak decay.
    pub det_ms: f64,
    pub sc_hp_hz: f64,
}

impl Default for ExpParams {
    /// The talk preset.
    fn default() -> Self {
        ExpParams { thr_db: -54.0, ratio: 2.5, range_db: 12.0, knee_db: 10.0, att_ms: 3.0, hold_ms: 80.0, rel_ms: 200.0, det_ms: 10.0, sc_hp_hz: 100.0 }
    }
}

#[derive(Clone, Debug)]
pub struct Expander {
    p: ExpParams,
    fs: f64,
    ad: f64,
    up: f64,
    down: f64,
    hold_n: u32,
    sc: Svf,
    env: f64,
    g: f64,
    hold: u32,
}

impl Expander {
    pub fn new(p: ExpParams) -> Self {
        let mut e = Expander { p, fs: 48000.0, ad: 0.0, up: 0.0, down: 0.0, hold_n: 0, sc: Svf::default(), env: 0.0, g: 0.0, hold: 0 };
        e.update();
        e
    }

    fn update(&mut self) {
        let per_ms = 1e-3 * self.fs;
        self.ad = alpha(self.p.det_ms, self.fs);
        self.up = self.p.range_db / (self.p.att_ms.max(0.01) * per_ms);
        self.down = self.p.range_db / (self.p.rel_ms.max(0.01) * per_ms);
        self.hold_n = (self.p.hold_ms * per_ms).round() as u32;
        let kind = if self.p.sc_hp_hz > 0.0 { Kind::HighPass } else { Kind::Off };
        self.sc.set_now(Coefs::design(kind, self.p.sc_hp_hz, std::f64::consts::FRAC_1_SQRT_2, 0.0, self.fs));
    }

    pub fn set_params(&mut self, p: ExpParams) {
        self.p = p;
        self.update();
    }

    pub fn reduction_db(&self) -> f64 {
        self.g
    }
}

impl Stage for Expander {
    fn prepare(&mut self, fs: f64, _max_block: usize) {
        self.fs = fs;
        self.update();
        self.reset();
    }

    fn process(&mut self, x: &mut [f32]) {
        let p = self.p;
        for s in x.iter_mut() {
            let v = *s as f64;
            self.env = self.sc.tick(v).abs().max(self.ad * self.env);
            let target = expand_gain(db(self.env), p.thr_db, p.ratio, p.knee_db, p.range_db);
            if target >= self.g {
                self.g = target.min(self.g + self.up);
                self.hold = self.hold_n;
            } else if self.hold > 0 {
                self.hold -= 1;
            } else {
                self.g = target.max(self.g - self.down);
            }
            *s = (v * undb(self.g)) as f32;
        }
    }

    fn reset(&mut self) {
        self.sc.reset();
        self.env = 0.0;
        // Start open: the first words must not fade in.
        self.g = 0.0;
        self.hold = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speechish(n: usize) -> Vec<f32> {
        let mut s: u32 = 0x1234_5678;
        (0..n)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                let amp = [0.002, 0.5, 0.05, 0.9, 0.001][(i / 7000) % 5];
                (s as f32 / u32::MAX as f32 - 0.5) * amp
            })
            .collect()
    }

    fn run<S: Stage>(mut st: S, x: &[f32], block: usize) -> Vec<f32> {
        st.prepare(48000.0, block);
        let mut y = x.to_vec();
        for c in y.chunks_mut(block) {
            st.process(c);
        }
        y
    }

    #[test]
    fn block_size_does_not_change_the_output() {
        let x = speechish(96000);
        let c = run(Compressor::new(CompParams::default()), &x, 1);
        let e = run(Expander::new(ExpParams::default()), &x, 1);
        for b in [64, 128, 480, 4096] {
            assert_eq!(run(Compressor::new(CompParams::default()), &x, b), c, "comp block {b}");
            assert_eq!(run(Expander::new(ExpParams::default()), &x, b), e, "exp block {b}");
        }
    }

    fn opto() -> CompParams {
        CompParams { ratio: 3.0, knee_db: 12.0, att_ms: 80.0, rel_ms: 40.0, rel2_ms: 700.0, slow: 0.35, memory: 0.5, att_auto: true, ..CompParams::default() }
    }

    /// gain reduction (dB) every millisecond for a 1 kHz tone `lo` dBFS, `hi` dBFS for `hold` s, then `lo` again for 3 s
    fn opto_gr(p: CompParams, lo: f64, hi: f64, hold: f64) -> (Vec<f64>, usize) {
        let mut c = Compressor::new(p);
        c.prepare(48000.0, 48);
        let n_on = (hold * 48000.0) as usize;
        let n = 48000 + n_on + 3 * 48000;
        let mut gr = Vec::new();
        let mut buf = [0f32; 48];
        for b in 0..n / 48 {
            for (j, v) in buf.iter_mut().enumerate() {
                let i = b * 48 + j;
                let l = if i >= 48000 && i < 48000 + n_on { hi } else { lo };
                *v = (undb(l) * std::f64::consts::SQRT_2 * (i as f64 * 2.0 * std::f64::consts::PI * 1000.0 / 48000.0).sin()) as f32;
            }
            c.process(&mut buf);
            gr.push(-c.reduction_db());
        }
        (gr, 1000 + (hold * 1000.0) as usize)
    }

    #[test]
    fn opto_is_off_by_default_and_block_size_does_not_matter() {
        assert!(!CompParams::default().opto());
        let x = speechish(96000);
        let c = run(Compressor::new(opto()), &x, 1);
        for b in [64, 480, 4096] {
            assert_eq!(run(Compressor::new(opto()), &x, b), c, "block {b}");
        }
    }

    #[test]
    fn opto_releases_in_two_stages_and_slower_after_a_long_hold() {
        // the probed model (comp-styles.md): about 25 % left after 0.25 s and 10 % after 1 s; a 20 s hold slows the tail
        let rem = |hold: f64, t_ms: usize| {
            let (gr, off) = opto_gr(opto(), -40.0, -6.0, hold);
            let (top, end) = (gr[off - 5], *gr.last().unwrap());
            (gr[off + t_ms] - end) / (top - end)
        };
        let (a, b) = (rem(0.5, 250), rem(0.5, 1000));
        assert!((0.2..0.3).contains(&a), "0.25 s: {a}");
        assert!((0.06..0.12).contains(&b), "1 s: {b}");
        let c = rem(20.0, 1000);
        assert!(c > b * 1.3, "1 s after 20 s: {c} (after 0.5 s: {b})");
        // the fast stage does most of the first 60 ms
        let d = rem(0.5, 60);
        assert!(d < 0.55, "60 ms: {d}");
    }

    #[test]
    fn a_curve_replaces_the_formula() {
        let mut gr = [0.0; GR_POINTS];
        for (i, g) in gr.iter_mut().enumerate() {
            *g = (i as f64 - 20.0).max(0.0) * 0.5;
        }
        let c = GrCurve { lo: -60.0, step: 2.0, gr };
        assert_eq!(c.at(-100.0), 0.0);
        assert!((c.at(-15.0) - 1.25).abs() < 1e-9);
        assert_eq!(c.at(20.0), gr[GR_POINTS - 1]);
        // a steady tone at -15 dBFS settles at the curve's reduction
        let p = CompParams { curve: Some(c), sc_hp_hz: 0.0, ..opto() };
        let (g, _) = opto_gr(p, -15.0, -15.0, 0.1);
        assert!((g.last().unwrap() - 1.25).abs() < 0.2, "{}", g.last().unwrap());
    }

    #[test]
    fn opto_attack_is_faster_the_more_it_reduces() {
        let half = |hi: f64| {
            let (gr, off) = opto_gr(opto(), -40.0, hi, 2.0);
            let on = 1000;
            let top = gr[off - 5];
            (gr[on..].iter().position(|g| *g >= top / 2.0).unwrap()) as f64
        };
        let (small, big) = (half(-14.0), half(0.0));
        assert!(small > big * 2.0, "half way: {small} ms at a small reduction, {big} ms at a big one");
    }

    #[test]
    fn curves() {
        assert_eq!(compress_curve(-40.0, -30.0, 4.0, 0.0), -40.0);
        assert_eq!(compress_curve(-10.0, -30.0, 4.0, 0.0), -25.0);
        assert_eq!(expand_gain(-20.0, -50.0, 2.0, 10.0, 12.0), 0.0);
        assert_eq!(expand_gain(-60.0, -50.0, 2.0, 0.0, 12.0), -10.0);
        assert_eq!(expand_gain(-90.0, -50.0, 2.0, 10.0, 12.0), -12.0);
        // the knee meets both straight parts
        assert!((expand_gain(-55.0, -50.0, 2.0, 10.0, 40.0) + 5.0).abs() < 1e-12);
        assert!(expand_gain(-45.0, -50.0, 2.0, 10.0, 40.0).abs() < 1e-12);
    }

    #[test]
    fn expander_closes_at_the_set_speed_whatever_the_level() {
        // Loud or quiet speech, then silence: the gain reaches -range after hold + rel either way.
        let p = ExpParams { thr_db: -50.0, range_db: 12.0, hold_ms: 50.0, rel_ms: 200.0, ..Default::default() };
        for amp in [0.9f32, 0.02] {
            let mut x = vec![0.0f32; 48000];
            for (i, v) in x.iter_mut().take(9600).enumerate() {
                *v = amp * ((i as f32) * 0.13).sin();
            }
            let mut e = Expander::new(p);
            e.prepare(48000.0, 48000);
            e.process(&mut x[..9600]);
            assert!(e.reduction_db() > -0.01);
            // detector fall to the knee + 50 ms hold + 200 ms close. The detector falls 0.87 dB/ms
            // (10 ms peak decay), so -1 dBFS speech takes about 50 ms to reach the knee and
            // -34 dBFS about 13 ms: loud speech closes about 40 ms later. Plugins: 170 to 480 ms.
            e.process(&mut x[9600..9600 + 48 * 255]);
            assert!(e.reduction_db() > -12.0, "amp {amp}: closed too early");
            e.process(&mut x[9600 + 48 * 255..9600 + 48 * 310]);
            assert!((e.reduction_db() + 12.0).abs() < 1e-9, "amp {amp}: {}", e.reduction_db());
        }
    }
}
