//! Tree-sitter block resolver: parses a file with the grammar the
//! language registry (`crate::lang`) prescribes and walks the tree for
//! the blocks enclosing a change.

use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant};

use tree_sitter::{Node, ParseOptions, ParseState, Parser, Tree};

use crate::lang::{LangSpec, spec_for};

use super::blocks::{Block, BlockResolver};

pub struct TsResolver<'a> {
    source: &'a str,
    tree: Tree,
    spec: &'static LangSpec,
    /// Byte offset of each line start; index i = 1-based line i+1.
    line_starts: Vec<usize>,
}

/// A parse still running after this long is abandoned. The tree buys
/// block scoping and colors, never correctness — the file falls back to
/// the plain hunk view — and an input the grammar chokes on must not
/// hold a worker (or the peek, which parses on the UI thread).
pub const PARSE_BUDGET: Duration = Duration::from_millis(500);

/// Parse `source` with `parser` as configured, giving up at `budget`.
pub(super) fn parse_within(parser: &mut Parser, source: &str, budget: Duration) -> Option<Tree> {
    let deadline = Instant::now() + budget;
    let bytes = source.as_bytes();
    let mut over = |_: &ParseState| match Instant::now() >= deadline {
        true => ControlFlow::Break(()),
        false => ControlFlow::Continue(()),
    };
    parser.parse_with_options(
        &mut |offset, _| &bytes[offset.min(bytes.len())..],
        None,
        Some(ParseOptions::new().progress_callback(&mut over)),
    )
}

impl<'a> TsResolver<'a> {
    /// `None` when the extension is unknown, parsing is impossible, or
    /// it outran [`PARSE_BUDGET`] — callers fall back to plain hunk
    /// sections.
    pub fn new(path: &Path, source: &'a str) -> Option<Self> {
        TsResolver::within(path, source, PARSE_BUDGET)
    }

    pub(super) fn within(path: &Path, source: &'a str, budget: Duration) -> Option<Self> {
        let spec = spec_for(path)?;
        let mut parser = Parser::new();
        parser.set_language(&spec.language()).ok()?;
        let tree = parse_within(&mut parser, source, budget)?;

        let mut line_starts = vec![0];
        line_starts.extend(source.match_indices('\n').map(|(i, _)| i + 1));
        Some(TsResolver {
            source,
            tree,
            spec,
            line_starts,
        })
    }

    pub(super) fn tree(&self) -> &Tree {
        &self.tree
    }

    pub(super) fn spec(&self) -> &'static LangSpec {
        self.spec
    }

    /// Byte range covering 1-based lines `start..=end`, clamped.
    pub(super) fn byte_range_of_lines(&self, start: u32, end: u32) -> (usize, usize) {
        let (from, _) = self.line_bytes(start);
        let (_, to) = self.line_bytes(end.max(start));
        (from, to)
    }

    /// Byte range (inclusive start, exclusive end) of 1-based line `n`,
    /// clamped to the file.
    fn line_bytes(&self, n: u32) -> (usize, usize) {
        let i = (n as usize)
            .saturating_sub(1)
            .min(self.line_starts.len() - 1);
        let start = self.line_starts[i];
        let end = self
            .line_starts
            .get(i + 1)
            .map_or(self.source.len(), |next| next - 1);
        (start, end)
    }

    /// The 1-based lines `changed` narrowed to its first and last
    /// non-blank line — `None` when every line in it is blank. A removal
    /// anchors on the new-side line before the gap, which is often blank.
    fn content_range(&self, changed: (u32, u32)) -> Option<(u32, u32)> {
        let non_blank = |n: &u32| {
            let (start, end) = self.line_bytes(*n);
            !self.source[start..end].trim().is_empty()
        };
        let first = (changed.0..=changed.1).find(non_blank)?;
        let last = (first..=changed.1).rev().find(non_blank)?;
        Some((first, last))
    }

    /// First comment node on any of the 1-based lines `changed`.
    fn comment_node_in(&self, changed: (u32, u32)) -> Option<Node<'_>> {
        let root = self.tree.root_node();
        (changed.0..=changed.1).find_map(|n| {
            let (start, end) = self.line_bytes(n);
            let content = &self.source[start..end];
            let trimmed = start + (content.len() - content.trim_start().len());
            if trimmed >= end {
                return None; // blank line
            }
            let node = root.named_descendant_for_byte_range(trimmed, trimmed)?;
            node.kind().contains("comment").then_some(node)
        })
    }

    /// A changed comment outside any block belongs to the block it
    /// documents: the run of adjacent sibling comments plus the next
    /// sibling, when that is a block starting on the very next line.
    /// A free-standing comment (blank line before whatever follows) is
    /// a block of its own — never a raw context window that would bleed
    /// into the tail of the previous sibling.
    fn comment_block(&self, changed: (u32, u32)) -> Option<Block> {
        let node = self.comment_node_in(changed)?;
        let adjacent = |a: Node<'_>, b: Node<'_>| b.start_position().row <= end_row(a) + 1;
        let mut first = node;
        while let Some(prev) = first.prev_named_sibling() {
            if prev.kind().contains("comment") && adjacent(prev, first) {
                first = prev;
            } else {
                break;
            }
        }
        let mut last = node;
        while let Some(next) = last.next_named_sibling() {
            if next.kind().contains("comment") && adjacent(last, next) {
                last = next;
            } else {
                break;
            }
        }
        let run_start = first.start_position().row as u32 + 1;
        if let Some(next) = last.next_named_sibling()
            && next.start_position().row == end_row(last) + 1
            && self.spec.block_kinds().contains(&next.kind())
        {
            let mut block = self.block_from(next);
            block.range.0 = run_start;
            return Some(block);
        }
        let mut block = self.block_from(first);
        block.range.1 = end_row(last) as u32 + 1;
        Some(block)
    }

    fn block_from(&self, node: Node) -> Block {
        let start = node.start_position().row as u32 + 1;
        let end = end_row(node) as u32 + 1;
        let first_line = self.source[node.start_byte()..]
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches('{')
            .trim_end();
        Block {
            range: (start, end),
            title: truncate(first_line, 60),
        }
    }
}

impl BlockResolver for TsResolver<'_> {
    fn enclosing_blocks(&self, changed: (u32, u32)) -> Vec<Block> {
        let (line_start, line_end) = self.line_bytes(changed.0);
        // Skip the first line's indentation: those whitespace bytes belong
        // to the *enclosing* node and would widen the walk by one level.
        let content = &self.source[line_start..line_end];
        let start = line_start + (content.len() - content.trim_start().len());
        let (_, end) = self.line_bytes(changed.1.max(changed.0));
        let mut blocks = Vec::new();
        let Some(mut node) = self
            .tree
            .root_node()
            .descendant_for_byte_range(start, end.max(start))
        else {
            return blocks;
        };
        loop {
            if self.spec.block_kinds().contains(&node.kind()) {
                let block = self.block_from(node);
                // Skip wrappers with the same span (e.g. a decorated
                // definition around a function) — not a useful level.
                if blocks.last().map(|b: &Block| b.range) != Some(block.range) {
                    blocks.push(block);
                }
            }
            match node.parent() {
                Some(parent) => node = parent,
                None => break,
            }
        }
        // Only when it covers every changed line: a wide top-level span
        // (a new file, an edit across siblings) merely *contains* the
        // comment, and resolving to it would hide the rest of the change.
        if blocks.is_empty()
            && let Some((first, last)) = self.content_range(changed)
            && let Some(block) = self.comment_block(changed)
            && block.range.0 <= first
            && block.range.1 >= last
        {
            blocks.push(block);
        }
        blocks
    }
}

/// Last 0-based row a node occupies — some grammars' nodes (e.g. rust
/// doc comments) swallow the trailing newline and report ending at
/// column 0 of the next line.
fn end_row(node: Node<'_>) -> usize {
    let end = node.end_position();
    if end.column == 0 && end.row > node.start_position().row {
        end.row - 1
    } else {
        end.row
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUST_SRC: &str = "\
use std::fmt;

fn alpha() {
    let a = 1;
    if a > 0 {
        println!(\"positive\");
    }
}

fn beta() -> u32 {
    42
}
";

    fn resolver<'a>(src: &'a str, file: &str) -> TsResolver<'a> {
        TsResolver::new(Path::new(file), src).expect("resolver")
    }

    #[test]
    fn a_parse_past_its_budget_is_abandoned() {
        let source = RUST_SRC.repeat(20_000);
        let path = Path::new("x.rs");
        assert!(TsResolver::within(path, &source, Duration::ZERO).is_none());
        assert!(TsResolver::within(path, &source, Duration::from_secs(60)).is_some());
    }

    #[test]
    fn chain_is_innermost_first() {
        let r = resolver(RUST_SRC, "x.rs");
        // Line 6 is inside the if inside alpha: chain = [if, fn].
        let chain = r.enclosing_blocks((6, 6));
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].range, (5, 7));
        assert!(chain[0].title.starts_with("if a > 0"));
        assert_eq!(chain[1].range, (3, 8));
        assert_eq!(chain[1].title, "fn alpha()");
        // Line 4 is directly in alpha's body: only the fn.
        let chain = r.enclosing_blocks((4, 4));
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].range, (3, 8));
    }

    #[test]
    fn top_level_change_has_no_block() {
        let r = resolver(RUST_SRC, "x.rs");
        assert!(r.enclosing_blocks((1, 1)).is_empty());
    }

    #[test]
    fn span_across_siblings_walks_up_to_none_at_top_level() {
        let r = resolver(RUST_SRC, "x.rs");
        // Covers end of alpha and start of beta → source_file → no block.
        assert!(r.enclosing_blocks((7, 10)).is_empty());
    }

    #[test]
    fn python_method_resolves_to_method_then_class() {
        let src = "\
class Greeter:
    def greet(self, name):
        message = f\"hi {name}\"
        return message
";
        let r = resolver(src, "x.py");
        let chain = r.enclosing_blocks((3, 3));
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].range, (2, 4));
        assert!(chain[0].title.starts_with("def greet"));
        assert!(chain[1].title.starts_with("class Greeter"));
    }

    #[test]
    fn unknown_extension_is_rejected() {
        assert!(TsResolver::new(Path::new("notes.txt"), "hello").is_none());
    }

    #[test]
    fn doc_comment_attaches_to_the_function_below() {
        let src = "\
fn alpha() {
    1;
}

/// Doc line one.
/// Doc line two.
fn beta() -> u32 {
    42
}
";
        let r = resolver(src, "x.rs");
        // A change on either doc line resolves to the comment run plus
        // the function it documents — not alpha's tail.
        for line in [5, 6] {
            let chain = r.enclosing_blocks((line, line));
            assert_eq!(chain.len(), 1);
            assert_eq!(chain[0].range, (5, 9));
            assert_eq!(chain[0].title, "fn beta() -> u32");
        }
    }

    #[test]
    fn wide_change_does_not_resolve_to_a_comment_inside_it() {
        let src = "\
use std::fmt;

fn alpha() {
    1;
}

// a section marker

fn beta() -> u32 {
    42
}
";
        let r = resolver(src, "x.rs");
        // Every line changed (a new file): the marker on line 7 encloses
        // nothing, so the change stays blockless and keeps all its lines.
        assert!(r.enclosing_blocks((1, 12)).is_empty());
    }

    #[test]
    fn comment_change_reaching_into_its_block_still_resolves() {
        let src = "\
/// Doc line.
fn alpha() -> u32 {
    42
}
";
        let r = resolver(src, "x.rs");
        // The change spans the comment and the body it documents — the
        // block covers it, so it survives the coverage check.
        let chain = r.enclosing_blocks((1, 3));
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].range, (1, 4));
        assert_eq!(chain[0].title, "fn alpha() -> u32");
    }

    #[test]
    fn free_standing_comment_is_its_own_block() {
        let src = "\
// alpha
// beta
// gamma

fn f() {}
";
        let r = resolver(src, "x.rs");
        // Blank line below: the run stands alone, and never reaches
        // into a neighbor via a context window.
        let chain = r.enclosing_blocks((2, 2));
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].range, (1, 3));
    }
}
