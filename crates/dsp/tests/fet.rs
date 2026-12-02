//! The FET compressor style against what it claims, as the music repo's tools/fet_check.py checks its own (Moore 2017,
//! ch. 6, measurements on 1176 units): a sub-millisecond attack, the reduction levelling off for a very loud input,
//! Moore's THD curve (a 1 kHz tone at 4:1: 0.11 % at 1 dB of reduction, 0.30 % at 10 dB, within 30 %; none without
//! reduction; 20:1 dirtier than 4:1), the third harmonic within 3 dB of the second or above it, and a release that
//! recovers faster after a short burst than after a long one. Two planted failures (the plain style with the same
//! times; the second harmonic alone) must be caught.
use stream_mic_dsp::dynamics::{CompParams, Compressor};
use stream_mic_dsp::Stage;

const FS: f64 = 48000.0;
const R: usize = 48000;

/// stream-mic's FET style as chain/src/preset.rs COMP_STYLES "fet" sets it (the sidechain high pass off for these
/// tone tests, as the music check has none)
fn fet() -> CompParams {
    CompParams {
        thr_db: -24.0, ratio: 4.0, knee_db: 3.0, att_ms: 0.25, rel_ms: 100.0, makeup_db: 0.0, sc_hp_hz: 0.0,
        cap_db: 18.0, prog_rel_ms: 400.0, thd10: 0.003, h3: 1.0, ..CompParams::default()
    }
}

fn tone(db: f64, n: usize) -> Vec<f32> {
    let a = 10f64.powf(db / 20.0) * 2f64.sqrt();
    (0..n).map(|t| (a * (2.0 * std::f64::consts::PI * 1000.0 * t as f64 / FS).sin()) as f32).collect()
}

/// output and reduction (dB, >= 0) per sample
fn run(p: CompParams, x: &[f32]) -> (Vec<f32>, Vec<f64>) {
    let mut c = Compressor::new(p);
    c.prepare(FS, 1);
    let mut y = x.to_vec();
    let mut gr = Vec::with_capacity(x.len());
    for s in y.iter_mut() {
        c.process(std::slice::from_mut(s));
        gr.push(-c.reduction_db());
    }
    (y, gr)
}

/// the magnitude at `f` Hz of the second half, Blackman window
fn bin(y: &[f32], f: f64) -> f64 {
    let s = &y[y.len() / 2..];
    let n = s.len() as f64;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &v) in s.iter().enumerate() {
        let t = i as f64 / (n - 1.0);
        let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * t).cos() + 0.08 * (4.0 * std::f64::consts::PI * t).cos();
        let ph = 2.0 * std::f64::consts::PI * f * i as f64 / FS;
        re += v as f64 * w * ph.cos();
        im -= v as f64 * w * ph.sin();
    }
    (re * re + im * im).sqrt()
}

fn thd(y: &[f32]) -> f64 {
    (2..10).map(|k| bin(y, 1000.0 * k as f64).powi(2)).sum::<f64>().sqrt() / bin(y, 1000.0)
}

/// a tone that gives `want` dB of steady reduction (bisection over its level)
fn at_reduction(p: CompParams, want: f64) -> Vec<f32> {
    let (mut lo, mut hi) = (0.0, 60.0);
    for _ in 0..30 {
        let mid = (lo + hi) / 2.0;
        let g = run(p, &tone(-24.0 + mid, R / 4)).1[R / 4 - 100];
        if g < want { lo = mid } else { hi = mid }
    }
    tone(-24.0 + (lo + hi) / 2.0, R)
}

fn recovery_ms(p: CompParams, burst_s: f64) -> f64 {
    let b = (burst_s * FS) as usize;
    let x: Vec<f32> = [tone(-30.0, R / 2), tone(-12.0, b), tone(-30.0, R)].concat();
    let g = run(p, &x).1;
    let end = R / 2 + b;
    let top = g[end - 10];
    g[end..].iter().position(|&v| v <= top / 2.0).unwrap_or(R) as f64 / FS * 1000.0
}

/// the claims that fail, with the measured numbers printed
fn check(p: CompParams) -> Vec<&'static str> {
    let mut bad = vec![];
    let x: Vec<f32> = [tone(-40.0, R), tone(-6.0, R)].concat();
    let g = run(p, &x).1;
    let top = g[2 * R - 100];
    let t_half = g[R..].iter().position(|&v| v >= top / 2.0).unwrap() as f64 / FS * 1000.0;
    let gr = |over: f64| run(p, &tone(-24.0 + over, R / 4)).1[R / 4 - 100];
    let (g30, g45) = (gr(30.0), gr(45.0));
    let y1 = run(p, &at_reduction(p, 1.0)).0;
    let y10 = run(p, &at_reduction(p, 10.0)).0;
    let (d1, d10, d0) = (thd(&y1), thd(&y10), thd(&run(p, &tone(-40.0, R)).0));
    let p20 = CompParams { ratio: 20.0, ..p };
    let d20 = thd(&run(p20, &at_reduction(p20, 10.0)).0);
    let a1 = bin(&y10, 1000.0);
    let (h2, h3) = (20.0 * (bin(&y10, 2000.0) / a1).log10(), 20.0 * (bin(&y10, 3000.0) / a1).log10());
    let (r_short, r_long) = (recovery_ms(p, 0.01), recovery_ms(p, 2.0));
    println!(
        "  attack half way {t_half:.2} ms | reduction at +30 dB {g30:.1}, +45 dB {g45:.1}\n  THD 4:1 at 1 dB {:.3} % (0.11), at 10 dB {:.3} % (0.30), none {:.4} %; 20:1 at 10 dB {:.3} % (0.57)\n  at 10 dB: H2 {h2:.1} dB, H3 {h3:.1} dB | half recovery after 10 ms {r_short:.0} ms, after 2 s {r_long:.0} ms",
        d1 * 100.0, d10 * 100.0, d0 * 100.0, d20 * 100.0
    );
    if t_half >= 1.0 { bad.push("attack") }
    let cap = if p.cap_db > 0.0 { p.cap_db } else { 99.0 };
    if !(g45 - g30 < 2.0 && g45 < cap + 1.0) { bad.push("levelling off") }
    if !((d1 / 0.0011 - 1.0).abs() < 0.3 && (d10 / 0.0030 - 1.0).abs() < 0.3 && d0 < 0.0002) { bad.push("thd curve") }
    if d20 <= d10 * 1.3 { bad.push("ratio") }
    if h3 <= h2 - 3.0 { bad.push("harmonics") }
    if r_long <= r_short * 1.5 { bad.push("release") }
    bad
}

#[test]
fn the_fet_style_does_what_it_claims() {
    println!("fet:");
    let bad = check(fet());
    assert!(bad.is_empty(), "fet fails: {bad:?}");
}

#[test]
fn the_check_catches_the_plain_style_with_the_same_times() {
    println!("plain:");
    let bad = check(CompParams { cap_db: 0.0, prog_rel_ms: 0.0, thd10: 0.0, ..fet() });
    assert!(bad.contains(&"thd curve") && bad.contains(&"release"), "planted failure not caught: {bad:?}");
}

#[test]
fn the_check_catches_the_second_harmonic_alone() {
    println!("second harmonic only:");
    let bad = check(CompParams { h3: 0.0, ..fet() });
    assert!(bad.contains(&"harmonics"), "planted failure not caught: {bad:?}");
}
