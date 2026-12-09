use super::*;

fn rows(names: &[&str]) -> Vec<SyncRow> {
    names
        .iter()
        .map(|n| SyncRow {
            name: n.to_string(),
            base: "main".to_string(),
            state: SyncRowState::Running,
        })
        .collect()
}

#[test]
fn pump_fills_rows_by_index_in_any_order() {
    let (tx, rx) = mpsc::channel();
    let mut popup = SyncPopup::with_receiver(rows(&["a", "b"]), rx);
    assert!(!popup.pump());
    assert!(!popup.finished());

    tx.send((1, SyncOutcome::UpToDate)).unwrap();
    assert!(popup.pump());
    assert_eq!(popup.rows[0].state, SyncRowState::Running);
    assert_eq!(popup.rows[1].state, SyncRowState::Done(SyncOutcome::UpToDate));

    tx.send((0, SyncOutcome::FastForwarded(2))).unwrap();
    assert!(popup.pump());
    assert!(popup.finished());
    assert!(!popup.pump());
}

#[test]
fn a_dropped_sender_fails_the_rows_still_running() {
    let (tx, rx) = mpsc::channel();
    let mut popup = SyncPopup::with_receiver(rows(&["a", "b"]), rx);
    tx.send((0, SyncOutcome::UpToDate)).unwrap();
    drop(tx);
    assert!(popup.pump());
    assert!(popup.finished());
    assert!(matches!(
        popup.rows[1].state,
        SyncRowState::Done(SyncOutcome::Failed(_))
    ));
    assert_eq!(popup.rows[0].state, SyncRowState::Done(SyncOutcome::UpToDate));
}

#[test]
fn an_empty_run_is_finished() {
    let (_tx, rx) = mpsc::channel();
    let popup = SyncPopup::with_receiver(Vec::new(), rx);
    assert!(popup.finished());
}

#[test]
fn an_out_of_range_index_is_ignored() {
    let (tx, rx) = mpsc::channel();
    let mut popup = SyncPopup::with_receiver(rows(&["a"]), rx);
    tx.send((7, SyncOutcome::UpToDate)).unwrap();
    assert!(!popup.pump());
    assert!(!popup.finished());
}

#[test]
fn labels_say_what_happened() {
    assert_eq!(
        outcome_label(&SyncOutcome::FastForwarded(1)),
        ("\u{2193} 1 commit".to_string(), LabelTone::Updated)
    );
    assert_eq!(
        outcome_label(&SyncOutcome::FastForwarded(3)).0,
        "\u{2193} 3 commits"
    );
    assert_eq!(outcome_label(&SyncOutcome::UpToDate).1, LabelTone::Quiet);
    let (text, tone) = outcome_label(&SyncOutcome::FetchedOnly("diverged".into()));
    assert!(text.contains("diverged"));
    assert_eq!(tone, LabelTone::Attention);
    assert_eq!(
        outcome_label(&SyncOutcome::Failed("no route".into())).1,
        LabelTone::Error
    );
    assert_eq!(row_label(&SyncRowState::Running).1, LabelTone::Pending);
}

#[test]
fn summary_counts_each_kind() {
    let (tx, rx) = mpsc::channel();
    let mut popup = SyncPopup::with_receiver(rows(&["a", "b", "c"]), rx);
    tx.send((0, SyncOutcome::FastForwarded(1))).unwrap();
    tx.send((1, SyncOutcome::FastForwarded(4))).unwrap();
    tx.send((2, SyncOutcome::Failed("x".into()))).unwrap();
    popup.pump();
    assert_eq!(popup.summary(), "Sync: 2 updated, 1 failed — F for details");
}
