//! Blame for a local review: who last changed the line under the
//! cursor (the header readout), and the commits behind one line (the
//! history panel). State and pure formatting live here; key handling
//! stays on `App`, rendering in `ui::blame`. Which side a row is blamed
//! on is `vcs::blame`'s rule.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use crate::events::AppEvent;
use crate::processor::view::{FlatLine, ViewLine};
use crate::vcs;
use crate::vcs::blame::Source;
use crate::vcs::model::{
    Blame, BlameCommit, ChangedFile, Comparison, DiffLine, FileStatus, LineCommit, Origin,
    RevisionId,
};

use super::picker::{ago, fit_summary};

/// Narrower than this, the header keeps to its path and diffstat.
const MIN_READOUT: usize = 16;

/// What a line in no commit reads — git's wording.
pub const NOT_COMMITTED: &str = "not committed yet";

/// Blame per file, computed on demand and kept until a revision it was
/// read at moves. A working-tree edit moves no revision: it only makes
/// the file's new side stale where the working tree is that side.
#[derive(Default)]
pub struct BlameState {
    /// The header readout is showing.
    pub on: bool,
    /// Bumped whenever the cache empties: a result from an older epoch
    /// was read at revisions that are no longer the ones on screen.
    epoch: u64,
    files: HashMap<PathBuf, Blame>,
    pending: HashSet<PathBuf>,
    /// Files edited since they were blamed. Their old side still
    /// holds; their new side waits for the next answer.
    stale: HashSet<PathBuf>,
    /// The tip of the work side as the last status scan saw it. `None`
    /// before the first, which therefore empties the cache once.
    tip: Option<RevisionId>,
    /// The newest history request; answers to older ones are dropped.
    history_seq: u64,
}

impl BlameState {
    /// Forget every blame: the comparison, its scope, or a revision one
    /// of its sides is read at changed.
    pub fn reset(&mut self) {
        self.files.clear();
        self.pending.clear();
        self.stale.clear();
        self.epoch += 1;
    }

    /// The tip of the work side as a status scan found it. Blame reads
    /// the new side there, so a tip that moved empties the cache.
    pub fn at_tip(&mut self, tip: Option<RevisionId>) {
        if self.tip != tip {
            self.tip = tip;
            self.reset();
        }
    }

    /// The working tree's copy of `path` changed: where it is the new
    /// side, the lines blamed there have moved.
    pub fn touch(&mut self, path: &Path) {
        if self.files.contains_key(path) || self.pending.contains(path) {
            self.stale.insert(path.to_path_buf());
        }
    }

    /// Claim `path` for a worker: the epoch to stamp its result with,
    /// or `None` when the file is blamed and current, or being blamed.
    pub fn begin(&mut self, path: &Path) -> Option<u64> {
        let current = self.files.contains_key(path) && !self.stale.contains(path);
        if current || !self.pending.insert(path.to_path_buf()) {
            return None;
        }
        self.stale.remove(path);
        Some(self.epoch)
    }

    /// A worker's answer; one from before the last reset is dropped.
    pub fn finish(&mut self, epoch: u64, path: PathBuf, blame: Blame) {
        if epoch != self.epoch {
            return;
        }
        self.pending.remove(&path);
        self.files.insert(path, blame);
    }

    pub fn next_history_seq(&mut self) -> u64 {
        self.history_seq += 1;
        self.history_seq
    }

    /// Is `path`'s new side older than its working-tree copy?
    fn rereading(&self, path: &Path) -> bool {
        self.stale.contains(path) || self.pending.contains(path)
    }
}

/// The line-history panel: the commits behind one line, newest first.
/// Enter reviews the commit under the cursor.
pub struct HistoryPicker {
    /// The line the list is the history of, e.g. `src/app/mod.rs:120`.
    pub title: String,
    pub steps: Vec<LineCommit>,
    /// The walk is still running; the list fills in when it lands.
    pub loading: bool,
    pub seq: u64,
    pub cursor: usize,
}

impl HistoryPicker {
    pub fn loading(title: String, seq: u64) -> HistoryPicker {
        HistoryPicker {
            title,
            steps: Vec::new(),
            loading: true,
            seq,
            cursor: 0,
        }
    }
}

/// What the code pane's header says about the row under the cursor.
#[derive(Debug, PartialEq, Eq)]
pub enum Readout<'a> {
    /// Nothing to say: the readout is off, the row is not a line of
    /// the diff, or blame does not reach it.
    Hidden,
    Loading,
    /// The line is in the working tree only.
    NotCommitted,
    Commit(&'a BlameCommit),
}

/// Whether any line of the file can be in a commit. An untracked file
/// has none, so nothing is read for it.
pub fn has_history(file: &ChangedFile) -> bool {
    file.status != FileStatus::Untracked
}

/// Did a revision either side is read at change between two
/// resolutions of the comparison (a rebase, the base moving on, a
/// scoped commit that vanished)? The tip of a live review is not in the
/// comparison: [`BlameState::at_tip`] watches that.
pub fn sides_moved(before: &Comparison, after: &Comparison) -> bool {
    before.ancestor != after.ancestor || before.work != after.work || before.scope != after.scope
}

/// The readout for `row` of `file`'s view.
pub fn readout<'a>(
    state: &'a BlameState,
    cmp: &Comparison,
    file: &ChangedFile,
    row: Option<FlatLine<'_>>,
) -> Readout<'a> {
    let Some(FlatLine::Line(ViewLine::Diff { line, .. })) = row else {
        return Readout::Hidden;
    };
    if !state.on {
        return Readout::Hidden;
    }
    let source = vcs::blame::source(cmp, file, line);
    if source == Source::NotCommitted {
        return Readout::NotCommitted;
    }
    let Some(blame) = state.files.get(&file.path) else {
        return Readout::Loading;
    };
    if matches!(source, Source::New(_)) && state.rereading(&file.path) {
        return Readout::Loading;
    }
    match vcs::blame::origin(blame, source) {
        Origin::Commit(index) => blame
            .commits
            .get(index as usize)
            .map_or(Readout::Hidden, Readout::Commit),
        Origin::NotCommitted => Readout::NotCommitted,
        Origin::Unknown => Readout::Hidden,
    }
}

/// `a1b2c3d · Author · 3d · subject` — a blamed line's readout. A
/// commit without a usable time has no age to show.
pub fn readout_text(commit: &BlameCommit, now: i64) -> String {
    let age = ago(now, commit.time);
    [
        commit.short_id.as_str(),
        commit.author.as_str(),
        age.as_str(),
        commit.summary.as_str(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ")
}

/// The readout clipped to the header's free width, or nothing when the
/// room left would not even hold a commit id and an age.
pub fn fit_readout(text: &str, width: usize) -> Option<String> {
    (width >= MIN_READOUT).then(|| fit_summary(text, width))
}

/// One row of the history panel: id, age, author, subject.
pub fn history_row(step: &LineCommit, now: i64, width: usize) -> String {
    let commit = &step.commit;
    let row = format!(
        "{} {:>3}  {}  {}",
        commit.short_id,
        ago(now, commit.time),
        commit.author,
        commit.summary
    );
    fit_summary(&row, width)
}

/// Blame both sides of `file` off the main thread. The worker opens
/// its own repository handle and always answers — what cannot be
/// blamed comes back empty, so the readout never waits forever.
pub fn spawn_blame(
    tx: Sender<AppEvent>,
    root: PathBuf,
    cmp: Comparison,
    file: ChangedFile,
    epoch: u64,
) {
    std::thread::spawn(move || {
        let blame = vcs::detect(&root)
            .map(|vcs| vcs.blame(&cmp, &file))
            .unwrap_or_default();
        let _ = tx.send(AppEvent::BlameReady {
            epoch,
            path: file.path,
            blame,
        });
    });
}

/// Walk the history of diff row `line` off the main thread.
pub fn spawn_line_history(
    tx: Sender<AppEvent>,
    root: PathBuf,
    cmp: Comparison,
    file: ChangedFile,
    line: DiffLine,
    seq: u64,
) {
    std::thread::spawn(move || {
        let steps = match vcs::detect(&root) {
            Ok(vcs) => vcs.line_history(&cmp, &file, &line),
            Err(_) => Some(Vec::new()),
        };
        let _ = tx.send(AppEvent::LineHistoryReady { seq, steps });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::model::{LineKind, Scope};

    const NOW: i64 = 1_000_000_000;

    fn commit(summary: &str) -> BlameCommit {
        BlameCommit {
            id: RevisionId("a1b2c3d4e5".to_string()),
            short_id: "a1b2c3d".to_string(),
            author: "Ada".to_string(),
            time: NOW - 3 * 86400,
            summary: summary.to_string(),
        }
    }

    fn cmp(scope: Scope) -> Comparison {
        Comparison {
            base_label: "main".to_string(),
            ancestor: RevisionId("aaa".to_string()),
            work_label: "feature".to_string(),
            scope,
            work: None,
        }
    }

    fn file(status: FileStatus) -> ChangedFile {
        ChangedFile {
            status,
            path: PathBuf::from("src/lib.rs"),
            old_path: None,
        }
    }

    fn diff_row(old: Option<u32>, new: Option<u32>) -> ViewLine {
        ViewLine::diff(DiffLine {
            kind: match (old, new) {
                (Some(_), Some(_)) => LineKind::Context,
                (Some(_), None) => LineKind::Removed,
                _ => LineKind::Added,
            },
            old_lineno: old,
            new_lineno: new,
            content: String::new(),
        })
    }

    fn on() -> BlameState {
        BlameState {
            on: true,
            ..BlameState::default()
        }
    }

    /// The readout on, with `src/lib.rs` blamed. Old side: line 1 by
    /// "first", line 2 by "second". New side: line 1 by "third", line 2
    /// in no commit.
    fn blamed() -> BlameState {
        let mut state = on();
        let epoch = state.begin(Path::new("src/lib.rs")).unwrap();
        let blame = Blame {
            commits: vec![commit("first"), commit("second"), commit("third")],
            old: vec![Origin::Commit(0), Origin::Commit(1)],
            new: vec![Origin::Commit(2), Origin::NotCommitted],
        };
        state.finish(epoch, PathBuf::from("src/lib.rs"), blame);
        state
    }

    /// What the readout shows for `row` of a modified file, all changes
    /// in scope: a commit's subject, or the variant's name.
    fn shown(state: &BlameState, row: &ViewLine) -> String {
        let modified = file(FileStatus::Modified);
        let row = Some(FlatLine::Line(row));
        match readout(state, &cmp(Scope::All), &modified, row) {
            Readout::Commit(commit) => commit.summary.clone(),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn a_file_is_claimed_once_and_answered_once() {
        let mut state = BlameState::default();
        let path = Path::new("src/lib.rs");
        let epoch = state.begin(path).unwrap();
        // In flight: no second worker.
        assert_eq!(state.begin(path), None);
        state.finish(epoch, path.to_path_buf(), Blame::default());
        // Answered — "nothing to blame" included: never asked again.
        assert_eq!(state.begin(path), None);
    }

    #[test]
    fn an_answer_from_before_a_reset_is_dropped() {
        let mut state = on();
        let path = Path::new("src/lib.rs");
        let stale = state.begin(path).unwrap();
        state.reset();
        let blame = Blame {
            commits: vec![commit("stale")],
            old: vec![Origin::Commit(0)],
            new: Vec::new(),
        };
        state.finish(stale, path.to_path_buf(), blame);

        assert_eq!(shown(&state, &diff_row(Some(1), Some(1))), "Loading");
        // The reset freed the path: the next draw asks again.
        assert!(state.begin(path).is_some());
        // The toggle is the reviewer's, not the cache's.
        assert!(state.on);
    }

    #[test]
    fn the_readout_follows_the_row_under_the_cursor() {
        let state = blamed();
        // Unchanged and removed rows are blamed on the old side...
        assert_eq!(shown(&state, &diff_row(Some(1), Some(1))), "first");
        assert_eq!(shown(&state, &diff_row(Some(2), None)), "second");
        // ...an added row on the new side, where it names its commit
        // or is only in the working tree.
        assert_eq!(shown(&state, &diff_row(None, Some(1))), "third");
        assert_eq!(shown(&state, &diff_row(None, Some(2))), "NotCommitted");
        // A line blame does not reach says nothing, not the wrong thing.
        assert_eq!(shown(&state, &diff_row(Some(9), Some(9))), "Hidden");
        assert_eq!(shown(&state, &diff_row(None, Some(9))), "Hidden");
        assert_eq!(shown(&state, &ViewLine::Collapsed { count: 4 }), "Hidden");

        let (all, modified) = (cmp(Scope::All), file(FileStatus::Modified));
        let separator = readout(&state, &all, &modified, Some(FlatLine::Separator));
        assert_eq!(separator, Readout::Hidden);
        assert_eq!(readout(&state, &all, &modified, None), Readout::Hidden);
    }

    #[test]
    fn the_readout_is_hidden_when_off_and_waits_when_unanswered() {
        let row = diff_row(Some(1), Some(1));
        let mut state = blamed();
        state.on = false;
        assert_eq!(shown(&state, &row), "Hidden");

        let mut state = on();
        let epoch = state.begin(Path::new("src/lib.rs")).unwrap();
        assert_eq!(shown(&state, &row), "Loading");
        // A blame that could not be read stops the loading text.
        state.finish(epoch, PathBuf::from("src/lib.rs"), Blame::default());
        assert_eq!(shown(&state, &row), "Hidden");
    }

    #[test]
    fn a_line_in_no_commit_says_so_without_a_blame() {
        // Nothing is cached: these rows never wait for a worker.
        let state = on();
        let added = diff_row(None, Some(1));
        let row = || Some(FlatLine::Line(&added));
        let untracked = file(FileStatus::Untracked);
        assert!(!has_history(&untracked));
        assert_eq!(
            readout(&state, &cmp(Scope::All), &untracked, row()),
            Readout::NotCommitted
        );
        let modified = file(FileStatus::Modified);
        assert!(has_history(&modified));
        assert_eq!(
            readout(&state, &cmp(Scope::Uncommitted), &modified, row()),
            Readout::NotCommitted
        );
        // A file a branch commit added is blamed like any other.
        let new_file = file(FileStatus::Added);
        assert!(has_history(&new_file));
        assert_eq!(
            readout(&state, &cmp(Scope::All), &new_file, row()),
            Readout::Loading
        );
    }

    #[test]
    fn an_edited_file_reads_its_new_side_again() {
        let mut state = blamed();
        let path = Path::new("src/lib.rs");
        state.touch(path);
        // The old side did not move; the new side's lines did.
        assert_eq!(shown(&state, &diff_row(Some(1), Some(1))), "first");
        assert_eq!(shown(&state, &diff_row(None, Some(1))), "Loading");

        let epoch = state.begin(path).unwrap();
        assert_eq!(shown(&state, &diff_row(None, Some(1))), "Loading");
        // Edited again while the worker runs: its answer is already old.
        state.touch(path);
        let blame = Blame {
            commits: vec![commit("fourth")],
            old: Vec::new(),
            new: vec![Origin::Commit(0)],
        };
        state.finish(epoch, path.to_path_buf(), blame.clone());
        assert_eq!(shown(&state, &diff_row(None, Some(1))), "Loading");
        let epoch = state.begin(path).unwrap();
        state.finish(epoch, path.to_path_buf(), blame);
        assert_eq!(shown(&state, &diff_row(None, Some(1))), "fourth");
        assert_eq!(state.begin(path), None);

        // A file that was never blamed has nothing to go stale.
        let mut state = on();
        state.touch(path);
        assert!(state.begin(path).is_some());
    }

    #[test]
    fn a_moved_tip_empties_the_cache() {
        let tip = |rev: &str| Some(RevisionId(rev.to_string()));
        let row = diff_row(Some(1), Some(1));
        // The first scan names a tip nothing was checked against.
        let mut state = blamed();
        state.at_tip(tip("aaa"));
        assert_eq!(shown(&state, &row), "Loading");

        let mut state = blamed();
        state.tip = tip("aaa");
        state.at_tip(tip("aaa"));
        assert_eq!(shown(&state, &row), "first");
        state.at_tip(tip("bbb"));
        assert_eq!(shown(&state, &row), "Loading");
    }

    #[test]
    fn readout_text_reads_id_author_age_subject() {
        assert_eq!(
            readout_text(&commit("fix: the thing"), NOW),
            "a1b2c3d · Ada · 3d · fix: the thing"
        );
        // No usable time, no age — and no doubled separator.
        let timeless = BlameCommit {
            time: 0,
            ..commit("fix: the thing")
        };
        assert_eq!(
            readout_text(&timeless, NOW),
            "a1b2c3d · Ada · fix: the thing"
        );
    }

    #[test]
    fn the_readout_clips_to_the_free_width_or_gives_way() {
        let text = "a1b2c3d · Ada · 3d · fix: the thing";
        assert_eq!(fit_readout(text, 80).as_deref(), Some(text));
        assert_eq!(
            fit_readout(text, 20).as_deref(),
            Some("a1b2c3d · Ada · 3d …")
        );
        assert_eq!(fit_readout(text, 16).as_deref(), Some("a1b2c3d · Ada ·…"));
        assert_eq!(fit_readout(text, 15), None);
        assert_eq!(fit_readout(text, 0), None);
    }

    #[test]
    fn the_sides_move_with_the_ancestor_the_branch_or_the_scope() {
        let moved = |ancestor: &str, work: Option<&str>, scope: Scope| {
            let after = Comparison {
                ancestor: RevisionId(ancestor.to_string()),
                work: work.map(|rev| RevisionId(rev.to_string())),
                ..cmp(scope)
            };
            sides_moved(&cmp(Scope::All), &after)
        };
        assert!(!moved("aaa", None, Scope::All));
        assert!(moved("bbb", None, Scope::All));
        assert!(moved("aaa", Some("ccc"), Scope::All));
        assert!(moved("aaa", None, Scope::Committed));
    }

    #[test]
    fn a_history_row_aligns_the_age_and_clips_the_subject() {
        let step = LineCommit {
            commit: commit("fix: the thing"),
            message: "fix: the thing\n\nBecause.".to_string(),
            path: PathBuf::from("src/lib.rs"),
            lineno: 7,
        };
        assert_eq!(
            history_row(&step, NOW, 80),
            "a1b2c3d  3d  Ada  fix: the thing"
        );
        assert_eq!(history_row(&step, NOW, 22), "a1b2c3d  3d  Ada  fix…");
        let fresh = LineCommit {
            commit: BlameCommit {
                time: NOW - 30,
                ..commit("wip")
            },
            ..step
        };
        assert_eq!(history_row(&fresh, NOW, 80), "a1b2c3d now  Ada  wip");
    }
}
