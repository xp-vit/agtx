use super::*;

fn scratch() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("dictation.wav");
    std::fs::write(&wav, b"RIFF").unwrap();
    (dir, wav)
}

#[test]
fn a_command_that_prints_the_transcript_is_read_from_stdout() {
    let (dir, wav) = scratch();
    let text = run_command("echo hello world", &wav, dir.path()).unwrap();
    assert_eq!(text.trim(), "hello world");
}

/// openai-whisper writes `<name>.txt` into `--output_dir` and prints progress
/// to stdout; the file is the transcript.
#[test]
fn a_txt_beside_the_recording_wins_over_stdout() {
    let (dir, wav) = scratch();
    let text = run_command(
        "echo progress; printf 'from file' > {dir}/dictation.txt",
        &wav,
        dir.path(),
    )
    .unwrap();
    assert_eq!(text, "from file");
}

#[test]
fn placeholders_are_substituted_quoted() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("a b");
    std::fs::create_dir(&sub).unwrap();
    let wav = sub.join("dictation.wav");
    std::fs::write(&wav, b"RIFF").unwrap();
    let text = run_command("cat {wav}", &wav, &sub).unwrap();
    assert_eq!(text, "RIFF");
}

#[test]
fn a_failing_command_reports_its_last_stderr_line() {
    let (dir, wav) = scratch();
    let err = run_command(
        "echo first >&2; echo 'model not found' >&2; exit 3",
        &wav,
        dir.path(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("model not found"), "{err}");
}

#[test]
fn an_empty_command_is_refused() {
    let (dir, wav) = scratch();
    assert!(run_command("  ", &wav, dir.path()).is_err());
}

#[test]
fn normalize_joins_segments_and_drops_markers() {
    assert_eq!(
        normalize(" Fix the login bug.\n[BLANK_AUDIO]\n  Then add tests. "),
        "Fix the login bug. Then add tests."
    );
    assert_eq!(normalize("(silence) [MUSIC]"), "");
    // Ordinary bracketed words are speech and stay.
    assert_eq!(normalize("call [foo] now"), "call [foo] now");
}

#[test]
fn an_openai_shaped_body_yields_its_text() {
    assert_eq!(transcript_from_body(r#"{"text":"hello"}"#), "hello");
    assert_eq!(transcript_from_body("plain words"), "plain words");
    assert_eq!(transcript_from_body(r#"{"other":1}"#), "");
}

#[test]
fn an_unknown_backend_is_refused() {
    let (dir, wav) = scratch();
    let config = VoiceConfig {
        backend: "telepathy".into(),
        ..VoiceConfig::default()
    };
    let clip = Clip {
        dir: dir.path().join("owned"),
        wav,
        duration: std::time::Duration::from_secs(1),
    };
    let err = transcribe(&config, &clip).unwrap_err();
    assert!(err.to_string().contains("telepathy"));
}

#[test]
fn the_http_backend_needs_a_url() {
    let (dir, wav) = scratch();
    let config = VoiceConfig {
        backend: "http".into(),
        ..VoiceConfig::default()
    };
    let clip = Clip {
        dir: dir.path().join("owned"),
        wav,
        duration: std::time::Duration::from_secs(1),
    };
    let err = transcribe(&config, &clip).unwrap_err();
    assert!(err.to_string().contains("voice.url"));
}

#[test]
fn a_missing_api_key_variable_is_named() {
    let (dir, wav) = scratch();
    let config = VoiceConfig {
        backend: "http".into(),
        url: "http://127.0.0.1:9/v1/audio/transcriptions".into(),
        api_key_env: "AGTX_TEST_SURELY_UNSET_KEY".into(),
        ..VoiceConfig::default()
    };
    let clip = Clip {
        dir: dir.path().join("owned"),
        wav,
        duration: std::time::Duration::from_secs(1),
    };
    let err = transcribe(&config, &clip).unwrap_err();
    assert!(err.to_string().contains("AGTX_TEST_SURELY_UNSET_KEY"));
}
