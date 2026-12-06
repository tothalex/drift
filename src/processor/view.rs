//! The display model: what the UI renders for one file.

use crate::processor::highlight::HighlightSpan;
use crate::vcs::model::{DiffLine, LineKind};

#[derive(Debug)]
pub enum FileView {
    Binary,
    /// A text change whose diff the forge left out as too large.
    TooLarge,
    /// Pure rename or mode change — no content difference.
    Unchanged,
    Sections {
        sections: Vec<Section>,
        /// Deepest available scope level: how far outward the block scope
        /// can widen from the innermost enclosing block (0 = only that).
        scope_max: usize,
        /// (added, removed) line counts, precomputed for the header.
        diffstat: (usize, usize),
    },
}

/// One reviewable unit: a semantic block enclosing changes, or — when no
/// block could be resolved — a plain hunk. No headers: a block's first line
/// is its own signature, and the line-number gutter carries position;
/// sections are separated visually by the renderer.
#[derive(Debug)]
pub struct Section {
    pub lines: Vec<ViewLine>,
}

#[derive(Debug)]
pub enum ViewLine {
    Diff {
        line: DiffLine,
        /// Syntax highlight spans over `line.content`; empty when the
        /// language is unsupported.
        spans: Vec<HighlightSpan>,
        /// Byte ranges of `line.content` that actually differ from the
        /// paired line on the other side (word-level emphasis).
        emph: Vec<(usize, usize)>,
        /// The line is comment-only (precomputed; rendered as prose).
        comment: bool,
    },
    /// A collapsed run of unchanged lines inside a large block.
    Collapsed { count: u32 },
    /// A folded run of unchanged comment-only lines, summarized by the
    /// first line's prose.
    CommentFold { count: u32, summary: String },
    /// First row of a review-comment thread (or one conversation entry)
    /// in the pull-request view: who wrote it and when. `key` targets the
    /// forge-side thread for replies; empty for rows nothing replies to.
    /// `id` is the single comment this row belongs to (for deletion).
    CommentHead {
        key: String,
        id: String,
        author: String,
        date: String,
        /// Replies hidden behind a collapsed head (0 when expanded).
        replies: usize,
        resolved: Option<bool>,
        collapsed: bool,
    },
    /// One pre-wrapped prose row of a review-comment body.
    CommentBody {
        key: String,
        id: String,
        text: String,
    },
    /// A muted key hint under a thread ("a reply · t fold"). Carries the
    /// thread key so acting on the hint row targets the thread above it.
    CommentHint { key: String, text: String },
}

impl ViewLine {
    pub fn diff(line: DiffLine) -> ViewLine {
        ViewLine::Diff {
            line,
            spans: Vec::new(),
            emph: Vec::new(),
            comment: false,
        }
    }
}

/// One row of the flattened view: section lines with a blank separator
/// between sections.
pub enum FlatLine<'a> {
    Separator,
    Line(&'a ViewLine),
}

impl<'a> FlatLine<'a> {
    /// Copyable text of this row; `None` for fold markers, whose display
    /// text is not content.
    pub fn content(&self) -> Option<&'a str> {
        match self {
            FlatLine::Separator => Some(""),
            FlatLine::Line(ViewLine::Diff { line, .. }) => Some(line.content.as_str()),
            FlatLine::Line(_) => None,
        }
    }
}

impl FileView {
    /// The canonical flattening of the view in display order. Cursor
    /// indexing, mouse hit-testing, copying, and rendering all derive
    /// from this one definition so they can never disagree.
    pub fn flat_lines(&self) -> impl Iterator<Item = FlatLine<'_>> {
        let sections: &[Section] = match self {
            FileView::Sections { sections, .. } => sections,
            _ => &[],
        };
        sections.iter().enumerate().flat_map(|(nth, section)| {
            let separator = (nth > 0).then_some(FlatLine::Separator);
            separator
                .into_iter()
                .chain(section.lines.iter().map(FlatLine::Line))
        })
    }

    /// New-side line number at flat row `row`, or the nearest one above —
    /// the anchor for keeping the cursor in place across a live refresh.
    pub fn lineno_at(&self, row: usize) -> Option<u32> {
        let mut best = None;
        for (i, flat) in self.flat_lines().enumerate() {
            if i > row {
                break;
            }
            if let FlatLine::Line(ViewLine::Diff { line, .. }) = flat
                && let Some(lineno) = line.new_lineno
            {
                best = Some(lineno);
            }
        }
        best
    }

    /// Flat row showing new-side line `lineno`, or the nearest row after
    /// it (falling back to the last numbered row when nothing follows).
    pub fn row_of_lineno(&self, lineno: u32) -> Option<usize> {
        let mut fallback = None;
        for (i, flat) in self.flat_lines().enumerate() {
            if let FlatLine::Line(ViewLine::Diff { line, .. }) = flat
                && let Some(n) = line.new_lineno
            {
                if n >= lineno {
                    return Some(i);
                }
                fallback = Some(i);
            }
        }
        fallback
    }

    /// Number of flattened rows (Binary/Unchanged render one message row).
    pub fn flat_len(&self) -> usize {
        match self {
            FileView::Sections { sections, .. } => {
                sections.iter().map(|s| s.lines.len()).sum::<usize>()
                    + sections.len().saturating_sub(1)
            }
            _ => 1,
        }
    }
}

/// One visual row of the side-by-side layout, naming the flat rows it
/// shows. The layout is a projection for display only: the cursor,
/// selections and every index stay on flat rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitRow {
    /// A flat row spanning both halves: a separator, a fold, or a row of
    /// a review thread.
    Full(usize),
    /// The old side on the left, the new side on the right. A context
    /// row is the same flat row on both; a change pairs its removed and
    /// added rows in order, the longer run facing `None`.
    Pair {
        left: Option<usize>,
        right: Option<usize>,
    },
}

/// Project the flat rows onto side-by-side visual rows; every flat row
/// lands in exactly one. Pairing is positional within a change, the
/// correspondence the word-level emphasis uses. Review threads are
/// spliced under the line they anchor to, which can put one between a
/// removed run and its added run: the pairing looks through thread rows,
/// and each follows the visual row of the line it hangs under.
pub fn split_rows(flats: &[FlatLine<'_>]) -> Vec<SplitRow> {
    let kind = |at: usize| match flats.get(at) {
        Some(FlatLine::Line(ViewLine::Diff { line, .. })) => Some(line.kind),
        _ => None,
    };
    let is_thread = |at: usize| {
        matches!(
            flats.get(at),
            Some(FlatLine::Line(
                ViewLine::CommentHead { .. }
                    | ViewLine::CommentBody { .. }
                    | ViewLine::CommentHint { .. }
            ))
        )
    };
    let mut rows = Vec::with_capacity(flats.len());
    let mut at = 0;
    while at < flats.len() {
        match kind(at) {
            None => {
                rows.push(SplitRow::Full(at));
                at += 1;
            }
            Some(LineKind::Context) => {
                rows.push(SplitRow::Pair {
                    left: Some(at),
                    right: Some(at),
                });
                at += 1;
            }
            Some(_) => {
                // One change: its removed lines, then its added lines,
                // each with the thread rows hanging under it.
                let mut run = |wanted: LineKind| {
                    let mut lines: Vec<(usize, std::ops::Range<usize>)> = Vec::new();
                    while kind(at) == Some(wanted) {
                        let line = at;
                        at += 1;
                        let threads = at;
                        while is_thread(at) {
                            at += 1;
                        }
                        lines.push((line, threads..at));
                    }
                    lines
                };
                let removed = run(LineKind::Removed);
                let added = run(LineKind::Added);
                for nth in 0..removed.len().max(added.len()) {
                    let (left, right) = (removed.get(nth), added.get(nth));
                    rows.push(SplitRow::Pair {
                        left: left.map(|(line, _)| *line),
                        right: right.map(|(line, _)| *line),
                    });
                    let threads = left
                        .into_iter()
                        .chain(right)
                        .flat_map(|(_, threads)| threads.clone());
                    rows.extend(threads.map(SplitRow::Full));
                }
            }
        }
    }
    rows
}

/// The visual row holding each flat row: `split_row_of(rows, n)[flat]`
/// indexes `rows`.
pub fn split_row_of(rows: &[SplitRow], flat_len: usize) -> Vec<usize> {
    let mut row_of = vec![0; flat_len];
    for (at, row) in rows.iter().enumerate() {
        let flats = match *row {
            SplitRow::Full(flat) => [Some(flat), None],
            SplitRow::Pair { left, right } => [left, right],
        };
        for flat in flats.into_iter().flatten() {
            row_of[flat] = at;
        }
    }
    row_of
}

/// Byte offset of the `ch`-th character of `s` (clamped to the end).
pub fn char_to_byte(s: &str, ch: usize) -> usize {
    s.char_indices().nth(ch).map_or(s.len(), |(i, _)| i)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::processor::{ViewOptions, process};
    use crate::vcs::model::LineKind;
    use crate::vcs::unidiff;

    fn diff_line(content: &str) -> ViewLine {
        ViewLine::diff(DiffLine {
            kind: LineKind::Context,
            old_lineno: Some(1),
            new_lineno: Some(1),
            content: content.to_string(),
        })
    }

    #[test]
    fn flat_lines_inserts_separators_between_sections() {
        let view = FileView::Sections {
            sections: vec![
                Section {
                    lines: vec![diff_line("a"), diff_line("b")],
                },
                Section {
                    lines: vec![diff_line("c")],
                },
            ],
            scope_max: 0,
            diffstat: (0, 0),
        };
        let contents: Vec<Option<&str>> = view.flat_lines().map(|fl| fl.content()).collect();
        assert_eq!(contents, vec![Some("a"), Some("b"), Some(""), Some("c")]);
        assert_eq!(view.flat_len(), 4);
    }

    #[test]
    fn fold_markers_have_no_content() {
        let view = FileView::Sections {
            sections: vec![Section {
                lines: vec![
                    ViewLine::Collapsed { count: 5 },
                    ViewLine::CommentFold {
                        count: 3,
                        summary: String::new(),
                    },
                ],
            }],
            scope_max: 0,
            diffstat: (0, 0),
        };
        assert!(view.flat_lines().all(|fl| fl.content().is_none()));
    }

    #[test]
    fn lineno_anchor_round_trips_across_views() {
        let numbered = |n: u32| {
            ViewLine::diff(DiffLine {
                kind: LineKind::Context,
                old_lineno: Some(n),
                new_lineno: Some(n),
                content: format!("line {n}"),
            })
        };
        let view = FileView::Sections {
            sections: vec![Section {
                lines: vec![numbered(10), numbered(11), numbered(14)],
            }],
            scope_max: 0,
            diffstat: (0, 0),
        };
        assert_eq!(view.lineno_at(1), Some(11));
        assert_eq!(view.row_of_lineno(11), Some(1));
        // Line 12 no longer shown: land on the nearest following row.
        assert_eq!(view.row_of_lineno(12), Some(2));
        // Past the end: fall back to the last numbered row.
        assert_eq!(view.row_of_lineno(99), Some(2));
        // Anchor above the first numbered row.
        assert_eq!(view.row_of_lineno(1), Some(0));
    }

    #[test]
    fn char_to_byte_clamps() {
        assert_eq!(char_to_byte("abc", 1), 1);
        assert_eq!(char_to_byte("abc", 99), 3);
        assert_eq!(char_to_byte("é_", 1), 2); // multi-byte
    }

    fn row(kind: LineKind) -> ViewLine {
        ViewLine::diff(DiffLine {
            kind,
            old_lineno: None,
            new_lineno: None,
            content: String::new(),
        })
    }

    fn head() -> ViewLine {
        ViewLine::CommentHead {
            key: "t".to_string(),
            id: "1".to_string(),
            author: "mia".to_string(),
            date: String::new(),
            replies: 0,
            resolved: None,
            collapsed: false,
        }
    }

    fn body() -> ViewLine {
        ViewLine::CommentBody {
            key: "t".to_string(),
            id: "1".to_string(),
            text: "why this?".to_string(),
        }
    }

    fn sections(parts: Vec<Vec<ViewLine>>) -> FileView {
        FileView::Sections {
            sections: parts.into_iter().map(|lines| Section { lines }).collect(),
            scope_max: 0,
            diffstat: (0, 0),
        }
    }

    fn projected(view: &FileView) -> Vec<SplitRow> {
        split_rows(&view.flat_lines().collect::<Vec<_>>())
    }

    fn pair(left: Option<usize>, right: Option<usize>) -> SplitRow {
        SplitRow::Pair { left, right }
    }

    /// The flat rows a visual row shows, each once.
    fn flats_of(row: SplitRow) -> Vec<usize> {
        match row {
            SplitRow::Full(flat) => vec![flat],
            // A context row is one flat row shown on both sides.
            SplitRow::Pair { left, right } if left == right => left.into_iter().collect(),
            SplitRow::Pair { left, right } => left.into_iter().chain(right).collect(),
        }
    }

    #[test]
    fn context_sits_on_both_sides_and_a_change_pairs_in_order() {
        let patch = "\
@@ -1,4 +1,5 @@
 keep
-old one
-old two
+new one
+new two
+new three
 tail";
        // No source: the hunk fallback shows exactly the diff's lines.
        let view = process(
            Path::new("notes.txt"),
            &unidiff::parse(patch),
            None,
            None,
            ViewOptions::default(),
        );
        // Three added rows against two removed: the third faces a blank.
        assert_eq!(
            projected(&view),
            vec![
                pair(Some(0), Some(0)),
                pair(Some(1), Some(3)),
                pair(Some(2), Some(4)),
                pair(None, Some(5)),
                pair(Some(6), Some(6)),
            ]
        );
    }

    #[test]
    fn a_longer_removed_run_faces_blanks_on_the_right() {
        use LineKind::{Added, Removed};
        let view = sections(vec![vec![
            row(Removed),
            row(Removed),
            row(Removed),
            row(Added),
        ]]);
        assert_eq!(
            projected(&view),
            vec![
                pair(Some(0), Some(3)),
                pair(Some(1), None),
                pair(Some(2), None)
            ]
        );
    }

    #[test]
    fn a_thread_between_the_runs_does_not_break_the_pair() {
        use LineKind::{Added, Context, Removed};
        // An old-side thread is spliced right under its removed row,
        // ahead of the added run.
        let view = sections(vec![vec![
            row(Context),
            row(Removed),
            head(),
            body(),
            row(Added),
            row(Added),
        ]]);
        assert_eq!(
            projected(&view),
            vec![
                pair(Some(0), Some(0)),
                pair(Some(1), Some(4)),
                SplitRow::Full(2),
                SplitRow::Full(3),
                pair(None, Some(5)),
            ]
        );
    }

    #[test]
    fn a_thread_follows_the_visual_row_of_the_line_it_hangs_under() {
        use LineKind::{Added, Removed};
        // Row 2 hangs under removed row 1; rows 4 and 5 under added row 3.
        let view = sections(vec![vec![
            row(Removed),
            row(Removed),
            head(),
            row(Added),
            head(),
            body(),
            row(Added),
        ]]);
        assert_eq!(
            projected(&view),
            vec![
                pair(Some(0), Some(3)),
                SplitRow::Full(4),
                SplitRow::Full(5),
                pair(Some(1), Some(6)),
                SplitRow::Full(2),
            ]
        );
    }

    #[test]
    fn folds_separators_and_loose_thread_rows_span_both_halves() {
        let view = sections(vec![
            vec![
                ViewLine::Collapsed { count: 5 },
                row(LineKind::Context),
                ViewLine::CommentFold {
                    count: 3,
                    summary: String::new(),
                },
            ],
            vec![head(), body()],
        ]);
        // Row 3 is the separator between the two sections.
        assert_eq!(
            projected(&view),
            vec![
                SplitRow::Full(0),
                pair(Some(1), Some(1)),
                SplitRow::Full(2),
                SplitRow::Full(3),
                SplitRow::Full(4),
                SplitRow::Full(5),
            ]
        );
    }

    #[test]
    fn a_removed_row_after_added_rows_starts_a_new_change() {
        use LineKind::{Added, Removed};
        let view = sections(vec![vec![row(Added), row(Removed), row(Added)]]);
        assert_eq!(
            projected(&view),
            vec![pair(None, Some(0)), pair(Some(1), Some(2))]
        );
    }

    #[test]
    fn every_flat_row_lands_in_exactly_one_visual_row() {
        use LineKind::{Added, Context, Removed};
        let view = sections(vec![
            vec![
                row(Context),
                row(Removed),
                head(),
                row(Removed),
                row(Added),
                body(),
                ViewLine::Collapsed { count: 2 },
            ],
            vec![row(Added), row(Context)],
        ]);
        let rows = projected(&view);
        let mut seen: Vec<usize> = rows.iter().flat_map(|row| flats_of(*row)).collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..view.flat_len()).collect::<Vec<_>>());
        // The inverse lookup agrees with the projection.
        let row_of = split_row_of(&rows, view.flat_len());
        for (at, row) in rows.iter().enumerate() {
            for flat in flats_of(*row) {
                assert_eq!(row_of[flat], at);
            }
        }
    }
}
