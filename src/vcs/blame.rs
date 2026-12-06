//! Blame's rules, free of any repository: which side of a diff a row
//! is blamed on, and how a line is followed back through a diff. Pure:
//! providers supply the diffs and the blames.

use crate::vcs::model::{
    Blame, ChangedFile, Comparison, DiffLine, FileDiff, FileStatus, Hunk, LineKind, Origin, Scope,
};

/// How many commits a line's history lists before it stops.
pub const HISTORY_CAP: usize = 20;

/// What the new side of a file's diff is to blame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewSide {
    /// A committed revision: every line has a commit.
    Committed,
    /// The working tree: a line has a commit only where the uncommitted
    /// diff leaves it unchanged.
    Worktree,
    /// Nothing committed: an untracked file, or the uncommitted scope,
    /// whose added lines are by definition in no commit.
    NotCommitted,
}

/// Is the new side of the comparison the working tree, with committed
/// work under it? Then blame's answers move with every edit.
pub fn reads_worktree(cmp: &Comparison) -> bool {
    cmp.scope == Scope::All && cmp.work.is_none()
}

pub fn new_side(cmp: &Comparison, file: &ChangedFile) -> NewSide {
    if file.status == FileStatus::Untracked || cmp.scope == Scope::Uncommitted {
        NewSide::NotCommitted
    } else if reads_worktree(cmp) {
        NewSide::Worktree
    } else {
        NewSide::Committed
    }
}

/// Where a diff row's line is blamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// This line of the old side.
    Old(u32),
    /// This line of the new side.
    New(u32),
    /// Nowhere: the line is in no commit.
    NotCommitted,
}

/// The side a row is blamed on. Which commit introduced a line is a
/// fact of history, so the diff's anchor must not decide it: "added"
/// only says the line is missing from the old side. A removed row
/// exists on the old side alone and an unchanged row reads the same
/// either way, so both are blamed there; an added row is blamed on the
/// new side, where it names its commit like any other line.
pub fn source(cmp: &Comparison, file: &ChangedFile, line: &DiffLine) -> Source {
    match (line.old_lineno, line.new_lineno) {
        (Some(old), _) => Source::Old(old),
        (None, Some(new)) if new_side(cmp, file) != NewSide::NotCommitted => Source::New(new),
        _ => Source::NotCommitted,
    }
}

/// What `blame` knows about the line `source` names.
pub fn origin(blame: &Blame, source: Source) -> Origin {
    let (side, lineno) = match source {
        Source::Old(lineno) => (&blame.old, lineno),
        Source::New(lineno) => (&blame.new, lineno),
        Source::NotCommitted => return Origin::NotCommitted,
    };
    let known = lineno.checked_sub(1).and_then(|at| side.get(at as usize));
    known.copied().unwrap_or(Origin::Unknown)
}

/// Where a new-side line falls in a diff.
enum Place<'a> {
    /// Outside every hunk: unchanged, at this old-side line.
    Between(u32),
    /// At this index of a hunk's lines.
    In(&'a [DiffLine], usize),
}

fn place(diff: &FileDiff, new_lineno: u32) -> Option<Place<'_>> {
    let FileDiff::Text { hunks } = diff else {
        return None;
    };
    let mut shift = 0i64;
    for hunk in hunks {
        if let Some(at) = position(hunk, new_lineno) {
            return Some(Place::In(&hunk.lines, at));
        }
        if first_new(hunk).is_some_and(|first| first > new_lineno) {
            break;
        }
        shift += net(hunk);
    }
    u32::try_from(i64::from(new_lineno) - shift)
        .ok()
        .map(Place::Between)
}

/// The old-side line that new-side line `new_lineno` came from: the
/// line itself where the diff leaves it unchanged, else the line it
/// replaced. A changed line pairs by position with the removed run its
/// added run replaced, clamped to that run — the pairing the diff view
/// shows. `None` when the line has no predecessor: added where nothing
/// was removed, or not a text diff.
pub fn old_line(diff: &FileDiff, new_lineno: u32) -> Option<u32> {
    match place(diff, new_lineno)? {
        Place::Between(old) => Some(old),
        Place::In(lines, at) => paired(lines, at),
    }
}

/// The old-side line that new-side line `new_lineno` is, when the diff
/// leaves it unchanged. A changed line has none: the line it replaced
/// is another line.
pub fn unchanged_line(diff: &FileDiff, new_lineno: u32) -> Option<u32> {
    match place(diff, new_lineno)? {
        Place::Between(old) => Some(old),
        Place::In(lines, at) => lines[at].old_lineno,
    }
}

/// The new-side line numbers of the rows `diff` adds, ascending.
pub fn added_lines(diff: &FileDiff) -> Vec<u32> {
    let FileDiff::Text { hunks } = diff else {
        return Vec::new();
    };
    let lines = hunks.iter().flat_map(|hunk| &hunk.lines);
    lines
        .filter(|line| line.kind == LineKind::Added)
        .filter_map(|line| line.new_lineno)
        .collect()
}

/// The old side's origins carried across `diff` onto its `new_len`
/// new-side lines: an unchanged line keeps its origin, any other is in
/// no commit. Empty when `diff` is not text.
pub fn through(diff: &FileDiff, new_len: usize, old: &[Origin]) -> Vec<Origin> {
    if !matches!(diff, FileDiff::Text { .. }) {
        return Vec::new();
    }
    (1..=new_len as u32)
        .map(|new| match unchanged_line(diff, new) {
            Some(line) => old
                .get(line as usize - 1)
                .copied()
                .unwrap_or(Origin::Unknown),
            None => Origin::NotCommitted,
        })
        .collect()
}

fn position(hunk: &Hunk, new_lineno: u32) -> Option<usize> {
    hunk.lines
        .iter()
        .position(|line| line.new_lineno == Some(new_lineno))
}

fn first_new(hunk: &Hunk) -> Option<u32> {
    hunk.lines.iter().find_map(|line| line.new_lineno)
}

/// Lines the hunk adds, net of those it removes.
fn net(hunk: &Hunk) -> i64 {
    hunk.lines
        .iter()
        .map(|line| match line.kind {
            LineKind::Added => 1,
            LineKind::Removed => -1,
            LineKind::Context => 0,
        })
        .sum()
}

/// The old line for the hunk line at `at`.
fn paired(lines: &[DiffLine], at: usize) -> Option<u32> {
    if lines[at].kind == LineKind::Context {
        return lines[at].old_lineno;
    }
    let is = |kind| move |line: &&DiffLine| line.kind == kind;
    let above = &lines[..at];
    let nth = above.iter().rev().take_while(is(LineKind::Added)).count();
    let removed: Vec<&DiffLine> = above[..at - nth]
        .iter()
        .rev()
        .take_while(is(LineKind::Removed))
        .collect();
    // `removed` runs bottom-up; the run's `nth` line counts from its top.
    let index = removed.len().checked_sub(1)?.saturating_sub(nth);
    removed[index].old_lineno
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::vcs::model::RevisionId;

    fn line(kind: LineKind, old: Option<u32>, new: Option<u32>) -> DiffLine {
        DiffLine {
            kind,
            old_lineno: old,
            new_lineno: new,
            content: String::new(),
        }
    }

    fn context(old: u32, new: u32) -> DiffLine {
        line(LineKind::Context, Some(old), Some(new))
    }

    fn removed(old: u32) -> DiffLine {
        line(LineKind::Removed, Some(old), None)
    }

    fn added(new: u32) -> DiffLine {
        line(LineKind::Added, None, Some(new))
    }

    fn diff(hunks: Vec<Vec<DiffLine>>) -> FileDiff {
        FileDiff::Text {
            hunks: hunks
                .into_iter()
                .map(|lines| Hunk {
                    old_range: (0, 0),
                    new_range: (0, 0),
                    header: String::new(),
                    lines,
                })
                .collect(),
        }
    }

    /// Seven old lines become nine: line 3 is replaced by two lines,
    /// and one line is inserted after old line 5.
    fn two_hunks() -> FileDiff {
        diff(vec![
            vec![context(2, 2), removed(3), added(3), added(4), context(4, 5)],
            vec![context(5, 6), added(7), context(6, 8)],
        ])
    }

    #[test]
    fn only_an_unchanged_line_is_the_same_line_on_the_old_side() {
        let diff = two_hunks();
        assert_eq!(unchanged_line(&diff, 1), Some(1)); // above every hunk
        assert_eq!(unchanged_line(&diff, 5), Some(4)); // context inside a hunk
        assert_eq!(unchanged_line(&diff, 9), Some(7)); // below every hunk
        // A changed line replaced another line: it is not that line.
        assert_eq!(unchanged_line(&diff, 3), None);
        assert_eq!(unchanged_line(&diff, 7), None);
        assert_eq!(unchanged_line(&FileDiff::Binary, 1), None);
    }

    #[test]
    fn added_lines_are_the_new_side_of_added_rows() {
        assert_eq!(added_lines(&two_hunks()), [3, 4, 7]);
        assert!(added_lines(&diff(Vec::new())).is_empty());
        assert!(added_lines(&FileDiff::Binary).is_empty());
    }

    #[test]
    fn origins_cross_a_diff_on_unchanged_lines_only() {
        let old: Vec<Origin> = (0..7).map(Origin::Commit).collect();
        let new = through(&two_hunks(), 9, &old);
        let commit = Origin::Commit;
        assert_eq!(
            new,
            [
                commit(0),
                commit(1),
                Origin::NotCommitted, // replaced old line 3
                Origin::NotCommitted,
                commit(3),
                commit(4),
                Origin::NotCommitted, // inserted
                commit(5),
                commit(6),
            ]
        );
        // The old side has no blame — the file is not committed at all.
        let unblamed = through(&diff(vec![vec![added(1), added(2)]]), 2, &[]);
        assert_eq!(unblamed, [Origin::NotCommitted; 2]);
        // Unchanged, but blame does not reach the line: say nothing.
        assert_eq!(through(&diff(Vec::new()), 1, &[]), [Origin::Unknown]);
        assert!(through(&FileDiff::Binary, 3, &old).is_empty());
    }

    fn cmp(scope: Scope, work: Option<&str>) -> Comparison {
        Comparison {
            base_label: "main".to_string(),
            ancestor: RevisionId("aaa".to_string()),
            work_label: "feature".to_string(),
            scope,
            work: work.map(|rev| RevisionId(rev.to_string())),
        }
    }

    fn file(status: FileStatus) -> ChangedFile {
        ChangedFile {
            status,
            path: PathBuf::from("src/lib.rs"),
            old_path: None,
        }
    }

    #[test]
    fn the_new_side_is_committed_unless_it_is_the_working_tree() {
        let modified = file(FileStatus::Modified);
        let side = |scope, work| new_side(&cmp(scope, work), &modified);
        assert_eq!(side(Scope::All, None), NewSide::Worktree);
        // A branch reviewed off the board ends at its tip.
        assert_eq!(side(Scope::All, Some("bbb")), NewSide::Committed);
        assert_eq!(side(Scope::Committed, None), NewSide::Committed);
        let commit = Scope::Commit(RevisionId("ccc".to_string()));
        assert_eq!(side(commit, None), NewSide::Committed);
        assert_eq!(side(Scope::Uncommitted, None), NewSide::NotCommitted);
        // A file's status is relative to the anchor too: one a branch
        // commit added has committed lines like any other...
        let added = new_side(&cmp(Scope::All, None), &file(FileStatus::Added));
        assert_eq!(added, NewSide::Worktree);
        // ...and only an untracked one is in no commit at all.
        let untracked = new_side(&cmp(Scope::All, None), &file(FileStatus::Untracked));
        assert_eq!(untracked, NewSide::NotCommitted);
    }

    #[test]
    fn a_row_is_blamed_on_its_own_side_whatever_the_scope() {
        let modified = file(FileStatus::Modified);
        let commit = Scope::Commit(RevisionId("ccc".to_string()));
        for scope in [Scope::All, Scope::Committed, Scope::Uncommitted, commit] {
            let cmp = cmp(scope, None);
            let at = |line: DiffLine| source(&cmp, &modified, &line);
            assert_eq!(at(removed(4)), Source::Old(4));
            assert_eq!(at(context(4, 6)), Source::Old(4));
            let new = match cmp.scope {
                Scope::Uncommitted => Source::NotCommitted,
                _ => Source::New(6),
            };
            assert_eq!(at(added(6)), new);
        }
        let untracked = file(FileStatus::Untracked);
        let row = source(&cmp(Scope::All, None), &untracked, &added(1));
        assert_eq!(row, Source::NotCommitted);
    }

    #[test]
    fn an_origin_is_read_on_the_side_its_source_names() {
        let blame = Blame {
            commits: Vec::new(),
            old: vec![Origin::Commit(0), Origin::Commit(1)],
            new: vec![Origin::Commit(2), Origin::NotCommitted],
        };
        assert_eq!(origin(&blame, Source::Old(2)), Origin::Commit(1));
        assert_eq!(origin(&blame, Source::New(1)), Origin::Commit(2));
        assert_eq!(origin(&blame, Source::New(2)), Origin::NotCommitted);
        assert_eq!(origin(&blame, Source::NotCommitted), Origin::NotCommitted);
        // Past what blame read, or no line at all: nothing is known.
        assert_eq!(origin(&blame, Source::Old(3)), Origin::Unknown);
        assert_eq!(origin(&blame, Source::New(0)), Origin::Unknown);
    }

    #[test]
    fn an_unchanged_line_shifts_by_the_changes_above_it() {
        let diff = two_hunks();
        assert_eq!(old_line(&diff, 1), Some(1)); // above every hunk
        assert_eq!(old_line(&diff, 5), Some(4)); // context inside a hunk
        assert_eq!(old_line(&diff, 8), Some(6)); // context of the last hunk
        assert_eq!(old_line(&diff, 9), Some(7)); // below every hunk: +2 net
    }

    #[test]
    fn a_line_between_two_hunks_shifts_by_the_hunks_above_it_only() {
        // The first hunk inserts a line after old line 2; the second
        // removes old line 12.
        let diff = diff(vec![
            vec![context(2, 2), added(3), context(3, 4)],
            vec![context(11, 12), removed(12), context(13, 13)],
        ]);
        // Between them the insertion counts and the removal does not.
        assert_eq!(unchanged_line(&diff, 8), Some(7));
        assert_eq!(old_line(&diff, 8), Some(7));
        // Below both they cancel.
        assert_eq!(unchanged_line(&diff, 20), Some(20));
    }

    #[test]
    fn a_changed_line_pairs_with_the_removed_run_clamped() {
        let diff = two_hunks();
        assert_eq!(old_line(&diff, 3), Some(3));
        // Two lines replaced one: the second clamps to the run's last.
        assert_eq!(old_line(&diff, 4), Some(3));
    }

    #[test]
    fn a_longer_removed_run_pairs_line_for_line() {
        let diff = diff(vec![vec![
            removed(1),
            removed(2),
            removed(3),
            added(1),
            added(2),
        ]]);
        assert_eq!(old_line(&diff, 1), Some(1));
        assert_eq!(old_line(&diff, 2), Some(2));
        assert_eq!(old_line(&diff, 3), Some(4)); // below: one line fewer
    }

    #[test]
    fn a_pure_addition_has_no_predecessor() {
        assert_eq!(old_line(&two_hunks(), 7), None);
    }

    #[test]
    fn no_text_diff_has_no_predecessor_and_no_hunks_is_identity() {
        assert_eq!(old_line(&FileDiff::Binary, 1), None);
        assert_eq!(old_line(&FileDiff::TooLarge, 1), None);
        assert_eq!(old_line(&diff(Vec::new()), 12), Some(12));
    }
}
