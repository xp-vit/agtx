use super::*;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Feed presses at the given offsets from a common start, collecting events.
fn feed(detector: &mut HoldDetector, start: Instant, offsets: &[u64]) -> Vec<HoldEvent> {
    offsets
        .iter()
        .map(|&o| detector.on_space(start + ms(o)))
        .collect()
}

#[test]
fn a_single_space_is_typed() {
    let mut d = HoldDetector::new();
    assert_eq!(d.on_space(Instant::now()), HoldEvent::Typed);
    assert!(!d.is_recording());
}

#[test]
fn a_fast_double_space_is_typed() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    assert_eq!(feed(&mut d, t, &[0, 60]), vec![HoldEvent::Typed; 2]);
    assert!(!d.is_recording());
}

#[test]
fn spaces_typed_slowly_never_start_a_recording() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    let events = feed(&mut d, t, &[0, 200, 400, 600, 800, 1000]);
    assert!(events.iter().all(|e| *e == HoldEvent::Typed));
}

/// The real shape of a hold: the press, the OS repeat delay, then repeats.
/// Every space typed before the hold was recognised is taken back, the first
/// press's included.
#[test]
fn a_held_space_starts_recording_and_takes_back_what_it_typed() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    let events = feed(&mut d, t, &[0, 500, 530, 560]);
    assert_eq!(
        events,
        vec![
            HoldEvent::Typed,
            HoldEvent::Typed,
            HoldEvent::Typed,
            HoldEvent::Start { remove_spaces: 3 },
        ]
    );
    assert!(d.is_recording());
}

#[test]
fn repeats_while_recording_are_swallowed() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    feed(&mut d, t, &[0, 30, 60]);
    assert_eq!(d.on_space(t + ms(90)), HoldEvent::Swallow);
    assert_eq!(d.on_space(t + ms(120)), HoldEvent::Swallow);
}

#[test]
fn another_key_breaks_the_run() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    feed(&mut d, t, &[0, 30]);
    d.on_other_key();
    assert_eq!(d.on_space(t + ms(60)), HoldEvent::Typed);
    assert!(!d.is_recording());
}

#[test]
fn a_space_typed_long_before_the_hold_is_kept() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    // One deliberate space, then a hold well after the streak gap.
    feed(&mut d, t, &[0]);
    let events = feed(&mut d, t, &[2000, 2500, 2530, 2560]);
    assert_eq!(events.last(), Some(&HoldEvent::Start { remove_spaces: 3 }));
}

#[test]
fn release_is_the_repeats_stopping() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    feed(&mut d, t, &[0, 30, 60, 90]);
    assert!(!d.released(t + ms(90) + RELEASE_GAP));
    assert!(d.released(t + ms(91) + RELEASE_GAP));
}

#[test]
fn nothing_is_released_when_nothing_is_recording() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    feed(&mut d, t, &[0]);
    assert!(!d.released(t + Duration::from_secs(10)));
}

#[test]
fn reset_forgets_the_recording() {
    let mut d = HoldDetector::new();
    let t = Instant::now();
    feed(&mut d, t, &[0, 30, 60]);
    d.reset();
    assert!(!d.is_recording());
    assert_eq!(d.on_space(t + ms(90)), HoldEvent::Typed);
}
