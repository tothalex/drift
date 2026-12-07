//! Computed views by file path, plus the display options that shape them
//! (expansion, comment folding, per-file block scope). Path keys — not
//! indices — so views survive the file list shifting under a live refresh.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::processor;
use crate::processor::ViewOptions;
use crate::processor::budget;
use crate::processor::view::{Deferred, FileView};
use crate::vcs::Vcs;
use crate::vcs::model::{ChangedFile, Comparison, FileDiff, LineKind, Scope};

/// Estimated bytes of views kept. Reviews of ordinary size never reach
/// it; past it the views least recently shown are dropped and recompute
/// when the reviewer comes back to them.
const HELD_BUDGET: usize = 128 * 1024 * 1024;

struct Entry {
    view: FileView,
    weight: usize,
    /// The cache's clock when the view was last shown or stored.
    used: u64,
}

pub struct ViewCache {
    views: HashMap<PathBuf, Entry>,
    held: usize,
    clock: u64,
    /// Counts invalidations. A view computed in the background carries
    /// the stamp it was asked at, and is dropped on arrival when what it
    /// was computed from has gone stale since: everything
    /// (`all_stale_at`), or that one file (`stale_at`). Per file, so a
    /// tree busy with edits elsewhere never costs the shown file the
    /// view it is waiting for.
    stamp: u64,
    all_stale_at: u64,
    stale_at: HashMap<PathBuf, u64>,
    /// Files the reviewer asked to see in full, size budgets or not.
    unbounded: HashSet<PathBuf>,
    /// Block-scope level — global, like the other view toggles; each
    /// file clamps it to its own chain depth at compute time.
    pub scope: usize,
    /// Show all unchanged lines inside blocks (`z` toggles collapsing).
    pub expand_unchanged: bool,
    /// Fold unchanged comment blocks to one-line summaries (`C` toggles).
    pub comment_fold: bool,
}

impl Default for ViewCache {
    fn default() -> Self {
        ViewCache::new()
    }
}

impl ViewCache {
    pub fn new() -> ViewCache {
        ViewCache {
            views: HashMap::new(),
            held: 0,
            clock: 0,
            stamp: 0,
            all_stale_at: 0,
            stale_at: HashMap::new(),
            unbounded: HashSet::new(),
            scope: 0,
            expand_unchanged: true,
            comment_fold: false,
        }
    }

    pub fn get(&self, path: &Path) -> Option<&FileView> {
        self.views.get(path).map(|entry| &entry.view)
    }

    /// What a background request carries, to be judged by
    /// [`Self::accepts`] when its view comes back.
    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    /// Whether a view of `path` asked for at `stamp` is still current.
    pub fn accepts(&self, stamp: u64, path: &Path) -> bool {
        stamp >= self.all_stale_at && self.stale_at.get(path).is_none_or(|&at| stamp >= at)
    }

    /// Whatever is being computed right now is for a state that is gone.
    pub fn bump(&mut self) {
        self.stamp += 1;
        self.all_stale_at = self.stamp;
        self.stale_at.clear();
    }

    /// The file is on screen: it is the last one eviction would pick.
    pub fn touch(&mut self, path: &Path) {
        self.clock += 1;
        if let Some(entry) = self.views.get_mut(path) {
            entry.used = self.clock;
        }
    }

    /// Drop one file's view (its content changed).
    pub fn remove(&mut self, path: &Path) {
        if let Some(entry) = self.views.remove(path) {
            self.held -= entry.weight;
        }
        self.stamp += 1;
        self.stale_at.insert(path.to_path_buf(), self.stamp);
    }

    /// Drop views for files that left the change list.
    pub fn retain(&mut self, keep: impl Fn(&Path) -> bool) {
        self.views.retain(|path, _| keep(path));
        self.unbounded.retain(|path| keep(path));
        self.stale_at.retain(|path, _| keep(path));
        self.held = self.views.values().map(|entry| entry.weight).sum();
    }

    /// Drop every cached view (options changed).
    pub fn clear_views(&mut self) {
        self.reset();
    }

    /// Full reset for a refresh: nothing is valid. The global toggles
    /// (scope, expansion, folding) survive, and so does which files the
    /// reviewer asked for in full.
    pub fn reset(&mut self) {
        self.views.clear();
        self.held = 0;
        self.bump();
    }

    /// Compute and cache the view for a file if it isn't cached yet —
    /// on the calling thread, for when no worker can.
    pub fn ensure(&mut self, file: &ChangedFile, vcs: &dyn Vcs, cmp: &Comparison) -> Result<()> {
        if self.views.contains_key(&file.path) {
            return Ok(());
        }
        let view = compute(file, vcs, cmp, self.options_for(&file.path))?;
        self.insert(file.path.clone(), view, None);
        Ok(())
    }

    /// Store a view unless one arrived meanwhile, then drop the views
    /// least recently shown until the cache is within budget again —
    /// never the new one, and never `shown`.
    pub fn insert(&mut self, path: PathBuf, view: FileView, shown: Option<&Path>) {
        if self.views.contains_key(&path) {
            return;
        }
        self.clock += 1;
        let weight = view.weight();
        self.held += weight;
        self.views.insert(
            path.clone(),
            Entry {
                view,
                weight,
                used: self.clock,
            },
        );
        while self.held > HELD_BUDGET {
            let oldest = self
                .views
                .iter()
                .filter(|(other, _)| **other != path && Some(other.as_path()) != shown)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(other, _)| other.clone());
            let Some(oldest) = oldest else {
                break;
            };
            if let Some(entry) = self.views.remove(&oldest) {
                self.held -= entry.weight;
            }
        }
    }

    /// The reviewer asked for a withheld file: from here on it computes
    /// without the size budgets.
    pub fn load_in_full(&mut self, path: &Path) {
        self.unbounded.insert(path.to_path_buf());
        self.remove(path);
    }

    pub fn options_for(&self, path: &Path) -> ViewOptions {
        ViewOptions {
            expand_unchanged: self.expand_unchanged,
            scope: self.scope,
            fold_comments: self.comment_fold,
            unbounded: self.unbounded.contains(path),
        }
    }
}

/// The new-side content of a file under `cmp`: the source the diff's
/// added lines belong to, which every view and the peek must agree on.
/// `None` when there is none to read — a deleted file, or an object the
/// repo doesn't have.
pub fn new_side_source(file: &ChangedFile, vcs: &dyn Vcs, cmp: &Comparison) -> Option<String> {
    match (&cmp.scope, &cmp.work) {
        // The picked commit's own tree: the working copy may have moved
        // on, and under a branch review it is someone else's entirely.
        (Scope::Commit(rev), _) => vcs.file_at_revision(rev, &file.path),
        // A branch reviewed off the board ends at its tip; HEAD belongs
        // to whatever happens to be checked out beside it.
        (_, Some(tip)) => vcs.file_at_revision(tip, &file.path),
        (Scope::Committed, None) => vcs.file_at_head(&file.path),
        _ => std::fs::read_to_string(vcs.root().join(&file.path)).ok(),
    }
}

/// Compute one file's view — shared by the cache and the prefetch worker.
pub fn compute(
    file: &ChangedFile,
    vcs: &dyn Vcs,
    cmp: &Comparison,
    options: ViewOptions,
) -> Result<FileView> {
    if super::commit::is_entry(file) && matches!(cmp.scope, Scope::Commit(_)) {
        return Ok(super::commit::compute(vcs, cmp));
    }
    // Checked on metadata, before anything is read.
    if !options.unbounded
        && let Some(bytes) = vcs.content_size(cmp, file)
        && bytes > budget::MAX_READ_BYTES
    {
        return Ok(FileView::Deferred(Deferred::Bytes(bytes)));
    }
    let mut diff = vcs.file_diff(cmp, file)?;
    // Tabs render zero-width in the terminal; expand them everywhere the
    // processor looks so spans stay aligned with the displayed text.
    processor::tabs::expand_diff(&mut diff);
    // None (deleted/unreadable) → hunk fallback.
    let source = new_side_source(file, vcs, cmp).map(processor::tabs::expand_tabs_owned);
    // Ancestor-side content is only needed to highlight removed lines;
    // skip the lookup when the diff has none.
    let old_source = if has_removed_lines(&diff) {
        vcs.file_at_ancestor(cmp, file)
            .map(processor::tabs::expand_tabs_owned)
    } else {
        None
    };
    Ok(processor::process(
        &file.path,
        &diff,
        source.as_deref(),
        old_source.as_deref(),
        options,
    ))
}

pub(crate) fn has_removed_lines(diff: &FileDiff) -> bool {
    match diff {
        FileDiff::Binary | FileDiff::TooLarge => false,
        FileDiff::Text { hunks } => hunks
            .iter()
            .any(|h| h.lines.iter().any(|l| l.kind == LineKind::Removed)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processor::view::{FileView, ViewLine};
    use crate::vcs::VcsError;
    use crate::vcs::model::{DiffLine, FileStatus, Hunk, RevisionId, Scope};

    const COMMIT_SOURCE: &str = "fn main() {\n    let x = 1;\n}\n";

    /// A repo whose working copy has no `x.rs` (it was deleted after the
    /// picked commit); the commit's own tree still has it.
    struct CommitOnlyVcs;
    impl Vcs for CommitOnlyVcs {
        fn root(&self) -> &Path {
            Path::new("/nowhere")
        }
        fn comparison(&self, _base: Option<&str>) -> Result<Comparison, VcsError> {
            unimplemented!()
        }
        fn changed_files(&self, _cmp: &Comparison) -> Result<Vec<ChangedFile>, VcsError> {
            unimplemented!()
        }
        fn file_diff(&self, _cmp: &Comparison, _file: &ChangedFile) -> Result<FileDiff, VcsError> {
            let lines = COMMIT_SOURCE
                .lines()
                .enumerate()
                .map(|(i, content)| DiffLine {
                    kind: LineKind::Added,
                    old_lineno: None,
                    new_lineno: Some(i as u32 + 1),
                    content: content.to_string(),
                })
                .collect();
            Ok(FileDiff::Text {
                hunks: vec![Hunk {
                    old_range: (0, 0),
                    new_range: (1, 3),
                    header: String::new(),
                    lines,
                }],
            })
        }
        fn file_at_ancestor(&self, _cmp: &Comparison, _file: &ChangedFile) -> Option<String> {
            None
        }
        fn file_at_revision(&self, rev: &RevisionId, path: &Path) -> Option<String> {
            (rev.0 == "abc123" && path == Path::new("x.rs")).then(|| COMMIT_SOURCE.to_string())
        }
        fn branches(&self) -> Result<Vec<String>, VcsError> {
            unimplemented!()
        }
        fn commits(
            &self,
            _cmp: &Comparison,
        ) -> Result<Vec<crate::vcs::model::CommitInfo>, VcsError> {
            unimplemented!()
        }
        fn unignored(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
            paths
        }
    }

    /// Under a commit scope the highlighting source is the commit's own
    /// tree, not the working copy — which may have diverged or, as here,
    /// no longer have the file at all.
    #[test]
    fn commit_scope_highlights_from_the_commit_not_the_working_copy() {
        let cmp = Comparison {
            base_label: "main".to_string(),
            ancestor: RevisionId("def456".to_string()),
            work_label: "feature".to_string(),
            scope: Scope::Commit(RevisionId("abc123".to_string())),
            work: None,
        };
        let file = ChangedFile {
            status: FileStatus::Added,
            path: PathBuf::from("x.rs"),
            old_path: None,
        };
        let view = compute(&file, &CommitOnlyVcs, &cmp, ViewOptions::default()).unwrap();
        let FileView::Sections { sections, .. } = view else {
            panic!("expected sections");
        };
        let has_spans = sections
            .iter()
            .flat_map(|s| &s.lines)
            .any(|line| matches!(line, ViewLine::Diff { spans, .. } if !spans.is_empty()));
        assert!(has_spans, "commit-scoped view should be highlighted");
    }

    /// A file whose size is known from metadata; reading it is a bug.
    struct SizedVcs(u64);
    impl Vcs for SizedVcs {
        fn root(&self) -> &Path {
            Path::new("/nowhere")
        }
        fn comparison(&self, _base: Option<&str>) -> Result<Comparison, VcsError> {
            unimplemented!()
        }
        fn changed_files(&self, _cmp: &Comparison) -> Result<Vec<ChangedFile>, VcsError> {
            unimplemented!()
        }
        fn content_size(&self, _cmp: &Comparison, _file: &ChangedFile) -> Option<u64> {
            Some(self.0)
        }
        fn file_diff(&self, _cmp: &Comparison, _file: &ChangedFile) -> Result<FileDiff, VcsError> {
            panic!("a file past the read budget must not be read unasked")
        }
        fn file_at_ancestor(&self, _cmp: &Comparison, _file: &ChangedFile) -> Option<String> {
            None
        }
        fn commits(
            &self,
            _cmp: &Comparison,
        ) -> Result<Vec<crate::vcs::model::CommitInfo>, VcsError> {
            unimplemented!()
        }
        fn unignored(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
            paths
        }
    }

    #[test]
    fn a_file_past_the_read_budget_is_withheld_on_its_size_alone() {
        let cmp = Comparison {
            base_label: "main".to_string(),
            ancestor: RevisionId("def456".to_string()),
            work_label: "feature".to_string(),
            scope: Scope::default(),
            work: None,
        };
        let file = ChangedFile {
            status: FileStatus::Untracked,
            path: PathBuf::from("dump.sql"),
            old_path: None,
        };
        let bytes = budget::MAX_READ_BYTES + 1;
        let view = compute(&file, &SizedVcs(bytes), &cmp, ViewOptions::default()).unwrap();
        assert!(matches!(view, FileView::Deferred(Deferred::Bytes(n)) if n == bytes));
    }

    /// A view weighing about `bytes`.
    fn view_of(bytes: usize) -> FileView {
        let lines = vec![ViewLine::diff(DiffLine {
            kind: LineKind::Context,
            old_lineno: Some(1),
            new_lineno: Some(1),
            content: "x".repeat(bytes),
        })];
        FileView::sections(vec![crate::processor::view::Section { lines }], 0, (0, 0))
    }

    #[test]
    fn past_its_budget_the_cache_drops_the_views_least_recently_shown() {
        let mut cache = ViewCache::new();
        // Three fit; a fourth, with each view's own overhead, doesn't.
        let quarter = HELD_BUDGET / 4;
        let (a, b, c, d) = (
            Path::new("a"),
            Path::new("b"),
            Path::new("c"),
            Path::new("d"),
        );
        cache.insert(a.to_path_buf(), view_of(quarter), None);
        cache.insert(b.to_path_buf(), view_of(quarter), None);
        cache.insert(c.to_path_buf(), view_of(quarter), None);
        assert!(cache.get(a).is_some() && cache.get(b).is_some() && cache.get(c).is_some());

        // `a` is the oldest but on screen; `b` was just looked at. The
        // fourth view pushes out `c`.
        cache.touch(b);
        cache.insert(d.to_path_buf(), view_of(quarter), Some(a));
        assert!(cache.get(a).is_some());
        assert!(cache.get(b).is_some());
        assert!(cache.get(c).is_none());
        assert!(cache.get(d).is_some());

        // One view bigger than the whole budget still shows.
        let mut cache = ViewCache::new();
        cache.insert(a.to_path_buf(), view_of(HELD_BUDGET + 1), None);
        assert!(cache.get(a).is_some());
    }

    #[test]
    fn a_background_view_is_stale_only_when_its_own_inputs_moved() {
        let mut cache = ViewCache::new();
        let (shown, edited) = (Path::new("shown.rs"), Path::new("edited.rs"));
        let asked = cache.stamp();

        // An edit elsewhere leaves the shown file's pending view good.
        cache.remove(edited);
        assert!(cache.accepts(asked, shown));
        assert!(!cache.accepts(asked, edited));
        // Asked again after its edit, the edited file's is good too.
        assert!(cache.accepts(cache.stamp(), edited));

        // A reset — new comparison, new options — spares nothing asked
        // before it.
        let before = cache.stamp();
        cache.reset();
        assert!(!cache.accepts(before, shown));
        assert!(cache.accepts(cache.stamp(), shown));
    }

    #[test]
    fn asking_for_a_withheld_file_lifts_the_budgets_for_it_alone() {
        let mut cache = ViewCache::new();
        let path = Path::new("dist/app.js");
        assert!(!cache.options_for(path).unbounded);
        cache.load_in_full(path);
        assert!(cache.options_for(path).unbounded);
        assert!(!cache.options_for(Path::new("src/main.rs")).unbounded);
        // The choice outlives a refresh, and ends with the file.
        cache.reset();
        assert!(cache.options_for(path).unbounded);
        cache.retain(|_| false);
        assert!(!cache.options_for(path).unbounded);
    }
}
