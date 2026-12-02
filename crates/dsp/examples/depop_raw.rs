//! The de-plosive stage on a raw mono f32 file at 48 kHz (for measuring against design/dsp/depop.md's numbers):
//!     depop_raw IN.f32 OUT.f32 [LAG_SAMPLES]
//! With a lag the stage cuts the input delayed by that much and detects on the input itself, as after denoise; the
//! output is written aligned back to the input (the lag and the FIR's delay taken off).
use stream_mic_dsp::depop::{Depop, DepopParams};
use stream_mic_dsp::Stage;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let bytes = std::fs::read(&a[1]).unwrap();
    let x: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
    let lag: usize = a.get(3).map(|s| s.parse().unwrap()).unwrap_or(0);
    let mut d = Depop::new(DepopParams::default());
    d.prepare(48000.0, 480);
    d.set_lag(lag);
    let delay = d.latency();
    let pad: Vec<f32> = x.iter().copied().chain(std::iter::repeat(0.0).take(lag + delay)).collect();
    let delayed: Vec<f32> = std::iter::repeat(0.0).take(lag).chain(pad.iter().copied()).take(pad.len()).collect();
    let mut y = delayed.clone();
    for (dt, yb) in pad.chunks(480).zip(y.chunks_mut(480)) {
        d.process_from(Some(dt), yb);
    }
    let out: Vec<u8> = y[lag + delay..lag + delay + x.len()].iter().flat_map(|v| v.to_le_bytes()).collect();
    std::fs::write(&a[2], out).unwrap();
}
