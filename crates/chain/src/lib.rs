//! The chain (build-plan.md step 5): the stages in order, two paths, presets.
//!
//!   send:    denoise -> de-plosive -> low cut -> EQ -> de-esser -> expander -> compressor -> reverb -> limiter   (to the virtual mic)
//!   monitor:            low cut -> EQ -> de-esser -> expander -> compressor -> reverb -> clipper   (to the headphones)
//!
//! The low cut is a stage of its own (2026-11-10; it was the EQ's first filter): the rumble is gone before the EQ
//! and the dynamics read the voice. It comes right after denoise, which runs on its own thread with the raw mic.
//!
//! The monitor path skips denoise (20 ms) so hearing yourself is quick (routing.md); its stages are a second set
//! with the same settings. The reverb goes before the limiter so what it adds cannot pass the ceiling.
//!
//! The de-plosive (send only) hears the mic itself, so with denoise before it a pop is known 20 ms early, and cuts the
//! denoised signal; its split (a linear-phase low pass) adds 5 ms. design/dsp/depop.md.
//!
//! Of all these only denoise (20 ms), the de-plosive's split (5 ms, send only) and the limiter's look-ahead (2.15 ms)
//! delay the sound; the others work sample by
//! sample. So the monitor ends in a soft clipper at the same ceiling instead of the limiter: no delay at all, still no
//! loud peaks in the ears, and it sounds like what is sent (user 2026-11-07: as little delay as possible when singing).
//!
//! A voice stage (someone else's, given to the engine: a voice changer) runs on the denoise thread right after
//! denoise, so it gets the cleaned voice and every stage here works on what it made. While there is one, the send
//! path always takes the worker's output, denoise on or off, and its latency (`set_voice_latency`) is part of the
//! external delay. The monitor still starts from the mic unless denoise is chosen for it.
//!
//! Bypass (hear the raw voice) glides over 10 ms to the input delayed by the send path's latency, so the timing
//! does not jump. A stage switched off is skipped; denoise off also takes its 20 ms out of the send path.

pub mod autoset;
pub mod preset;
pub mod opto_table;

use std::time::Instant;

use stream_mic_denoise::Denoise;
use stream_mic_dsp::deesser::Deesser;
use stream_mic_dsp::depop::Depop;
use stream_mic_dsp::dynamics::{Compressor, Expander};
use stream_mic_dsp::eq::{Eq, LowCut};
use stream_mic_dsp::limiter::Limiter;
use stream_mic_dsp::reverb::Reverb;
use stream_mic_dsp::Stage;

pub use preset::Preset;

pub const STAGE_NAMES: [&str; 8] = ["denoise", "lowcut", "eq", "deess", "exp", "comp", "verb", "lim"];

/// The monitor's end: straight through up to 0.7 of the ceiling, then bent smoothly towards it (never reaching it).
/// No look-ahead, so no delay; a peak is rounded off instead of turned down ahead of time.
fn soft_clip(x: &mut [f32], ceil_db: f64) {
    let c = 10f64.powf(ceil_db / 20.0) as f32;
    let k = 0.7 * c;
    for v in x {
        let a = v.abs();
        if a > k {
            *v = v.signum() * (k + (c - k) * ((a - k) / (c - k)).tanh());
        }
    }
}

/// One path's stages after denoise
struct Path {
    /// the monitor: a soft clipper where the send has the limiter
    clip: bool,
    lowcut: LowCut,
    eq: Eq,
    deess: Deesser,
    exp: Expander,
    comp: Compressor,
    verb: Reverb,
    lim: Limiter,
}

impl Path {
    fn new(p: &Preset, clip: bool) -> Path {
        let mut verb = Reverb::new(p.verb_params());
        if !p.follow_music {
            verb.without_music();
        }
        Path {
            clip,
            lowcut: LowCut::new(p.lowcut.freq),
            eq: Eq::new(p.eq_params()),
            deess: Deesser::new(p.deess_params()),
            exp: Expander::new(p.exp_params()),
            comp: Compressor::new(p.comp_params()),
            verb,
            lim: Limiter::new(p.lim_params()),
        }
    }

    fn prepare(&mut self, fs: f64, block: usize) {
        self.lowcut.prepare(fs, block);
        self.eq.prepare(fs, block);
        self.deess.prepare(fs, block);
        self.exp.prepare(fs, block);
        self.comp.prepare(fs, block);
        self.verb.prepare(fs, block);
        self.lim.prepare(fs, block);
    }

    fn set(&mut self, p: &Preset) {
        self.lowcut.set_hz(p.lowcut.freq);
        self.eq.set_params(p.eq_params());
        self.deess.set_params(p.deess_params());
        self.exp.set_params(p.exp_params());
        self.comp.set_params(p.comp_params());
        self.verb.set_params(p.verb_params());
        if !p.follow_music {
            self.verb.without_music();
        }
        self.lim.set_params(p.lim_params());
    }

    /// times: seconds spent per stage (index as STAGE_NAMES), added to when given
    fn process(&mut self, on: &preset::On, x: &mut [f32], music: Option<&[f32]>, mut times: Option<&mut [f64; 8]>) {
        let mut run = |i: usize, f: &mut dyn FnMut(&mut [f32]), x: &mut [f32]| {
            let t = times.as_ref().map(|_| Instant::now());
            f(x);
            if let (Some(tm), Some(t)) = (times.as_deref_mut(), t) {
                tm[i] += t.elapsed().as_secs_f64();
            }
        };
        if on.lowcut {
            run(1, &mut |x| self.lowcut.process(x), x);
        }
        if on.eq {
            run(2, &mut |x| self.eq.process(x), x);
        }
        if on.deess {
            run(3, &mut |x| self.deess.process(x), x);
        }
        if on.exp {
            run(4, &mut |x| self.exp.process(x), x);
        }
        if on.comp {
            run(5, &mut |x| self.comp.process(x), x);
        }
        if on.verb {
            if let Some(m) = music {
                self.verb.set_music(m);
            }
            run(6, &mut |x| self.verb.process(x), x);
        }
        if on.lim {
            run(7, &mut |x| self.lim.process(x), x);
        } else if self.clip {
            // the monitor without the limiter: the ears still get a ceiling
            let ceil = self.lim.params().ceil_db;
            run(7, &mut |x| soft_clip(x, ceil), x);
        }
    }

    fn latency(&self, on: &preset::On) -> usize {
        if on.lim {
            self.lim.latency()
        } else {
            0
        }
    }
}

pub struct Chain {
    p: Preset,
    fs: f64,
    denoise: Option<Denoise>,
    depop: Depop,
    /// the de-plosive ran last block: turned on, it starts from a clean state (no old history in its split)
    depop_was_on: bool,
    send: Path,
    monitor: Path,
    bypass: bool,
    /// 0 processed .. 1 bypassed, per sample
    xf: f64,
    xf_step: f64,
    dry: Vec<f32>,
    dry_pos: usize,
    max_block: usize,
    /// denoise done outside (the engine's worker thread, with this many samples of latency): the send path is given
    /// the denoised signal instead of running the model here
    ext: Option<usize>,
    /// the part of `ext` that is a voice stage after denoise (0: none); with one the worker's output is always used
    voice: usize,
    /// seconds per stage since the last `take_times` (when profiling)
    pub times: Option<[f64; 8]>,
}

impl Chain {
    /// The denoise model loads here (it takes a moment); a chain whose preset never denoises still has it, so the
    /// knob can turn it on later.
    pub fn new(p: Preset) -> Result<Chain, String> {
        let denoise = Some(Denoise::new(p.denoise_params())?);
        Ok(Chain {
            send: Path::new(&p, false),
            monitor: Path::new(&p, true),
            depop: Depop::new(p.depop_params()),
            depop_was_on: false,
            p,
            fs: 48000.0,
            denoise,
            bypass: false,
            xf: 0.0,
            xf_step: 0.0,
            dry: Vec::new(),
            dry_pos: 0,
            max_block: 0,
            ext: None,
            voice: 0,
            times: None,
        })
    }

    pub fn prepare(&mut self, fs: f64, max_block: usize) {
        self.fs = fs;
        if let Some(d) = self.denoise.as_mut() {
            d.prepare(fs, max_block);
        }
        self.depop.prepare(fs, max_block);
        self.send.prepare(fs, max_block);
        self.monitor.prepare(fs, max_block);
        self.xf_step = 1.0 / (0.010 * fs);
        // the dry signal for bypass, as long as the longest send path (denoise + limiter)
        let longest = self.denoise.as_ref().map(|d| d.latency()).unwrap_or(0).max(self.ext.unwrap_or(0)) + self.depop.latency() + self.send.lim.latency() + 1;
        self.dry = vec![0.0; longest + 1];
        self.dry_pos = 0;
        self.max_block = max_block;
    }

    pub fn preset(&self) -> &Preset {
        &self.p
    }

    /// A new preset or new settings: everything glides there (the stages ramp their own changes)
    pub fn set_preset(&mut self, p: Preset) {
        if let Some(d) = self.denoise.as_mut() {
            d.set_params(p.denoise_params());
        }
        self.depop.set_params(p.depop_params());
        self.send.set(&p);
        self.monitor.set(&p);
        self.p = p;
    }

    /// Denoise runs elsewhere with `latency` samples of delay (call before prepare): `process_with` is then given its
    /// output. None: the model runs inside `process` as usual.
    pub fn set_external_denoise(&mut self, latency: Option<usize>) {
        self.ext = latency;
    }

    /// A voice stage runs after denoise on the worker, delaying by `latency` samples (included in the external
    /// latency the engine gives, which then holds whether denoise is on or not). None: no voice stage.
    pub fn set_voice_latency(&mut self, latency: Option<usize>) {
        self.voice = latency.unwrap_or(0);
    }

    /// The worker's output is what the send path starts from: denoise on, or a voice stage there
    fn front_ext(&self) -> bool {
        self.ext.is_some() && (self.p.on.denoise || self.voice > 0)
    }

    /// Samples the voice stage delays the send path (0 without one)
    pub fn voice_latency(&self) -> usize {
        if self.front_ext() && self.voice > 0 { self.voice } else { 0 }
    }

    pub fn set_bypass(&mut self, on: bool) {
        self.bypass = on;
    }

    /// Samples the front (denoise, and a voice stage after it) delays the send path (0 when neither runs)
    fn denoise_latency(&self) -> usize {
        if self.front_ext() {
            self.ext.unwrap_or(0)
        } else if !self.p.on.denoise {
            0
        } else {
            self.denoise.as_ref().map(|d| d.latency()).unwrap_or(0)
        }
    }

    fn depop_latency(&self) -> usize {
        if self.p.on.depop { self.depop.latency() } else { 0 }
    }

    /// Samples the send path's output lags its input
    pub fn send_latency(&self) -> usize {
        self.denoise_latency() + self.depop_latency() + self.send.latency(&self.p.on)
    }

    /// The headphones get denoise: chosen for them, and no voice stage behind it (the worker's output is then the
    /// stage's voice; the headphones keep the mic as it is, test voice_tests::denoise_in_the_headphones_with_a_stage)
    fn monitor_denoise(&self) -> bool {
        self.p.on.and(&self.p.monitor).denoise && self.voice_latency() == 0
    }

    /// Samples the monitor lags the mic: the stages chosen for it (denoise and the limiter are the only ones that delay
    /// there; the de-plosive is never in the monitor)
    pub fn monitor_latency(&self) -> usize {
        let m = self.p.on.and(&self.p.monitor);
        let d = if self.monitor_denoise() { self.denoise_latency() } else { 0 };
        d + self.monitor.latency(&m)
    }

    /// Where the send path's delay comes from, samples: (denoise, the de-plosive's split, the limiter's look-ahead);
    /// a voice stage's share is `voice_latency`, apart
    pub fn send_parts(&self) -> (usize, usize, usize) {
        (self.denoise_latency() - self.voice_latency(), self.depop_latency(), self.send.latency(&self.p.on))
    }

    /// Where the monitor's delay comes from, samples: (denoise, the limiter's look-ahead)
    pub fn monitor_parts(&self) -> (usize, usize) {
        let m = self.p.on.and(&self.p.monitor);
        let lim = self.monitor.latency(&m);
        (self.monitor_latency() - lim, lim)
    }

    /// How much the send path is turning the voice down now, dB (each <= 0): the expander (the pauses), the
    /// compressor and the limiter (loud parts). Stages that are off read 0.
    pub fn reduction_db(&self) -> (f64, f64, f64) {
        let on = &self.p.on;
        let r = |b: bool, v: f64| if b { v.min(0.0) } else { 0.0 };
        (r(on.exp, self.send.exp.reduction_db()), r(on.comp, self.send.comp.reduction_db()), r(on.lim, self.send.lim.reduction_db()))
    }

    /// One block: `input` the mic, `music` the backing track (for the reverb, singing), `send` and `monitor` the
    /// outputs (same length as input, up to max_block).
    pub fn process(&mut self, input: &[f32], music: Option<&[f32]>, send: &mut [f32], monitor: Option<&mut [f32]>) {
        self.process_with(input, None, music, send, monitor)
    }

    /// As `process`, with denoise done outside (set_external_denoise): `denoised` is the input through it, as late
    /// as it said. Used while the preset has denoise on, or always with a voice stage.
    pub fn process_with(&mut self, input: &[f32], denoised: Option<&[f32]>, music: Option<&[f32]>, send: &mut [f32], monitor: Option<&mut [f32]>) {
        let n = input.len();
        let on = self.p.on.clone();
        let mut times = self.times.take();
        match denoised {
            Some(d) if self.front_ext() => send[..n].copy_from_slice(&d[..n]),
            _ => send[..n].copy_from_slice(input),
        }
        let mon_on = on.and(&self.p.monitor);
        if on.denoise && self.ext.is_none() {
            if let Some(d) = self.denoise.as_mut() {
                let t = Instant::now();
                d.process(&mut send[..n]);
                if let Some(tm) = times.as_mut() {
                    tm[0] += t.elapsed().as_secs_f64();
                }
            }
        }
        let mut monitor = monitor;
        let mon_dn = self.monitor_denoise();
        if let Some(m) = monitor.as_deref_mut() {
            // the monitor starts from the mic, or from the send's denoised signal when denoise is chosen for it (not
            // with a voice stage: that signal is the stage's voice, as late as the stage)
            m[..n].copy_from_slice(if mon_dn { &send[..n] } else { input });
            self.monitor.process(&mon_on, &mut m[..n], music, None);
        }
        if on.depop {
            // after the monitor took its copy: the de-plosive's 5 ms stay out of the headphones. It hears the mic, so
            // behind denoise it knows a pop that much early
            if !self.depop_was_on {
                self.depop.reset();
            }
            self.depop.set_lag(self.denoise_latency());
            self.depop.process_from(Some(input), &mut send[..n]);
        }
        self.depop_was_on = on.depop;
        self.send.process(&on, &mut send[..n], music, times.as_mut());
        self.times = times;
        // bypass, both outputs (the user hears what goes out): the input delayed by each path's latency, crossfaded
        let (lat, mlat) = (self.send_latency(), self.monitor_latency());
        let len = self.dry.len();
        let fade = |x: f32, d: f32, k: f64| (x as f64 * (1.0 - k) + d as f64 * k) as f32;
        for i in 0..n {
            self.dry[self.dry_pos] = input[i];
            let d = self.dry[(self.dry_pos + len - lat.min(len - 1)) % len];
            let dm = self.dry[(self.dry_pos + len - mlat.min(len - 1)) % len];
            self.dry_pos = (self.dry_pos + 1) % len;
            let target = if self.bypass { 1.0 } else { 0.0 };
            if self.xf < target {
                self.xf = (self.xf + self.xf_step).min(1.0);
            } else if self.xf > target {
                self.xf = (self.xf - self.xf_step).max(0.0);
            }
            if self.xf > 0.0 {
                send[i] = fade(send[i], d, self.xf);
                if let Some(m) = monitor.as_deref_mut() {
                    m[i] = fade(m[i], dm, self.xf);
                }
            }
        }
    }

    pub fn reset(&mut self) {
        if let Some(d) = self.denoise.as_mut() {
            d.reset();
        }
        self.depop.reset();
        self.send.prepare(self.fs, self.max_block);
        self.monitor.prepare(self.fs, self.max_block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::On;

    fn noise(n: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..n)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                let amp = [0.003, 0.3, 0.05, 0.6][(i / 9000) % 4];
                (s as f32 / u32::MAX as f32 - 0.5) * amp
            })
            .collect()
    }

    fn run(name: &str, x: &[f32], block: usize) -> (Vec<f32>, Vec<f32>) {
        let mut c = Chain::new(Preset::built_in(name).unwrap()).unwrap();
        c.prepare(48000.0, block);
        let music = noise(x.len(), 7);
        let (mut s, mut m) = (vec![0.0; x.len()], vec![0.0; x.len()]);
        let mut i = 0;
        while i < x.len() {
            let j = (i + block).min(x.len());
            c.process(&x[i..j], Some(&music[i..j]), &mut s[i..j], Some(&mut m[i..j]));
            i = j;
        }
        (s, m)
    }

    #[test]
    fn block_size_does_not_change_the_output() {
        let x = noise(48000, 1);
        for name in ["talk-directional", "sing"] {
            let want = run(name, &x, 1);
            for b in [128, 480, 4096] {
                assert!(run(name, &x, b) == want, "{name} block {b}");
            }
        }
    }

    #[test]
    fn denoise_outside_gives_the_same() {
        // the model run apart (as the engine's worker does) and handed over: the same output as inside
        let x = noise(48000, 5);
        let mut p = Preset::built_in("talk-directional").unwrap();
        p.set_knob("denoise", 60.0);
        let want = {
            let mut c = Chain::new(p.clone()).unwrap();
            c.prepare(48000.0, 128);
            let mut s = vec![0.0; x.len()];
            for (i, b) in x.chunks(128).enumerate() {
                c.process(b, None, &mut s[i * 128..i * 128 + b.len()], None);
            }
            s
        };
        let mut d = stream_mic_denoise::Denoise::new(p.denoise_params()).unwrap();
        d.prepare(48000.0, 128);
        let lat = d.latency();
        let mut dn = x.clone();
        for b in dn.chunks_mut(128) {
            d.process(b);
        }
        let mut c = Chain::new(p).unwrap();
        c.set_external_denoise(Some(lat));
        c.prepare(48000.0, 128);
        assert_eq!(c.send_latency(), lat + 103);
        let mut s = vec![0.0; x.len()];
        for (i, b) in x.chunks(128).enumerate() {
            c.process_with(b, Some(&dn[i * 128..i * 128 + b.len()]), None, &mut s[i * 128..i * 128 + b.len()], None);
        }
        assert!(s == want);
    }

    #[test]
    fn the_deplosive_goes_out_only() {
        // on: the send 5 ms later and still the same whatever the block; the monitor neither later nor changed
        let x = noise(48000, 11);
        let mut p = Preset::built_in("sing").unwrap();
        let (lat0, mon0, m_off) = {
            let mut c = Chain::new(p.clone()).unwrap();
            c.prepare(48000.0, 128);
            let mut s = vec![0.0; x.len()];
            let mut m = vec![0.0; x.len()];
            for (i, b) in x.chunks(128).enumerate() {
                c.process(b, None, &mut s[i * 128..i * 128 + b.len()], Some(&mut m[i * 128..i * 128 + b.len()]));
            }
            (c.send_latency(), c.monitor_latency(), m)
        };
        p.on.depop = true;
        let run = |block: usize| {
            let mut c = Chain::new(p.clone()).unwrap();
            c.prepare(48000.0, block);
            let mut s = vec![0.0; x.len()];
            let mut m = vec![0.0; x.len()];
            let mut i = 0;
            while i < x.len() {
                let j = (i + block).min(x.len());
                c.process(&x[i..j], None, &mut s[i..j], Some(&mut m[i..j]));
                i = j;
            }
            (c.send_latency(), c.monitor_latency(), s, m)
        };
        let (lat, mon, s, m) = run(128);
        assert_eq!((lat, mon), (lat0 + 240, mon0));
        assert!(m == m_off, "the monitor changed");
        for b in [1, 480] {
            assert!(run(b).2 == s, "block {b}");
        }
    }

    #[test]
    fn monitor_takes_the_stages_chosen_for_it() {
        let x = noise(48000, 9);
        let mut p = Preset::built_in("talk-directional").unwrap();
        p.set_knob("denoise", 40.0);
        let mut c = Chain::new(p.clone()).unwrap();
        c.prepare(48000.0, 128);
        // by default: no denoise, no look-ahead, so no delay
        assert_eq!(c.monitor_latency(), 0);
        // everything chosen: the monitor is the send (and as late)
        p.monitor = p.on.clone();
        c.set_preset(p.clone());
        assert_eq!(c.monitor_latency(), c.send_latency());
        let (mut s, mut m) = (vec![0.0; x.len()], vec![0.0; x.len()]);
        for (i, b) in x.chunks(128).enumerate() {
            let r = i * 128..i * 128 + b.len();
            c.process(b, None, &mut s[r.clone()], Some(&mut m[r]));
        }
        assert!(s == m);
        // the limiter alone: its look-ahead
        p.monitor = On { lim: true, ..On::monitor_default() };
        c.set_preset(p);
        assert_eq!(c.monitor_latency(), 103);
    }

    #[test]
    fn bypass_is_the_raw_voice_in_both() {
        // 原音 is for the headphones too: the user hears what goes out (the headphones were still processed, found
        // by tools/func_test.py)
        let x = noise(48000, 11);
        let mut c = Chain::new(Preset::built_in("talk-directional").unwrap()).unwrap();
        c.prepare(48000.0, 128);
        c.set_bypass(true);
        let (mut s, mut m) = (vec![0.0; x.len()], vec![0.0; x.len()]);
        for (i, b) in x.chunks(128).enumerate() {
            let r = i * 128..i * 128 + b.len();
            c.process(b, None, &mut s[r.clone()], Some(&mut m[r]));
        }
        // after the 10 ms glide: each output is the input, as late as its path
        let (ls, lm) = (c.send_latency(), c.monitor_latency());
        for i in 2000..x.len() {
            assert_eq!(s[i], x[i - ls], "send at {i}");
            assert_eq!(m[i], x[i - lm], "monitor at {i}");
        }
    }

    #[test]
    fn a_voice_stage_is_used_with_denoise_off_too() {
        // the worker's output (here: the mic halved, 2000 samples late) goes out whether denoise is on or not, and
        // its delay is counted; the voice stage's share is reported apart; the monitor still starts from the mic
        let x = noise(48000, 11);
        let (lat, voice) = (3000, 2000);
        let front: Vec<f32> = (0..x.len()).map(|i| if i >= lat { 0.5 * x[i - lat] } else { 0.0 }).collect();
        let p = Preset::built_in("talk-directional").unwrap();
        assert!(!p.on.denoise);
        let want = {
            let mut c = Chain::new(p.clone()).unwrap();
            c.prepare(48000.0, 128);
            let mut s = vec![0.0; x.len()];
            for (i, b) in front.chunks(128).enumerate() {
                c.process(b, None, &mut s[i * 128..i * 128 + b.len()], None);
            }
            s
        };
        let mut c = Chain::new(p.clone()).unwrap();
        c.set_external_denoise(Some(lat));
        c.set_voice_latency(Some(voice));
        c.prepare(48000.0, 128);
        assert_eq!(c.send_latency(), lat + 103);
        assert_eq!(c.voice_latency(), voice);
        assert_eq!(c.send_parts(), (lat - voice, 0, 103));
        assert_eq!(c.monitor_latency(), 0);
        let (mut s, mut m) = (vec![0.0; x.len()], vec![0.0; x.len()]);
        for (i, b) in x.chunks(128).enumerate() {
            let r = i * 128..i * 128 + b.len();
            c.process_with(b, Some(&front[r.clone()]), None, &mut s[r.clone()], Some(&mut m[r]));
        }
        assert!(s == want);
        let mon = run("talk-directional", &x, 128).1;
        assert!(m == mon, "the monitor is the mic's, as without a voice stage");
        // no voice stage, denoise off: the worker's output is not used, as before
        c.set_voice_latency(None);
        assert_eq!(c.send_latency(), 103);
        assert_eq!(c.voice_latency(), 0);
    }

    #[test]
    fn latencies() {
        let mut c = Chain::new(Preset::built_in("talk-directional").unwrap()).unwrap();
        c.prepare(48000.0, 128);
        // denoise is off in every built-in preset (user 2026-11-07)
        assert_eq!(c.send_latency(), 103);
        // the monitor ends in the soft clipper: no delay (user 2026-11-07)
        assert_eq!(c.monitor_latency(), 0);
        let mut p = Preset::built_in("talk-directional").unwrap();
        p.set_knob("denoise", 50.0);
        c.set_preset(p);
        assert_eq!(c.send_latency(), 960 + 103);
        assert_eq!(c.monitor_latency(), 0);
        c.set_preset(Preset::built_in("sing").unwrap());
        assert_eq!(c.send_latency(), 103);
    }

    #[test]
    fn never_over_the_ceiling() {
        let x: Vec<f32> = noise(96000, 3).iter().map(|v| v * 6.0).collect();
        for name in ["talk-omni", "talk-directional", "sing"] {
            let (s, m) = run(name, &x, 128);
            let ceil = 10f32.powf(-1.0 / 20.0) * 1.0001;
            assert!(s.iter().all(|v| v.abs() <= ceil), "{name} send");
            // the monitor's clipper bounds the samples (not the true peak between them: it is for the ears)
            assert!(m.iter().all(|v| v.abs() <= ceil), "{name} monitor");
        }
    }
}
