//! The microphone, as a child process.
//!
//! A recorder program rather than an audio crate, the way `curl` stands in
//! for an HTTP client: no audio libraries in every build, and the recorder the
//! desktop already uses for its own sound server.
//!
//! A recorder is stopped with SIGINT, not killed: that is what makes it write
//! the WAV header's final length. SIGKILL follows only if it does not exit.

use crate::config::VoiceConfig;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Recorders tried, in order, when the config names none. PipeWire first: it
/// is what current Linux desktops run, and `parecord`/`arecord` go through a
/// compatibility layer there.
pub const KNOWN_RECORDERS: &[&str] = &["pw-record", "parecord", "arecord", "ffmpeg"];

/// Whisper's native rate; anything else is resampled before it is used.
const SAMPLE_RATE: u32 = 16_000;

/// How long a recorder gets to finalise its file after SIGINT.
const STOP_GRACE: Duration = Duration::from_millis(1500);

/// Shorter than this is a slip of the finger, not speech: transcribing it
/// costs a whisper start-up and returns noise.
const MIN_SPEECH: Duration = Duration::from_millis(300);

/// The argv for a known recorder writing to `wav`.
pub fn recorder_args(name: &str, wav: &Path) -> Option<Vec<String>> {
    let wav = wav.to_string_lossy().into_owned();
    let rate = SAMPLE_RATE.to_string();
    let args: Vec<String> = match name {
        "pw-record" => vec![
            "--rate".into(),
            rate,
            "--channels".into(),
            "1".into(),
            "--format".into(),
            "s16".into(),
            wav,
        ],
        "parecord" => vec![
            format!("--rate={rate}"),
            "--channels=1".into(),
            "--format=s16le".into(),
            "--file-format=wav".into(),
            wav,
        ],
        "arecord" => vec![
            "-q".into(),
            "-f".into(),
            "S16_LE".into(),
            "-r".into(),
            rate,
            "-c".into(),
            "1".into(),
            "-t".into(),
            "wav".into(),
            wav,
        ],
        "ffmpeg" => {
            let (format, input) = if cfg!(target_os = "macos") {
                ("avfoundation", ":0")
            } else {
                ("pulse", "default")
            };
            vec![
                "-loglevel".into(),
                "quiet".into(),
                "-f".into(),
                format.into(),
                "-i".into(),
                input.into(),
                "-ac".into(),
                "1".into(),
                "-ar".into(),
                rate,
                "-y".into(),
                wav,
            ]
        }
        _ => return None,
    };
    Some(args)
}

/// The first known recorder `is_installed` accepts.
pub fn detect_recorder(is_installed: impl Fn(&str) -> bool) -> Option<&'static str> {
    KNOWN_RECORDERS.iter().copied().find(|r| is_installed(r))
}

/// The command that records into `wav`, as configured.
///
/// Empty config: the first installed known recorder. A known name: that one.
/// Anything containing `{wav}`: a shell template, run with `exec` so SIGINT
/// reaches the recorder rather than the shell around it.
pub fn recorder_command(configured: &str, wav: &Path) -> Result<Command> {
    let configured = configured.trim();
    if configured.contains("{wav}") {
        let script =
            configured.replace("{wav}", &crate::tmux::single_quote(&wav.to_string_lossy()));
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!("exec {script}"));
        return Ok(cmd);
    }
    let name = if configured.is_empty() {
        detect_recorder(|r| which::which(r).is_ok()).with_context(|| {
            format!(
                "No recorder found. Install one of {} or set voice.recorder.",
                KNOWN_RECORDERS.join(", ")
            )
        })?
    } else {
        configured
    };
    let Some(args) = recorder_args(name, wav) else {
        bail!(
            "Unknown recorder \"{name}\". Use one of {}, or a command containing {{wav}}.",
            KNOWN_RECORDERS.join(", ")
        );
    };
    let mut cmd = Command::new(name);
    cmd.args(args);
    Ok(cmd)
}

/// A private scratch directory for one recording: the audio is the user's
/// voice, so it is not left world-readable in `/tmp`.
fn scratch_dir() -> Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("agtx-voice-{}-{n}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .with_context(|| format!("Failed to create {}", dir.display()))?;
    Ok(dir)
}

/// A recorder running. Dropping it stops the recorder and deletes the audio,
/// so no exit path leaves a microphone open.
pub struct Recording {
    child: Option<Child>,
    clip: Option<Clip>,
    started: Instant,
}

impl Recording {
    pub fn start(config: &VoiceConfig) -> Result<Self> {
        let dir = scratch_dir()?;
        let wav = dir.join("dictation.wav");
        // The clip owns the directory from here on, so an error below still
        // removes it.
        let clip = Clip {
            dir,
            wav,
            duration: Duration::ZERO,
        };
        let child = recorder_command(&config.recorder, &clip.wav)?
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to start the recorder")?;
        Ok(Self {
            child: Some(child),
            clip: Some(clip),
            started: Instant::now(),
        })
    }

    /// Stop recording, keeping the audio.
    pub fn stop(mut self) -> Result<Clip> {
        let duration = self.started.elapsed();
        if let Some(child) = self.child.take() {
            interrupt_and_reap(child);
        }
        let mut clip = self
            .clip
            .take()
            .expect("a recording owns its clip until stopped");
        clip.duration = duration;
        if !clip.wav.exists() {
            bail!("The recorder wrote no audio. Check voice.recorder and the microphone.");
        }
        Ok(clip)
    }

    /// Stop recording and discard the audio.
    pub fn cancel(self) {
        // Drop does both.
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// SIGINT, a grace period to finalise the file, then SIGKILL.
fn interrupt_and_reap(mut child: Child) {
    let _ = Command::new("kill")
        .arg("-INT")
        .arg(child.id().to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// A finished recording. Dropping it deletes the audio.
pub struct Clip {
    pub dir: PathBuf,
    pub wav: PathBuf,
    pub duration: Duration,
}

impl Clip {
    pub fn is_too_short(&self) -> bool {
        self.duration < MIN_SPEECH
    }
}

impl Drop for Clip {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
#[path = "recorder_tests.rs"]
mod tests;
