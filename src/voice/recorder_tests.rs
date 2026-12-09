use super::*;

#[test]
fn detection_takes_the_first_installed_recorder_in_order() {
    assert_eq!(
        detect_recorder(|r| r == "arecord" || r == "parecord"),
        Some("parecord")
    );
    assert_eq!(detect_recorder(|_| true), Some("pw-record"));
    assert_eq!(detect_recorder(|_| false), None);
}

#[test]
fn every_known_recorder_has_arguments_ending_in_the_file() {
    let wav = Path::new("/tmp/x/dictation.wav");
    for name in KNOWN_RECORDERS {
        let args = recorder_args(name, wav).unwrap_or_else(|| panic!("{name} has no args"));
        assert_eq!(
            args.last().map(String::as_str),
            Some("/tmp/x/dictation.wav")
        );
        assert!(
            args.iter().any(|a| a.contains("16000")),
            "{name} does not record at 16 kHz"
        );
    }
}

#[test]
fn an_unknown_recorder_name_is_refused() {
    let err = recorder_command("not-a-recorder", Path::new("/tmp/x.wav")).unwrap_err();
    assert!(err.to_string().contains("Unknown recorder"));
}

/// A template is run through `exec`, so SIGINT reaches the recorder and not
/// the shell; the path is quoted, so a space in it survives.
#[test]
fn a_template_recorder_is_execed_with_the_path_quoted() {
    let cmd = recorder_command("rec -q {wav}", Path::new("/tmp/a b/x.wav")).unwrap();
    assert_eq!(cmd.get_program(), "sh");
    let args: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(args, vec!["-c", "exec rec -q '/tmp/a b/x.wav'"]);
}

/// A recorder that writes a file and exits on SIGINT, as real ones do.
#[cfg(unix)]
#[test]
fn stop_interrupts_the_recorder_and_keeps_the_audio() {
    let config = VoiceConfig {
        recorder:
            "sh -c 'echo RIFF > \"$1\"; trap \"exit 0\" INT; while :; do sleep 0.01; done' sh {wav}"
                .to_string(),
        ..VoiceConfig::default()
    };
    let recording = Recording::start(&config).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let clip = recording.stop().unwrap();
    assert_eq!(std::fs::read_to_string(&clip.wav).unwrap().trim(), "RIFF");
    let dir = clip.dir.clone();
    drop(clip);
    assert!(!dir.exists(), "dropping a clip deletes its audio");
}

#[cfg(unix)]
#[test]
fn a_cancelled_recording_leaves_nothing_behind() {
    let config = VoiceConfig {
        recorder: "sh -c 'echo RIFF > \"$1\"; sleep 30' sh {wav}".to_string(),
        ..VoiceConfig::default()
    };
    let recording = Recording::start(&config).unwrap();
    let dir = recording.clip.as_ref().unwrap().dir.clone();
    std::thread::sleep(Duration::from_millis(100));
    recording.cancel();
    assert!(!dir.exists());
}
