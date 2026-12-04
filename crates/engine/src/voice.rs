//! A voice stage from outside stream-mic (a voice changer, say), given to the engine by a program that embeds it
//! (`start_with`). It runs on the denoise thread right after denoise, so it gets the cleaned voice and every stage of
//! the chain works on what it made:
//!
//!   mic -> denoise -> [voice stage] -> de-plosive -> low cut -> EQ -> ... -> limiter
//!
//! stream-mic itself has none; without one nothing changes. The monitor still starts from the mic (the voice as the
//! speaker hears it, without the stage's delay) unless the settings' `monitor_send` puts what is sent in the
//! headphones.
//!
//! The program can also give the page a card of its own controls (`VoiceControls`, set in `Shared::voice_ctl`): the
//! page draws what `state` lists and posts the changes back as `{"voice_ctl": {key: value}}`. A stage can be swapped
//! for another while it runs: put it in `Shared::voice` and call `Shared::voice_changed` (or answer true from `set`);
//! the audio then makes its chain and denoise worker again for the new stage's latency, keeping its streams.

use std::sync::{Arc, Mutex};

/// 48 kHz mono, in place. `process` is called on the denoise thread, not the audio thread, so it may take a while,
/// but the samples it returns are due `latency` samples after they came in: a stage that works in blocks or waits
/// on another process keeps its own queue and counts the block and its slowest turn in `latency`. The engine's
/// slack covers the denoise thread's own hiccups, not a stage's.
pub trait VoiceStage: Send {
    /// Samples it delays the voice; read when the audio starts (and after `Shared::voice_changed`)
    fn latency(&self) -> usize;
    /// One block, any length up to 4096, in place: the same number of samples out as in
    fn process(&mut self, x: &mut [f32]);
    /// The audio starts (again): forget what came before
    fn reset(&mut self) {}
}

/// Kept by the engine for the life of the program: each start of the audio uses the same stage
pub type SharedVoice = Arc<Mutex<Box<dyn VoiceStage>>>;

/// The voice stage's controls on the page. `state` gives the card:
///
///   {"title": "...", "note": "...", "items": [{"key": "on", "label": "...", "kind": "switch", "value": true},
///     {"key": "pitch", "label": "...", "kind": "range", "min": -24, "max": 24, "step": 1, "unit": "...", "value": 0},
///     {"key": "mode", "label": "...", "kind": "choice", "options": [["a", "..."], ["b", "..."]], "value": "a"}]}
///
/// Labels and notes are the program's own (it chooses their language); an item may have a "note" under it.
pub trait VoiceControls: Send + Sync {
    fn state(&self) -> serde_json::Value;
    /// A change from the page. Ok(true): the stage in `Shared::voice` or its latency changed (`voice_changed`)
    fn set(&self, key: &str, v: &serde_json::Value) -> Result<bool, String>;
}
