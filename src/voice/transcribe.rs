//! Audio to text: a local command, or an OpenAI-compatible endpoint.
//!
//! The `command` backend covers anything that can be run — the openai-whisper
//! CLI, whisper.cpp's `whisper-cli`, faster-whisper, or a script around a cloud
//! API. The `http` backend speaks `/v1/audio/transcriptions`, which OpenAI,
//! Groq and whisper.cpp's `whisper-server` all serve; a long-running local
//! server is how dictation avoids loading a model for every recording.

use super::recorder::Clip;
use crate::config::{VoiceConfig, VOICE_BACKEND_COMMAND, VOICE_BACKEND_HTTP};
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub fn transcribe(config: &VoiceConfig, clip: &Clip) -> Result<String> {
    let raw = match config.backend.trim() {
        "" | VOICE_BACKEND_COMMAND => run_command(&config.command, &clip.wav, &clip.dir)?,
        VOICE_BACKEND_HTTP => post(config, &clip.wav)?,
        other => bail!("Unknown voice.backend \"{other}\": use \"command\" or \"http\"."),
    };
    Ok(normalize(&raw))
}

/// Run the `command` template. The transcript is the `.txt` the program wrote
/// next to the recording, if it wrote one, else whatever it printed.
pub fn run_command(template: &str, wav: &Path, dir: &Path) -> Result<String> {
    if template.trim().is_empty() {
        bail!("voice.command is empty.");
    }
    let script = template
        .replace("{wav}", &crate::tmux::single_quote(&wav.to_string_lossy()))
        .replace("{dir}", &crate::tmux::single_quote(&dir.to_string_lossy()));
    let output = Command::new("sh")
        .arg("-c")
        .arg(&script)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .context("Failed to run voice.command")?;
    if !output.status.success() {
        bail!(
            "voice.command failed: {}",
            last_line(&String::from_utf8_lossy(&output.stderr))
                .unwrap_or_else(|| output.status.to_string())
        );
    }

    let written = wav.with_extension("txt");
    if written.exists() {
        return std::fs::read_to_string(&written)
            .with_context(|| format!("Failed to read {}", written.display()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// POST the recording with `curl`. The bearer token goes to curl on stdin
/// (`-H @-`), never in argv, where any user on the machine could read it.
fn post(config: &VoiceConfig, wav: &Path) -> Result<String> {
    let url = config.url.trim();
    if url.is_empty() {
        bail!("voice.url is empty; the http backend needs an endpoint.");
    }
    let token = match config.api_key_env.trim() {
        "" => None,
        var => Some(
            std::env::var(var)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .with_context(|| format!("${var} (voice.api_key_env) is not set."))?,
        ),
    };

    let mut cmd = Command::new("curl");
    cmd.args(["-sS", "--fail-with-body", "--max-time", "120"])
        .arg("-F")
        .arg(format!("file=@{};type=audio/wav", wav.to_string_lossy()))
        .args(["-F", "response_format=json"]);
    if !config.model.trim().is_empty() {
        // `--form-string`: a value starting with `@` or `<` is not a file to read.
        cmd.arg("--form-string")
            .arg(format!("model={}", config.model.trim()));
    }
    if token.is_some() {
        cmd.args(["-H", "@-"]);
    }
    cmd.arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("Failed to run curl")?;
    {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        if let Some(token) = token {
            stdin.write_all(format!("Authorization: Bearer {}\n", token.trim()).as_bytes())?;
        }
    }
    let output = child.wait_with_output().context("curl did not finish")?;
    let body = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let why = last_line(&body)
            .or_else(|| last_line(&String::from_utf8_lossy(&output.stderr)))
            .unwrap_or_else(|| output.status.to_string());
        bail!("Transcription request failed: {why}");
    }
    Ok(transcript_from_body(&body))
}

/// `{"text": "..."}` is the OpenAI shape; a server answering in plain text is
/// taken at its word.
pub fn transcript_from_body(body: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(json) => json
            .get("text")
            .and_then(|t| t.as_str())
            .map(str::to_string)
            .unwrap_or_default(),
        Err(_) => body.to_string(),
    }
}

/// One line of words: whisper breaks its output into segments and marks
/// silence as `[BLANK_AUDIO]`, and neither belongs in a title or a prompt.
pub fn normalize(raw: &str) -> String {
    raw.split_whitespace()
        .filter(|word| !is_annotation(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whisper's non-speech markers: `[BLANK_AUDIO]`, `[MUSIC]`, `(silence)`.
fn is_annotation(word: &str) -> bool {
    let inner = word
        .strip_prefix('[')
        .and_then(|w| w.strip_suffix(']'))
        .or_else(|| word.strip_prefix('(').and_then(|w| w.strip_suffix(')')));
    inner.is_some_and(|w| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphabetic() || c == '_' || c == ' ')
            && (w.chars().all(|c| !c.is_ascii_lowercase()) || w == "silence")
    })
}

fn last_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
#[path = "transcribe_tests.rs"]
mod tests;
