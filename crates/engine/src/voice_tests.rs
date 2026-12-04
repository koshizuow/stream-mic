//! A voice stage against the switches around it (2026-12-04): denoise, bypass and preset changes while it runs,
//! the four on/off mixes of denoise and bypass, a new run of the audio (PipeWire back), and the headphones on what
//! is sent. The audio thread's own code (`Rt::mic_block`) at real-time pace, with a stage that halves the voice and
//! delays it 100 ms and counts its resets. Stages that change the sound are off, so the send path is the voice,
//! halved and late: its delay is measured by correlation and must be what the engine reports.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::proc::Rt;
use crate::state::{Cfg, Monitor, Shared};

const RATE: usize = 48000;
const STAGE: usize = 4800;
const BLOCK: usize = 480;

struct Tagged {
    buf: Vec<f32>,
    pos: usize,
    resets: Arc<AtomicUsize>,
}

impl crate::voice::VoiceStage for Tagged {
    fn latency(&self) -> usize {
        self.buf.len()
    }
    fn process(&mut self, x: &mut [f32]) {
        for v in x.iter_mut() {
            let y = self.buf[self.pos];
            self.buf[self.pos] = 0.5 * *v;
            *v = y;
            self.pos = (self.pos + 1) % self.buf.len();
        }
    }
    fn reset(&mut self) {
        self.buf.fill(0.0);
        self.resets.fetch_add(1, Ordering::Relaxed);
    }
}

/// Settings with every stage that changes the sound off (the send path: the voice, delayed)
fn plain() -> Cfg {
    let mut c = Cfg::default();
    let on = &mut c.preset.on;
    (on.denoise, on.depop, on.lowcut, on.eq, on.deess, on.exp, on.comp, on.verb, on.lim) = (false, false, false, false, false, false, false, false, false);
    c.monitor = Monitor::Processed;
    c
}

/// One at a time: real-time pace, and the denoise worker sizes its slack by how fast it ran at start
static ONE: Mutex<()> = Mutex::new(());

fn rig(cfg: Cfg) -> (Arc<Shared>, Rt, Arc<AtomicUsize>) {
    rig_with(cfg, true)
}

/// `stage` false: stream-mic on its own
fn rig_with(cfg: Cfg, stage: bool) -> (Arc<Shared>, Rt, Arc<AtomicUsize>) {
    let shared = Arc::new(Shared::new(cfg, false));
    let resets = Arc::new(AtomicUsize::new(0));
    if stage {
        let stage: Box<dyn crate::voice::VoiceStage> = Box::new(Tagged { buf: vec![0.0; STAGE], pos: 0, resets: resets.clone() });
        *shared.voice.lock().unwrap() = Some(Arc::new(Mutex::new(stage)));
    }
    let rt = Rt::new(shared.clone(), BLOCK, false).unwrap();
    (shared, rt, resets)
}

/// A voiced sound that denoise leaves mostly alone: 150 Hz and its harmonics, a slow vibrato, -20 dBFS or so
fn voice(n: usize) -> Vec<f32> {
    let mut ph = 0.0f64;
    (0..n)
        .map(|i| {
            let t = i as f64 / RATE as f64;
            ph += 2.0 * std::f64::consts::PI * 150.0 * (1.0 + 0.03 * (2.0 * std::f64::consts::PI * 5.0 * t).sin()) / RATE as f64;
            let s: f64 = (1..=12).map(|k| (k as f64 * ph).sin() / k as f64).sum();
            (0.06 * s) as f32
        })
        .collect()
}

/// Runs `x` through at real-time pace; `at(sample, &shared)` is called before each block (the switches).
/// Returns the send path (left) and the headphones (left).
fn run(shared: &Arc<Shared>, rt: &mut Rt, x: &[f32], mut at: impl FnMut(usize, &Arc<Shared>)) -> (Vec<f32>, Vec<f32>) {
    let (mut send, mut mon) = (Vec::new(), Vec::new());
    let mut b = vec![0.0f32; RATE];
    let t0 = Instant::now();
    for (k, c) in x.chunks(BLOCK).enumerate() {
        at(k * BLOCK, shared);
        rt.mic_block(c);
        for (ring, out) in [(&mut rt.send, &mut send), (&mut rt.mon, &mut mon)] {
            let n = ring.pop(&mut b);
            out.extend(b[..n].chunks(2).map(|f| f[0]));
        }
        let due = t0 + Duration::from_secs_f64(((k + 1) * BLOCK) as f64 / RATE as f64);
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
    (send, mon)
}

/// The lag (samples, up to `max`) at which `y` best matches `x` over [from, from + len), and how well (0..1)
fn delay(x: &[f32], y: &[f32], from: usize, len: usize, max: usize) -> (usize, f64) {
    let mut best = (0, -1.0);
    for l in 0..max {
        if from + l + len > y.len() {
            break;
        }
        let (mut xy, mut xx, mut yy) = (0.0f64, 0.0f64, 0.0f64);
        for i in (from..from + len).step_by(2) {
            let (a, b) = (x[i] as f64, y[i + l] as f64);
            xy += a * b;
            xx += a * a;
            yy += b * b;
        }
        let r = xy / (xx * yy).sqrt().max(1e-12);
        if r > best.1 {
            best = (l, r);
        }
    }
    best
}

/// Milliseconds of the 1 ms frames in [from, to) more than 40 dB under the steady level `y` has in [ref0, ref1):
/// dropouts (denoise itself takes 10-20 dB off this test sound now and then, which is not one)
fn gap_ms(y: &[f32], from: usize, to: usize, ref0: usize, ref1: usize) -> usize {
    let f = RATE / 1000;
    let rms = |a: usize| (y[a..a + f].iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / f as f64).sqrt();
    let steady = (ref0..ref1).step_by(f).map(rms).sum::<f64>() / ((ref1 - ref0) / f) as f64;
    (from..to.min(y.len() - f)).step_by(f).filter(|&a| rms(a) < steady * 0.01).count()
}

/// `y`'s RMS against `x`'s over half a second, `d` later (0.5: through the stage)
fn level(x: &[f32], y: &[f32], from: usize, d: usize) -> f64 {
    let r = |a: &[f32]| (a.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / a.len() as f64).sqrt();
    r(&y[from + d..from + d + RATE / 2]) / r(&x[from..from + RATE / 2])
}

fn send_lat(shared: &Shared) -> usize {
    shared.count.send_lat.load(Ordering::Relaxed) as usize
}

/// The send path's delay without the denoise worker's slack (which each start sizes from how fast it ran then)
fn without_slack(shared: &Shared, rt: &Rt) -> usize {
    send_lat(shared) - (rt.dn_lat - rt.dn.model)
}

#[test]
#[cfg_attr(debug_assertions, ignore = "denoise runs slower than real time in a debug build (16 ms a 10 ms hop)")]
fn denoise_on_and_off_keeps_the_delay_and_the_stage() {
    // twice on: the second time once rebuilt libDF's model on the worker and stalled it (2026-12-04, found on the
    // laptop with RVC: 45-55 shortfalls each time, the slack grown to its most for good)
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let (shared, mut rt, resets) = rig(plain());
    let r0 = resets.load(Ordering::Relaxed);
    let x = voice(9 * RATE);
    let mut lats = Vec::new();
    let mut under = Vec::new();
    let (y, _) = run(&shared, &mut rt, &x, |s, sh| {
        if s % RATE == RATE / 2 {
            lats.push(send_lat(sh));
            under.push(sh.count.dn_under.load(Ordering::Relaxed));
        }
        if s % RATE == 0 && (2..=5).contains(&(s / RATE)) {
            sh.set_cfg(|c| c.preset.on.denoise = s / RATE % 2 == 0);
        }
    });
    let l = lats[0];
    eprintln!("reported delay each second {lats:?}, shortfalls so far {under:?}");
    assert!(l >= STAGE, "the stage's delay is in the reported one: {l}");
    assert!(under.iter().all(|&u| u == under[0]), "denoise switched: the worker keeps up: {under:?}");
    assert!(lats.iter().all(|&v| v == l), "the reported delay stays: {lats:?}");
    assert_eq!(resets.load(Ordering::Relaxed), r0, "denoise switched: the stage goes on, not reset");
    for (sec, what) in [(1, "off"), (2, "on"), (3, "off"), (4, "on again"), (7, "off again")] {
        let (d, r) = delay(&x, &y, sec * RATE + RATE / 8, RATE / 2, l + 2000);
        eprintln!("denoise {what}: delay {d} (reported {l}), match {r:.3}");
        assert!(d.abs_diff(l) <= 2 && r > 0.8, "denoise {what}: measured {d} against {l} (match {r:.3})");
    }
    for s in 2..=5 {
        let g = gap_ms(&y, s * RATE + l - RATE / 10, s * RATE + l + RATE / 5, RATE + l, 2 * RATE);
        eprintln!("denoise switched at {s} s: {g} ms quieter than 40 dB under the voice");
        // the first time on, the dry voice covers the fresh model's silent start; after that it ran all along
        assert!(g <= 2, "a gap of {g} ms at the switch at {s} s");
    }
}

#[test]
fn bypass_and_preset_changes_leave_the_stage() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let (shared, mut rt, resets) = rig(plain());
    let r0 = resets.load(Ordering::Relaxed);
    let x = voice(5 * RATE);
    let l = send_lat(&shared).max(rt.chain.send_latency());
    let (y, _) = run(&shared, &mut rt, &x, |s, sh| match s {
        _ if s == RATE => sh.set_cfg(|c| c.bypass = true),
        _ if s == 2 * RATE => sh.set_cfg(|c| c.bypass = false),
        // another preset: EQ and the limiter on (the limiter adds its look-ahead)
        _ if s == 3 * RATE => sh.set_cfg(|c| {
            c.preset.on.eq = true;
            c.preset.on.lim = true;
        }),
        _ => {}
    });
    assert_eq!(resets.load(Ordering::Relaxed), r0, "bypass and presets: the stage goes on, not reset");
    let lb = send_lat(&shared);
    for (sec, want, what) in [(RATE / 2, l, "before"), (RATE + RATE / 2, l, "bypassed"), (2 * RATE + RATE / 2, l, "back"), (4 * RATE, lb, "EQ and limiter on")] {
        let (d, r) = delay(&x, &y, sec, RATE / 3, lb + 2000);
        eprintln!("{what}: delay {d} (reported {want}), match {r:.3}, level {:.2} of the voice", level(&x, &y, sec, d));
        assert!(d.abs_diff(want) <= 2 && r > 0.8, "{what}: measured {d} against {want} (match {r:.3})");
    }
    for s in [1, 2, 3] {
        let g = gap_ms(&y, s * RATE + l - RATE / 10, s * RATE + l + RATE / 5, RATE / 2, RATE);
        eprintln!("switched at {s} s: {g} ms quieter than 40 dB under the voice");
        assert!(g <= 5, "a gap of {g} ms at the switch at {s} s");
    }
}

#[test]
#[cfg_attr(debug_assertions, ignore = "denoise runs slower than real time in a debug build (16 ms a 10 ms hop)")]
fn the_four_mixes_of_denoise_and_bypass_have_one_delay() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut seen = Vec::new();
    for (dn, by) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut c = plain();
        c.preset.on.denoise = dn;
        c.bypass = by;
        let (shared, mut rt, _) = rig(c);
        let x = voice(2 * RATE);
        let (y, _) = run(&shared, &mut rt, &x, |_, _| {});
        let l = send_lat(&shared);
        let (d, r) = delay(&x, &y, RATE / 2, RATE / 2, l + 2000);
        eprintln!("denoise {dn}, bypass {by}: delay {d} (reported {l}), match {r:.3}");
        assert!(d.abs_diff(l) <= 2 && r > 0.8, "denoise {dn}, bypass {by}: measured {d} against {l} (match {r:.3})");
        seen.push(without_slack(&shared, &rt));
    }
    assert!(seen.iter().all(|&v| v == seen[0]), "one delay whatever is on (the slack aside): {seen:?}");
}

#[test]
fn a_new_run_takes_the_same_stage() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    // PipeWire back (audio.rs starts a run again): a new Rt on the same settings, the same stage, started afresh
    let (shared, rt, resets) = rig(plain());
    let fixed = rt.chain.send_latency() - (rt.dn_lat - rt.dn.model);
    let r0 = resets.load(Ordering::Relaxed);
    drop(rt);
    let mut rt = Rt::new(shared.clone(), BLOCK, false).unwrap();
    assert_eq!(resets.load(Ordering::Relaxed), r0 + 1, "the stage forgets the last run's voice");
    let l = rt.chain.send_latency();
    assert_eq!(l - (rt.dn_lat - rt.dn.model), fixed, "the same delay, the slack aside");
    let x = voice(2 * RATE);
    let (y, _) = run(&shared, &mut rt, &x, |_, _| {});
    let (d, r) = delay(&x, &y, RATE / 2, RATE / 2, l + 2000);
    assert!(d.abs_diff(l) <= 2 && r > 0.8, "measured {d} against {l} (match {r:.3})");
}

#[test]
fn the_headphones_on_what_is_sent() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let (shared, mut rt, _) = rig(plain());
    let x = voice(3 * RATE);
    let mut mon_lat = Vec::new();
    let (y, m) = run(&shared, &mut rt, &x, |s, sh| {
        if s == RATE / 2 || s == 2 * RATE + RATE / 2 {
            mon_lat.push(sh.count.mon_lat.load(Ordering::Relaxed) as usize);
        }
        if s == RATE {
            sh.set_cfg(|c| c.monitor_send = true);
        }
    });
    let l = send_lat(&shared);
    eprintln!("headphones' delay: {mon_lat:?}, send {l}");
    assert!(mon_lat[0] < RATE / 100, "the mic as it is, before: {}", mon_lat[0]);
    assert_eq!(mon_lat[1], l, "then as late as what is sent");
    let (d, r) = delay(&x, &m, RATE / 4, RATE / 2, 2000);
    assert!(d == mon_lat[0] && r > 0.95, "before: the mic, measured {d} (match {r:.3})");
    let a = 2 * RATE;
    assert_eq!(&m[a..a + RATE / 2], &y[a..a + RATE / 2], "after: the same samples as sent");
}

#[test]
fn denoise_in_the_headphones_with_a_stage() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    // The monitor has its own denoise switch (off in every built-in preset). With a voice stage the worker's output is
    // the stage's voice, 100 ms late: the headphones keep the mic as it is instead (found by this test, 2026-12-04:
    // they had the converted voice, as late as it is sent)
    let mut c = plain();
    c.preset.on.denoise = true;
    c.preset.monitor.denoise = true;
    let (shared, mut rt, _) = rig(c);
    let x = voice(2 * RATE);
    let (_, m) = run(&shared, &mut rt, &x, |_, _| {});
    let ml = shared.count.mon_lat.load(Ordering::Relaxed) as usize;
    let (d, r) = delay(&x, &m, RATE / 2, RATE / 2, send_lat(&shared) + 2000);
    let lv = level(&x, &m, RATE / 2, d);
    eprintln!("headphones with denoise on in them: delay {d} (reported {ml}), match {r:.3}, level {lv:.2} of the voice");
    assert!(ml < RATE / 100 && d == ml && r > 0.95, "the headphones: measured {d}, reported {ml} (match {r:.3})");
    assert!((lv - 1.0).abs() < 0.05, "the mic, not the stage's voice: level {lv:.2}");
}

/// This process's CPU time so far (user and system), Linux only
fn cpu_ms() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/stat").ok()?;
    let f: Vec<&str> = s.rsplit(')').next()?.split_whitespace().collect();
    // utime and stime are fields 14 and 15, in clock ticks (100 a second)
    Some((f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?) * 10)
}

#[test]
#[cfg_attr(debug_assertions, ignore = "denoise runs slower than real time in a debug build (16 ms a 10 ms hop)")]
fn denoise_off_without_a_stage_costs_nothing() {
    // stream-mic on its own: denoise off stops the model, as before the voice stage (coming back on resets it, which
    // rebuilds libDF's model on the worker; measured here, not held to: 2026-12-04, the second time on 27 shortfalls and
    // the delay with denoise 40 -> 100 ms, the slack grown)
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let (shared, mut rt, _) = rig_with(plain(), false);
    let x = voice(10 * RATE);
    let mut cpu = Vec::new();
    let mut under = Vec::new();
    let mut lats = Vec::new();
    let (y, _) = run(&shared, &mut rt, &x, |s, sh| {
        if s % RATE == 0 {
            cpu.push(cpu_ms());
            under.push(sh.count.dn_under.load(Ordering::Relaxed));
            lats.push(send_lat(sh));
        }
        // on 1-3 s, off 3-6 s, on again 6-8 s, off 8-10 s
        match s {
            _ if s == RATE || s == 6 * RATE => sh.set_cfg(|c| c.preset.on.denoise = true),
            _ if s == 3 * RATE || s == 8 * RATE => sh.set_cfg(|c| c.preset.on.denoise = false),
            _ => {}
        }
    });
    eprintln!("CPU ms each second {cpu:?}\nshortfalls so far {under:?}\nreported delay {lats:?}");
    for (sec, what) in [(0, "never on"), (4, "off after on"), (9, "off again")] {
        let (d, r) = delay(&x, &y, sec * RATE + RATE / 4, RATE / 2, lats[sec] + 2000);
        eprintln!("denoise {what}: delay {d} (reported {}), match {r:.3}", lats[sec]);
        assert!(d.abs_diff(lats[sec]) <= 2 && r > 0.8, "denoise {what}: measured {d} against {} (match {r:.3})", lats[sec]);
    }
    if let [Some(a), Some(b), Some(c), Some(d)] = [cpu[0], cpu[1], cpu[4], cpu[6]] {
        let (never, after) = (b - a, (d - c) / 2);
        eprintln!("CPU a second: never on {never} ms, off after on {after} ms");
        assert!(after <= never + 30, "denoise off after on: the model stopped ({after} ms a second against {never})");
    }
}
