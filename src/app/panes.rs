//! Pane geometry: the rendered rectangles (for mouse hit-testing), the
//! resizable tree/code split, and the code pane's side-by-side halves.

use ratatui::layout::{Position, Rect};

use crate::ui::CODE_GUTTER;

pub struct PaneLayout {
    /// Content rectangles from the last render.
    pub tree_area: Rect,
    pub code_area: Rect,
    /// Full pane row (tree + gap + code) and the divider column within it.
    pub main_area: Rect,
    pub divider_x: u16,
    /// Tree pane width as a percentage of the window.
    pub split_percent: u16,
    /// The tree pane is shown; hidden gives the code the full width.
    pub tree_visible: bool,
    /// The divider is being dragged.
    pub resizing: bool,
}

impl Default for PaneLayout {
    fn default() -> Self {
        PaneLayout::new()
    }
}

impl PaneLayout {
    pub fn new() -> PaneLayout {
        PaneLayout {
            tree_area: Rect::default(),
            code_area: Rect::default(),
            main_area: Rect::default(),
            divider_x: 0,
            // Wide enough for the grouped tree, a level deeper than
            // plain directories, to keep names whole.
            split_percent: 20,
            tree_visible: true,
            resizing: false,
        }
    }

    pub fn on_divider(&self, position: Position) -> bool {
        self.tree_visible
            && self.main_area.contains(position)
            && (i32::from(position.x) - i32::from(self.divider_x)).abs() <= 1
    }

    pub fn resize(&mut self, delta: isize) {
        self.split_percent = (self.split_percent as isize + delta).clamp(10, 85) as u16;
    }

    pub fn drag(&mut self, column: u16) {
        if self.main_area.width == 0 {
            return;
        }
        let rel = u32::from(column.saturating_sub(self.main_area.x));
        let percent = (rel * 100 / u32::from(self.main_area.width)) as isize;
        self.split_percent = percent.clamp(10, 85) as u16;
    }
}

/// The narrowest half the code pane splits into: five gutters wide, so
/// the gutter takes at most a fifth of a half and 24 cells stay for
/// code.
pub const MIN_HALF_WIDTH: u16 = 5 * CODE_GUTTER;

/// The narrowest code pane that splits: two halves and the divider.
pub const MIN_SPLIT_WIDTH: u16 = 2 * MIN_HALF_WIDTH + 1;

/// The code pane as two halves around a one-cell divider, in pane
/// columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Halves {
    /// Cells of the left half, which starts at column 0.
    pub left: u16,
    /// Column where the right half starts; the divider is the cell
    /// before it.
    pub right_x: u16,
    /// Cells of the right half.
    pub right: u16,
}

/// Split a code pane `width` cells wide, or `None` when a half would be
/// narrower than [`MIN_HALF_WIDTH`]. An odd cell goes to the right half.
pub fn code_halves(width: u16) -> Option<Halves> {
    let left = width.saturating_sub(1) / 2;
    (left >= MIN_HALF_WIDTH).then(|| Halves {
        left,
        right_x: left + 1,
        right: width - 1 - left,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pane_splits_into_two_halves_around_a_divider() {
        assert_eq!(
            code_halves(101),
            Some(Halves {
                left: 50,
                right_x: 51,
                right: 50
            })
        );
        // The odd cell goes to the right half.
        assert_eq!(
            code_halves(100),
            Some(Halves {
                left: 49,
                right_x: 50,
                right: 50
            })
        );
        for width in MIN_SPLIT_WIDTH..=400 {
            let halves = code_halves(width).unwrap();
            assert_eq!(halves.left + 1 + halves.right, width);
            assert_eq!(halves.right_x, halves.left + 1);
        }
    }

    #[test]
    fn a_pane_too_narrow_for_two_halves_does_not_split() {
        assert_eq!(MIN_SPLIT_WIDTH, 61);
        assert_eq!(code_halves(60), None);
        assert_eq!(code_halves(0), None);
        assert_eq!(
            code_halves(61),
            Some(Halves {
                left: 30,
                right_x: 31,
                right: 30
            })
        );
        // An 80-column terminal with the tree at its default width
        // leaves the code pane 62 cells.
        assert_eq!(
            code_halves(62),
            Some(Halves {
                left: 30,
                right_x: 31,
                right: 31
            })
        );
    }
}
