//! Code-view state: the centered cursor, free-scroll offset, and the two
//! selection kinds (visual line mode and mouse char selection).

use crate::app::panes::{MIN_SPLIT_WIDTH, code_halves};
use crate::ui::CODE_GUTTER;

/// (view line, character column) — a text position in the code view.
pub type TextPos = (usize, usize);

/// What one run of cells in a screen row shows: (view line, chars of
/// that line consumed before the row).
pub type RowSeg = (usize, usize);

/// One screen row of the code pane as the renderer laid it out — what a
/// mouse position is translated back to text through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowEntry {
    /// One view line across the whole pane: every row of the inline
    /// view, and a side-by-side row that spans both halves.
    Full(RowSeg),
    /// A side-by-side row. `left` starts at the pane's first column and
    /// `right` at column `right_x`, one cell past the divider. `None` is
    /// a half with nothing on this row: the blank facing an unpaired
    /// line, or the space under a half that wrapped to fewer rows.
    Halves {
        left: Option<RowSeg>,
        right: Option<RowSeg>,
        right_x: u16,
    },
}

impl RowEntry {
    /// The text position under pane column `col`. Gutter cells read as
    /// the first char the row shows. A blank half answers for the half
    /// beside it — left of the right half is its first char, right of
    /// the left half (the divider included) its last cell — so no cell
    /// of the pane is dead to the mouse.
    pub fn locate(self, col: u16) -> TextPos {
        let at = |(line, start): RowSeg, col: u16| {
            let gutter = CODE_GUTTER as usize;
            (
                line,
                start.saturating_sub(gutter) + (col as usize).saturating_sub(gutter),
            )
        };
        match self {
            RowEntry::Full(seg) => at(seg, col),
            RowEntry::Halves {
                left,
                right,
                right_x,
            } => match (left, right) {
                (_, Some(seg)) if col >= right_x => at(seg, col - right_x),
                (Some(seg), _) => at(seg, col.min(right_x.saturating_sub(2))),
                (None, Some(seg)) => at(seg, 0),
                (None, None) => (0, 0),
            },
        }
    }

    /// A view line this row shows — the left one where there are two,
    /// which share a split row either way.
    pub fn line(self) -> usize {
        let seg = match self {
            RowEntry::Full(seg) => Some(seg),
            RowEntry::Halves { left, right, .. } => left.or(right),
        };
        seg.map_or(0, |(line, _)| line)
    }

    /// Is this the first screen row of what it shows, rather than a
    /// wrapped continuation?
    pub fn starts_row(self) -> bool {
        match self {
            RowEntry::Full((_, start)) => start == 0,
            RowEntry::Halves { left, right, .. } => {
                left.into_iter().chain(right).all(|(_, start)| start == 0)
            }
        }
    }
}

/// How the code pane lays a diff out: removed lines above the added
/// ones, or the old side beside the new.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffLayout {
    #[default]
    Inline,
    Split,
}

impl DiffLayout {
    /// The layout `|` flips to.
    pub fn other(self) -> DiffLayout {
        match self {
            DiffLayout::Inline => DiffLayout::Split,
            DiffLayout::Split => DiffLayout::Inline,
        }
    }

    /// The `[diff] layout` config value naming this layout, and its
    /// name in notices.
    pub fn name(self) -> &'static str {
        match self {
            DiffLayout::Inline => "inline",
            DiffLayout::Split => "split",
        }
    }

    /// Parse the config value; `None` for anything else.
    pub fn parse(name: &str) -> Option<DiffLayout> {
        [DiffLayout::Inline, DiffLayout::Split]
            .into_iter()
            .find(|layout| layout.name() == name)
    }

    /// What `|` reports: the layout now on, and — when that is split but
    /// a code pane `pane_width` cells wide cannot hold two halves — why
    /// the pane still reads inline. That case only arises in a narrow
    /// terminal, where the status bar clips a notice at its edge: what
    /// the pane shows comes first and the text stays short.
    pub fn notice(self, pane_width: u16) -> String {
        if self == DiffLayout::Split && code_halves(pane_width).is_none() {
            return format!("diff: inline (split needs {MIN_SPLIT_WIDTH} cols, has {pane_width})");
        }
        format!("diff: {}", self.name())
    }
}

pub struct CodeView {
    /// Cursor line within the view's flattened lines; the viewport keeps
    /// it centered.
    pub cursor: usize,
    /// Free-scroll offset on top of the centered position (mouse wheel);
    /// reset by any cursor motion, re-clamped by the renderer (only it
    /// knows wrapped line heights). It counts the rows of the renderer
    /// that wrote it: view lines inline, split rows side by side.
    pub view_offset: isize,
    /// Did the side-by-side renderer write `view_offset`?
    split_offset: bool,
    /// What the last render put on each visual row — long lines wrap, so
    /// screen rows and view lines don't map 1:1. The basis for
    /// translating mouse coordinates to text positions. One entry per
    /// screen row. Written by the renderer.
    pub row_map: Vec<RowEntry>,
    /// Visual mode: anchor line of the selection (`v` toggles).
    pub select_anchor: Option<usize>,
    /// Mouse drag-selection, char-precise (press position, drag position).
    pub mouse_sel: Option<(TextPos, TextPos)>,
    /// A new view was loaded: center the cursor at the next render, where
    /// the viewport geometry is known.
    pending_center: bool,
    /// A click moved the cursor: the next render must keep this view line
    /// as its top row instead of re-centering, so the text stays put
    /// under the pointer.
    pending_top: Option<usize>,
}

impl Default for CodeView {
    fn default() -> Self {
        CodeView::new()
    }
}

impl CodeView {
    pub fn new() -> CodeView {
        CodeView {
            cursor: 0,
            view_offset: 0,
            split_offset: false,
            row_map: Vec::new(),
            select_anchor: None,
            mouse_sel: None,
            pending_center: true,
            pending_top: None,
        }
    }

    /// A different view is about to show: selections die, the cursor
    /// re-centers.
    pub fn reset_for_new_view(&mut self) {
        self.pending_center = true;
        self.pending_top = None;
        self.select_anchor = None;
        self.mouse_sel = None;
        self.view_offset = 0;
    }

    pub fn move_cursor(&mut self, delta: isize, len: usize) {
        let last = len.saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
        // Cursor motion snaps the view back to centering on it.
        self.view_offset = 0;
    }

    pub fn jump(&mut self, target: usize, len: usize) {
        self.cursor = target.min(len.saturating_sub(1));
        self.view_offset = 0;
    }

    /// Mouse click: place the cursor on a view line without scrolling —
    /// the top row stays where the last render put it. A pane anchored
    /// at the end of the file may start inside a wrapped line; the pin
    /// is then the first row shown whole, and the renderer pulls the
    /// same tail in above it.
    pub fn click_cursor(&mut self, line: usize, len: usize) {
        let map = &self.row_map;
        let top = map.iter().find(|entry| entry.starts_row()).or(map.first());
        self.pending_top = top.map(|entry| entry.line());
        self.cursor = line.min(len.saturating_sub(1));
        self.view_offset = 0;
    }

    /// The view line the next render must keep as its top row, if a
    /// click anchored one. Consumed by the renderer.
    pub fn take_pending_top(&mut self) -> Option<usize> {
        self.pending_top.take()
    }

    /// The text position under a cell of the pane; `row` and `col` count
    /// from its top-left corner. A row below the last one reads as the
    /// last.
    pub fn text_at(&self, row: usize, col: u16) -> TextPos {
        self.row_map
            .get(row)
            .or(self.row_map.last())
            .copied()
            .unwrap_or(RowEntry::Full((0, 0)))
            .locate(col)
    }

    /// Scroll the viewport without moving the cursor; the cursor may
    /// leave the visible window. The renderer clamps to the content and
    /// normalizes the offset back — wrapped line heights live there.
    pub fn scroll_view(&mut self, delta: isize) {
        self.view_offset += delta;
    }

    /// Which renderer draws the diff next. The pane can change renderer
    /// with no key pressed — a resize or the tree taking columns moves
    /// it across the width two halves need — and an offset counted in
    /// the other one's rows would scroll to an unrelated place.
    pub fn drawing_split(&mut self, split: bool) {
        if self.split_offset != split {
            self.split_offset = split;
            self.view_offset = 0;
        }
    }

    /// Place the cursor on the middle line of the viewport — or of the
    /// content, when the view is shorter than half the viewport.
    pub fn apply_pending_center(&mut self, viewport: usize, len: usize) {
        if self.pending_center {
            self.pending_center = false;
            self.cursor = (viewport / 2).min(len / 2);
            self.view_offset = 0;
        }
    }

    /// Ordered visual-selection range, while `v` mode is active.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let anchor = self.select_anchor?;
        Some((anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    pub fn toggle_visual(&mut self) {
        self.select_anchor = match self.select_anchor {
            Some(_) => None,
            None => Some(self.cursor),
        };
    }

    /// Normalized (start ≤ end) mouse selection, while a drag is active.
    pub fn mouse_selection(&self) -> Option<(TextPos, TextPos)> {
        let (a, b) = self.mouse_sel?;
        Some(if a <= b { (a, b) } else { (b, a) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_moves_cursor_and_pins_the_top_row() {
        let mut code = CodeView::new();
        code.row_map = vec![
            RowEntry::Full((10, 0)),
            RowEntry::Full((11, 0)),
            RowEntry::Full((11, 80)),
            RowEntry::Full((12, 0)),
        ];
        code.view_offset = 5;
        code.click_cursor(12, 100);
        assert_eq!(code.cursor, 12);
        assert_eq!(code.view_offset, 0);
        assert_eq!(code.take_pending_top(), Some(10));
        assert_eq!(code.take_pending_top(), None);
    }

    #[test]
    fn click_clamps_to_the_last_view_line() {
        let mut code = CodeView::new();
        code.click_cursor(50, 10);
        assert_eq!(code.cursor, 9);
    }

    #[test]
    fn new_view_drops_the_click_anchor() {
        let mut code = CodeView::new();
        code.row_map = vec![RowEntry::Full((3, 0))];
        code.click_cursor(3, 10);
        code.reset_for_new_view();
        assert_eq!(code.take_pending_top(), None);
    }

    /// Left half in columns 0..=39, divider in 40, right half from 41.
    const PAIR: RowEntry = RowEntry::Halves {
        left: Some((7, 0)),
        right: Some((9, 0)),
        right_x: 41,
    };

    #[test]
    fn a_full_row_reads_like_the_old_pair() {
        // A row's start counts the gutter's chars; a column counts its
        // cells. Both come off before the two add up.
        let gutter = CODE_GUTTER as usize;
        for start in [0usize, 6, 80, 154] {
            for col in [0u16, 3, 6, 7, 40, 200] {
                let old = start.saturating_sub(gutter) + col.saturating_sub(CODE_GUTTER) as usize;
                assert_eq!(
                    RowEntry::Full((4, start)).locate(col),
                    (4, old),
                    "start {start}, col {col}"
                );
            }
        }
    }

    #[test]
    fn a_pointer_reads_the_half_it_is_over() {
        // Gutter cells read as the first char the row shows.
        assert_eq!(PAIR.locate(0), (7, 0));
        assert_eq!(PAIR.locate(10), (7, 4));
        assert_eq!(PAIR.locate(39), (7, 33));
        // The divider reads as the left half's last cell.
        assert_eq!(PAIR.locate(40), (7, 33));
        assert_eq!(PAIR.locate(41), (9, 0));
        assert_eq!(PAIR.locate(51), (9, 4));
    }

    #[test]
    fn a_blank_half_answers_for_the_half_beside_it() {
        let removed_only = RowEntry::Halves {
            left: Some((7, 0)),
            right: None,
            right_x: 41,
        };
        // Right of an unpaired removed line: its last cell.
        assert_eq!(removed_only.locate(60), (7, 33));
        // The third wrapped row of an added line whose left half is
        // blank; the row starts 30 chars into the line, gutter included.
        let added_only = RowEntry::Halves {
            left: None,
            right: Some((9, 30)),
            right_x: 41,
        };
        // Left of it: the first char the row shows.
        assert_eq!(added_only.locate(5), (9, 24));
        assert_eq!(added_only.locate(49), (9, 26));
    }

    #[test]
    fn a_row_below_the_map_reads_as_the_last_one() {
        let mut code = CodeView::new();
        // No rows yet: the pointer still resolves.
        assert_eq!(code.text_at(3, 10), (0, 4));
        code.row_map = vec![RowEntry::Full((5, 0)), RowEntry::Full((6, 0))];
        assert_eq!(code.text_at(1, 10), (6, 4));
        assert_eq!(code.text_at(9, 10), (6, 4));
    }

    #[test]
    fn a_click_pins_whichever_line_the_top_row_shows() {
        let mut code = CodeView::new();
        code.row_map = vec![RowEntry::Halves {
            left: None,
            right: Some((14, 30)),
            right_x: 41,
        }];
        code.click_cursor(20, 100);
        assert_eq!(code.take_pending_top(), Some(14));
    }

    #[test]
    fn a_click_under_a_cut_top_row_pins_the_first_whole_row() {
        let mut code = CodeView::new();
        // The pane starts inside line 14: its last wrapped row is on top.
        code.row_map = vec![
            RowEntry::Halves {
                left: None,
                right: Some((14, 30)),
                right_x: 41,
            },
            RowEntry::Halves {
                left: Some((15, 0)),
                right: Some((16, 0)),
                right_x: 41,
            },
            RowEntry::Full((17, 0)),
        ];
        code.click_cursor(17, 100);
        assert_eq!(code.take_pending_top(), Some(15));
    }

    #[test]
    fn the_wheel_offset_does_not_outlive_the_renderer_that_counted_it() {
        let mut code = CodeView::new();
        code.view_offset = 30;
        // The inline renderer drew the last frame and draws this one.
        code.drawing_split(false);
        assert_eq!(code.view_offset, 30);
        code.drawing_split(true);
        assert_eq!(code.view_offset, 0);
        code.view_offset = 12;
        code.drawing_split(true);
        assert_eq!(code.view_offset, 12);
        code.drawing_split(false);
        assert_eq!(code.view_offset, 0);
    }

    #[test]
    fn the_narrow_pane_notice_leads_with_the_layout_on_screen() {
        // The status bar clips a notice at the terminal's edge, and this
        // one only shows in a narrow terminal.
        let narrow = DiffLayout::Split.notice(38);
        assert!(narrow.starts_with("diff: inline"), "{narrow}");
        assert!(narrow.len() <= 44, "{narrow}");
    }

    #[test]
    fn the_diff_layout_flips_and_names_itself() {
        assert_eq!(DiffLayout::default(), DiffLayout::Inline);
        assert_eq!(DiffLayout::Inline.other(), DiffLayout::Split);
        assert_eq!(DiffLayout::Split.other(), DiffLayout::Inline);
        assert_eq!(DiffLayout::Inline.name(), "inline");
        assert_eq!(DiffLayout::Split.name(), "split");
    }

    #[test]
    fn the_layout_notice_says_why_a_narrow_pane_stays_inline() {
        assert_eq!(DiffLayout::Inline.notice(200), "diff: inline");
        assert_eq!(DiffLayout::Split.notice(200), "diff: split");
        assert_eq!(DiffLayout::Split.notice(61), "diff: split");
        let narrow = DiffLayout::Split.notice(50);
        assert!(
            narrow.contains("61") && narrow.contains("50") && narrow.contains("inline"),
            "{narrow}"
        );
        // The inline layout fits any pane.
        assert_eq!(DiffLayout::Inline.notice(50), "diff: inline");
    }
}
