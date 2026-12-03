//! A voice stage from outside stream-mic (a voice changer, say), given to the engine by a program that embeds it
//! (`start_with`). It runs on the denoise thread right after denoise, so it gets the cleaned voice and every stage of
//! the chain works on what it made:
//!
//!   mic -> denoise -> [voice stage] -> de-plosive -> low cut -> EQ -> ... -> limiter
//!
//! stream-mic itself has none; without one nothing changes. The monitor still starts from the mic (the voice as the
//! speaker hears it, without the stage's delay) unless denoise is chosen for the headphones.

use std::sync::{Arc, Mutex};

/// 48 kHz mono, in place. `process` is called on the denoise thread, not the audio thread, so it may take a while,
/// but the samples it returns are due `latency` samples after they came in: a stage that works in blocks or waits
/// on another process keeps its own queue and counts the block and its slowest turn in `latency`. The engine's
/// slack covers the denoise thread's own hiccups, not a stage's.
pub trait VoiceStage: Send {
    /// Samples it delays the voice; read once when the audio starts, fixed while it runs
    fn latency(&self) -> usize;
    /// One block, any length up to 4096, in place: the same number of samples out as in
    fn process(&mut self, x: &mut [f32]);
    /// The audio starts (again): forget what came before
    fn reset(&mut self) {}
}

/// Kept by the engine for the life of the program: each start of the audio uses the same stage
pub type SharedVoice = Arc<Mutex<Box<dyn VoiceStage>>>;
