//! How much of a file drift takes on without being asked. A review is
//! read by a person: past these sizes the cost of showing a file —
//! reading it, parsing it, holding its view — buys nothing anyone
//! reads, so the view is withheld behind a one-key placeholder
//! ([`Deferred`]) or loses only its syntax, and the rest of the review
//! stays instant. Loading a withheld file lifts all of them
//! ([`super::ViewOptions::unbounded`]).

use crate::vcs::model::Hunk;

use super::view::Deferred;

/// A side bigger than this is not read unasked.
pub const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

/// A source bigger than this is shown as plain hunks: no parse, so no
/// block scoping and no colors. The tree-sitter tree of a source costs
/// tens of times its size in memory.
pub const MAX_PARSE_BYTES: usize = 1024 * 1024;

/// A diff longer than this is withheld — the per-file line count past
/// which GitHub stops rendering one, too.
pub const MAX_VIEW_LINES: usize = 20_000;

/// A line longer than this marks machine-written content, and past this
/// column no line is colored (the bound editors put on tokenizing one).
pub const MAX_LINE_BYTES: usize = 20_000;

/// …when the diff's lines also average more than this: one long line in
/// hand-written text (an inlined image in a document) is just a long
/// line, and renders clipped like any other.
const MINIFIED_AVERAGE: usize = 500;

/// Whether the diff is more than a review shows unasked, and why.
pub fn over(hunks: &[Hunk]) -> Option<Deferred> {
    let (mut lines, mut bytes, mut longest) = (0, 0, 0);
    for line in hunks.iter().flat_map(|hunk| &hunk.lines) {
        lines += 1;
        bytes += line.content.len();
        longest = longest.max(line.content.len());
    }
    if longest > MAX_LINE_BYTES && bytes / lines.max(1) > MINIFIED_AVERAGE {
        Some(Deferred::LongLine(longest))
    } else if lines > MAX_VIEW_LINES {
        Some(Deferred::Lines(lines))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::model::{DiffLine, LineKind};

    fn hunk(lines: impl IntoIterator<Item = String>) -> Hunk {
        Hunk {
            old_range: (0, 0),
            new_range: (1, 0),
            header: String::new(),
            lines: lines
                .into_iter()
                .enumerate()
                .map(|(i, content)| DiffLine {
                    kind: LineKind::Added,
                    old_lineno: None,
                    new_lineno: Some(i as u32 + 1),
                    content,
                })
                .collect(),
        }
    }

    #[test]
    fn ordinary_diffs_are_within_budget() {
        let lines = (0..500).map(|i| format!("let value_{i} = compute({i});"));
        assert_eq!(over(&[hunk(lines)]), None);
        assert_eq!(over(&[]), None);
    }

    #[test]
    fn a_minified_bundle_is_withheld() {
        let bundle = "function f(t,e){return t*e}".repeat(2_000);
        let longest = bundle.len();
        let lines = vec!["<script>".to_string(), bundle, "</script>".to_string()];
        assert_eq!(over(&[hunk(lines)]), Some(Deferred::LongLine(longest)));
    }

    #[test]
    fn one_long_line_in_prose_is_not_minified() {
        let mut lines: Vec<String> = (0..400)
            .map(|i| format!("Paragraph {i} of a document someone wrote by hand."))
            .collect();
        lines.push(format!(
            "![chart](data:image/png;base64,{})",
            "A".repeat(30_000)
        ));
        assert_eq!(over(&[hunk(lines)]), None);
    }

    #[test]
    fn a_huge_diff_is_withheld() {
        let lines = (0..MAX_VIEW_LINES + 1).map(|i| format!("row {i}"));
        assert_eq!(
            over(&[hunk(lines)]),
            Some(Deferred::Lines(MAX_VIEW_LINES + 1))
        );
    }
}
