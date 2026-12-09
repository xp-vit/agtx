//! Dictation into the task wizard's title and prompt.
//!
//! Three parts, each usable on its own:
//!
//! - [`hold`] — tells "Space is being held" from "Space is being typed", from
//!   key presses alone. Pure, no IO.
//! - [`recorder`] — a recorder child process writing a 16 kHz mono WAV.
//! - [`transcribe`] — turns that WAV into text, by running a local command
//!   (the openai-whisper CLI by default) or by posting it to an
//!   OpenAI-compatible endpoint with `curl`.
//!
//! The app holds a [`VoiceEngine`] rather than calling the recorder directly,
//! so tests can stand in for the microphone.
//!
//! There is no Claude backend: Claude Code's own dictation lives inside its
//! TUI behind a private endpoint, and the Anthropic API offers no speech-to-text
//! to call instead.

pub mod hold;
pub mod recorder;
pub mod transcribe;

use crate::config::VoiceConfig;
use anyhow::Result;

/// A recording in progress.
pub trait ActiveRecording: Send {
    /// Stop recording and transcribe what was heard. Blocks for as long as the
    /// backend takes, so callers run it on a thread of its own.
    fn finish(self: Box<Self>, config: &VoiceConfig) -> Result<String>;
    /// Stop and throw the audio away.
    fn cancel(self: Box<Self>);
}

/// Starts recordings.
pub trait VoiceEngine: Send + Sync {
    fn start(&self, config: &VoiceConfig) -> Result<Box<dyn ActiveRecording>>;
}

/// The engine backed by a real recorder process and a real transcriber.
pub struct SystemVoice;

impl VoiceEngine for SystemVoice {
    fn start(&self, config: &VoiceConfig) -> Result<Box<dyn ActiveRecording>> {
        Ok(Box::new(recorder::Recording::start(config)?))
    }
}

impl ActiveRecording for recorder::Recording {
    fn finish(self: Box<Self>, config: &VoiceConfig) -> Result<String> {
        let clip = (*self).stop()?;
        if clip.is_too_short() {
            return Ok(String::new());
        }
        transcribe::transcribe(config, &clip)
    }

    fn cancel(self: Box<Self>) {
        (*self).cancel();
    }
}
