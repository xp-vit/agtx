//! The `F` overlay: fetch every repository on the board and fast-forward its
//! base branch, when that is safe.
//!
//! The git half is [`crate::git::sync_repo`]; this is the run around it — one
//! thread per repository, results back over a channel, one row per repository
//! the overlay draws. Kept out of `app.rs` so the state and its labels can be
//! tested without an `App`.

use crate::git::SyncOutcome;
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::mpsc;

/// One repository to sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncTarget {
    /// What the row is labelled with.
    pub name: String,
    pub root: PathBuf,
    /// The local branch to fast-forward.
    pub base: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncRowState {
    Running,
    Done(SyncOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRow {
    pub name: String,
    pub base: String,
    pub state: SyncRowState,
}

/// How a row should be coloured. The renderer maps it onto the theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelTone {
    /// Still running.
    Pending,
    /// The base branch moved.
    Updated,
    /// Nothing to do.
    Quiet,
    /// Fetched, base left alone — the user may want to act.
    Attention,
    /// The fetch failed.
    Error,
}

/// A run in progress or finished.
///
/// Closing the overlay while it runs only hides it (`visible`): the threads
/// keep going, [`pump`](Self::pump) keeps draining, and `F` shows it again.
pub struct SyncPopup {
    pub rows: Vec<SyncRow>,
    pub visible: bool,
    /// Index of the first row shown. A workspace can hold more repositories
    /// than a terminal has lines; the renderer clamps it to `max_scroll`.
    pub scroll: usize,
    /// The largest `scroll` the last frame could use, written by the renderer
    /// (it alone knows the height) and read by the key handler, so an offset
    /// past the last screenful never looks like a dead key.
    pub max_scroll: Cell<usize>,
    rx: Option<mpsc::Receiver<(usize, SyncOutcome)>>,
}

/// How many rows have each outcome.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Counts {
    running: usize,
    updated: usize,
    current: usize,
    fetched: usize,
    skipped: usize,
    failed: usize,
}

impl Counts {
    /// The finished kinds worth naming, in display order, zeros dropped.
    fn parts(&self) -> Vec<String> {
        [
            (self.updated, "updated"),
            (self.current, "up to date"),
            (self.fetched, "fetched only"),
            (self.skipped, "skipped"),
            (self.failed, "failed"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect()
    }
}

/// Which rows a window of `visible` lines shows, scrolled to `scroll`.
///
/// Returns `(first, end, max_scroll)`: rows `first..end` are drawn, `scroll`
/// clamped to `max_scroll` so the last screenful is the furthest one can go.
pub fn row_window(total: usize, visible: usize, scroll: usize) -> (usize, usize, usize) {
    let visible = visible.max(1);
    let max_scroll = total.saturating_sub(visible);
    let first = scroll.min(max_scroll);
    (first, (first + visible).min(total), max_scroll)
}

impl SyncPopup {
    /// Start a run: one thread per target, each reporting its row index.
    pub fn start(targets: Vec<SyncTarget>) -> Self {
        let (tx, rx) = mpsc::channel();
        let rows = targets
            .iter()
            .map(|t| SyncRow {
                name: t.name.clone(),
                base: t.base.clone(),
                state: SyncRowState::Running,
            })
            .collect();
        for (i, target) in targets.into_iter().enumerate() {
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("agtx-repo-sync".to_string())
                .spawn(move || {
                    let outcome = crate::git::sync_repo(&target.root, &target.base)
                        .unwrap_or_else(|e| SyncOutcome::Failed(e.to_string()));
                    let _ = tx.send((i, outcome));
                })
                .ok();
        }
        Self::with_receiver(rows, rx)
    }

    /// A popup fed by a channel the caller owns — `start` without threads.
    pub fn with_receiver(rows: Vec<SyncRow>, rx: mpsc::Receiver<(usize, SyncOutcome)>) -> Self {
        let mut popup = Self {
            rows,
            visible: true,
            scroll: 0,
            max_scroll: Cell::new(0),
            rx: Some(rx),
        };
        // A run with nothing to do is finished before it starts.
        if popup.finished() {
            popup.rx = None;
        }
        popup
    }

    /// Drain whatever results have arrived. True when a row changed.
    ///
    /// A thread that could not be spawned, or died, never reports: once every
    /// sender is gone the rows still `Running` are marked failed rather than
    /// left spinning forever.
    pub fn pump(&mut self) -> bool {
        let Some(rx) = self.rx.as_ref() else {
            return false;
        };
        let mut changed = false;
        loop {
            match rx.try_recv() {
                Ok((i, outcome)) => {
                    if let Some(row) = self.rows.get_mut(i) {
                        row.state = SyncRowState::Done(outcome);
                        changed = true;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    for row in &mut self.rows {
                        if row.state == SyncRowState::Running {
                            row.state = SyncRowState::Done(SyncOutcome::Failed(
                                "sync thread ended without a result".to_string(),
                            ));
                            changed = true;
                        }
                    }
                    break;
                }
            }
        }
        if self.finished() {
            self.rx = None;
        }
        changed
    }

    pub fn finished(&self) -> bool {
        self.rows.iter().all(|r| r.state != SyncRowState::Running)
    }

    fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for row in &self.rows {
            match &row.state {
                SyncRowState::Running => c.running += 1,
                SyncRowState::Done(SyncOutcome::FastForwarded(_)) => c.updated += 1,
                SyncRowState::Done(SyncOutcome::UpToDate) => c.current += 1,
                SyncRowState::Done(SyncOutcome::FetchedOnly(_)) => c.fetched += 1,
                SyncRowState::Done(SyncOutcome::Skipped(_)) => c.skipped += 1,
                SyncRowState::Done(SyncOutcome::Failed(_)) => c.failed += 1,
            }
        }
        c
    }

    /// The overlay's first line: how far the run is and what it found, so the
    /// state is readable however few rows fit on screen.
    pub fn progress(&self) -> String {
        let c = self.counts();
        let total = self.rows.len();
        let mut line = format!("{}/{total} done", total - c.running);
        for part in c.parts() {
            line.push_str(" \u{b7} ");
            line.push_str(&part);
        }
        line
    }

    /// One line for when the run finished with the overlay hidden.
    pub fn summary(&self) -> String {
        format!("Sync: {} — F for details", self.counts().parts().join(", "))
    }
}

/// The status text for a row, and how to colour it.
pub fn row_label(state: &SyncRowState) -> (String, LabelTone) {
    match state {
        SyncRowState::Running => ("fetching…".to_string(), LabelTone::Pending),
        SyncRowState::Done(o) => outcome_label(o),
    }
}

pub fn outcome_label(outcome: &SyncOutcome) -> (String, LabelTone) {
    match outcome {
        SyncOutcome::UpToDate => ("\u{2713} up to date".to_string(), LabelTone::Quiet),
        SyncOutcome::FastForwarded(n) => (
            format!("\u{2193} {n} commit{}", if *n == 1 { "" } else { "s" }),
            LabelTone::Updated,
        ),
        SyncOutcome::FetchedOnly(reason) => {
            (format!("fetched only — {reason}"), LabelTone::Attention)
        }
        SyncOutcome::Skipped(reason) => (format!("skipped — {reason}"), LabelTone::Quiet),
        SyncOutcome::Failed(err) => (format!("\u{2717} {err}"), LabelTone::Error),
    }
}

#[cfg(test)]
#[path = "sync_tests.rs"]
mod tests;
