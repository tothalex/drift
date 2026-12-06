//! The side-by-side view: the inline view's rows laid out as an old half
//! and a new half around a divider. Display only — the cursor,
//! selections and the row map stay on flat view lines, and the rows
//! themselves come from the inline view's painter.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::app::code_view::RowEntry;
use crate::app::panes::Halves;
use crate::forge::model::Side;
use crate::processor::view::{FlatLine, SplitRow, split_row_of, split_rows};
use crate::ui::CODE_GUTTER;
use crate::ui::diff_view::{self, RowPaint};

/// One half of a pair: its view line and that line's wrapped rows, each
/// with the chars consumed before it.
type Half = (usize, Vec<(Line<'static>, usize)>);

pub fn draw(frame: &mut Frame, app: &mut App, header: Rect, content: Rect, halves: Halves) {
    diff_view::draw_header(frame, app, header);
    let height = content.height as usize;
    let width = content.width as usize;
    let gutter = CODE_GUTTER as usize;
    let view_offset = app.code.view_offset;
    let pending_top = app.code.take_pending_top();
    let (lines, row_map, offset) = {
        let paint = RowPaint::new(app);
        let divider = Style::default().fg(paint.theme.muted);
        let flats: Vec<FlatLine> = app
            .current_view()
            .map(|view| view.flat_lines().collect())
            .unwrap_or_default();
        let rows = split_rows(&flats);
        let row_of = split_row_of(&rows, flats.len());
        let half = |index: Option<usize>, side: Side, cells: u16| -> Option<Half> {
            let index = index?;
            let line = paint.line(index, &flats[index], side);
            let wrapped = diff_view::wrap_line(line, cells as usize, gutter)
                .into_iter()
                .map(|(row, start)| (paint.style_row(index, row), start))
                .collect();
            Some((index, wrapped))
        };
        // The screen rows of one visual row, with their row map entries.
        let build = |at: usize| -> Vec<(Line<'static>, RowEntry)> {
            match rows[at] {
                SplitRow::Full(index) => {
                    let line = paint.line(index, &flats[index], Side::New);
                    diff_view::wrap_line(line, width, gutter)
                        .into_iter()
                        .map(|(row, start)| {
                            let entry = RowEntry::Full((index, start));
                            (paint.style_row(index, row), entry)
                        })
                        .collect()
                }
                SplitRow::Pair { left, right } => join_halves(
                    half(left, Side::Old, halves.left),
                    half(right, Side::New, halves.right),
                    halves,
                    divider,
                ),
            }
        };

        // The inline view's window walk, counted in split rows: about
        // half the pane above the cursor's row, easing off at both ends
        // of the file so the pane stays full. The wheel offset and the
        // click pin count split rows here.
        let cursor_row = row_of.get(paint.cursor).copied().unwrap_or(0);
        let centered = centered_top(|at| build(at).len(), cursor_row, height);
        // The pin is a view line; its split row is what stays on top.
        let pinned = pending_top.and_then(|line| row_of.get(line).copied());
        let top = scrolled_top(centered, view_offset, pinned, rows.len());
        let (shown, first) = window(build, rows.len(), top, height);
        let (lines, map): (Vec<_>, Vec<_>) = shown.into_iter().unzip();
        (lines, map, first as isize - centered as isize)
    };
    app.code.view_offset = offset;
    app.code.row_map = row_map;
    frame.render_widget(Paragraph::new(lines), content);
}

/// The visual row that puts about half the pane above `cursor`: walk up
/// while the rows above it still fit in that half.
fn centered_top(height_of: impl Fn(usize) -> usize, cursor: usize, pane: usize) -> usize {
    let mut top = cursor;
    let mut above = 0;
    while top > 0 {
        let h = height_of(top - 1);
        if above + h > pane / 2 {
            break;
        }
        top -= 1;
        above += h;
    }
    top
}

/// The window's first visual row: the wheel offsets the centered row,
/// and a row pinned by a click overrides both.
fn scrolled_top(centered: usize, offset: isize, pinned: Option<usize>, total: usize) -> usize {
    pinned
        .unwrap_or_else(|| centered.saturating_add_signed(offset))
        .min(total.saturating_sub(1))
}

/// The pane's screen rows for a window whose first split row is `top`:
/// the rows from `top` down and, where the file ends before the pane is
/// full, earlier rows pulled in above them. Also the row the next frame
/// starts from to draw this window again.
fn window<T>(
    build: impl Fn(usize) -> Vec<T>,
    total: usize,
    mut top: usize,
    height: usize,
) -> (Vec<T>, usize) {
    let mut shown = Vec::with_capacity(height);
    let mut at = top;
    while at < total && shown.len() < height {
        for row in build(at) {
            if shown.len() == height {
                break;
            }
            shown.push(row);
        }
        at += 1;
    }
    while shown.len() < height && top > 0 {
        top -= 1;
        for (nth, row) in build(top).into_iter().enumerate() {
            shown.insert(nth, row);
        }
    }
    // A bottom-anchored pull may overshoot; the pulled-in row then
    // shows only its tail. Starting the next frame at that row would
    // show it whole and push the file's end off the pane, so the row
    // below it is the one handed back.
    if shown.len() > height {
        let cut = shown.len() - height;
        shown.drain(..cut);
        top += 1;
    }
    (shown, top)
}

/// Zip two halves into screen rows. The pair is as tall as its taller
/// half; where a half has no row — the blank facing an unpaired line, or
/// a half that wrapped to fewer rows — its cells stay blank and its side
/// of the entry is `None`.
fn join_halves(
    left: Option<Half>,
    right: Option<Half>,
    halves: Halves,
    divider: Style,
) -> Vec<(Line<'static>, RowEntry)> {
    let (left_line, left_rows) = left.unzip();
    let (right_line, right_rows) = right.unzip();
    let mut left_rows = left_rows.unwrap_or_default().into_iter();
    let mut right_rows = right_rows.unwrap_or_default().into_iter();
    let height = left_rows.len().max(right_rows.len());
    (0..height)
        .map(|_| {
            let (left_row, left_start) = left_rows.next().unzip();
            let (right_row, right_start) = right_rows.next().unzip();
            let mut spans = fit(left_row, halves.left);
            spans.push(Span::styled("│", divider));
            spans.extend(fit(right_row, halves.right));
            let entry = RowEntry::Halves {
                left: left_line.zip(left_start),
                right: right_line.zip(right_start),
                right_x: halves.right_x,
            };
            (Line::from(spans), entry)
        })
        .collect()
}

/// The cells of one half on one screen row, exactly `cells` wide. Both
/// halves share a `Line`, so the row's own style (cursorline, selection)
/// is folded into its spans and its padding rather than left on the
/// line, where it would cross the divider.
///
/// The width is what the terminal widget draws, which is not always
/// what `wrap_line` counted: control chars are never drawn, and a
/// cluster is as wide as its whole (an emoji with a variation selector
/// takes two cells). Padding by any other count would move the divider
/// on that row, so the row is measured cluster by cluster and clipped
/// where it would cross into the other half.
fn fit(row: Option<Line<'static>>, cells: u16) -> Vec<Span<'static>> {
    let cells = cells as usize;
    let Some(row) = row else {
        return vec![Span::raw(" ".repeat(cells))];
    };
    let style = row.style;
    let mut used = 0;
    let mut spans = Vec::with_capacity(row.spans.len() + 1);
    for span in &row.spans {
        let mut drawn = String::new();
        for cluster in span.styled_graphemes(Style::default()) {
            let wide = cluster.symbol.width();
            if used + wide > cells {
                break;
            }
            drawn.push_str(cluster.symbol);
            used += wide;
        }
        spans.push(Span::styled(drawn, style.patch(span.style)));
    }
    spans.push(Span::styled(" ".repeat(cells - used), style));
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    const HALVES: Halves = Halves {
        left: 8,
        right_x: 9,
        right: 8,
    };

    fn half(line: usize, rows: &[(&str, usize)]) -> Option<Half> {
        let rows = rows
            .iter()
            .map(|(text, start)| (Line::from(text.to_string()), *start))
            .collect();
        Some((line, rows))
    }

    fn texts(rows: &[(Line<'static>, RowEntry)]) -> Vec<String> {
        rows.iter()
            .map(|(line, _)| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn entries(rows: &[(Line<'static>, RowEntry)]) -> Vec<RowEntry> {
        rows.iter().map(|(_, entry)| *entry).collect()
    }

    #[test]
    fn a_pair_is_as_tall_as_its_taller_half() {
        let rows = join_halves(
            half(3, &[("old", 0)]),
            half(5, &[("new one", 0), ("  two", 9), ("  three", 14)]),
            HALVES,
            Style::default(),
        );
        assert_eq!(
            texts(&rows),
            vec![
                "old     │new one ",
                "        │  two   ",
                "        │  three "
            ]
        );
        // Under the shorter half the entry names only the other one.
        assert_eq!(
            entries(&rows),
            vec![
                RowEntry::Halves {
                    left: Some((3, 0)),
                    right: Some((5, 0)),
                    right_x: 9
                },
                RowEntry::Halves {
                    left: None,
                    right: Some((5, 9)),
                    right_x: 9
                },
                RowEntry::Halves {
                    left: None,
                    right: Some((5, 14)),
                    right_x: 9
                },
            ]
        );
    }

    #[test]
    fn an_unpaired_line_faces_blank_cells() {
        let rows = join_halves(half(3, &[("gone", 0)]), None, HALVES, Style::default());
        assert_eq!(texts(&rows), vec!["gone    │        "]);
        assert_eq!(
            entries(&rows),
            vec![RowEntry::Halves {
                left: Some((3, 0)),
                right: None,
                right_x: 9
            }]
        );
    }

    #[test]
    fn a_row_background_stays_on_its_own_half() {
        let mut line = Line::from("old");
        line.style = Style::default().bg(Color::Blue);
        let rows = join_halves(
            Some((3, vec![(line, 0)])),
            half(5, &[("new", 0)]),
            HALVES,
            Style::default(),
        );
        let (joined, _) = &rows[0];
        // The text and its padding carry the cursorline; the divider and
        // the right half do not, and nothing is left on the line itself.
        assert_eq!(joined.spans[0].style.bg, Some(Color::Blue));
        assert_eq!(joined.spans[1].style.bg, Some(Color::Blue));
        assert!(joined.spans[2..].iter().all(|span| span.style.bg.is_none()));
        assert_eq!(joined.style, Style::default());
    }

    #[test]
    fn every_screen_row_fills_the_pane_exactly() {
        // Wide chars pad by cells, not chars.
        let rows = join_halves(
            half(1, &[("日本語", 0), ("x", 3)]),
            half(2, &[("ab", 0)]),
            HALVES,
            Style::default(),
        );
        for (line, _) in &rows {
            assert_eq!(line.width(), 17);
        }
    }

    #[test]
    fn a_char_the_pane_never_draws_takes_no_cell_of_its_half() {
        let rows = join_halves(
            half(1, &[("a\u{c}b", 0)]),
            half(2, &[("new", 0)]),
            HALVES,
            Style::default(),
        );
        assert_eq!(texts(&rows), vec!["ab      │new     "]);
    }

    #[test]
    fn a_row_drawn_wider_than_its_half_is_clipped_at_the_divider() {
        // Each sign draws two cells wide but wraps as one, so a wrapped
        // row can hold more than its half shows.
        let rows = join_halves(
            half(1, &[("⚠\u{fe0f}⚠\u{fe0f}⚠\u{fe0f}⚠\u{fe0f}⚠\u{fe0f}", 0)]),
            half(2, &[("abc日本語", 0)]),
            HALVES,
            Style::default(),
        );
        // A wide char that would straddle the edge leaves its cell blank.
        assert_eq!(
            texts(&rows),
            vec!["⚠\u{fe0f}⚠\u{fe0f}⚠\u{fe0f}⚠\u{fe0f}│abc日本 "]
        );
    }

    #[test]
    fn the_window_centers_on_the_cursor_by_wrapped_heights() {
        assert_eq!(centered_top(|_| 1, 50, 20), 40);
        // Rows two screen rows tall: only five fit in the half above.
        assert_eq!(centered_top(|_| 2, 50, 20), 45);
        // One tall row just above the cursor takes most of that half.
        assert_eq!(centered_top(|at| if at == 49 { 9 } else { 1 }, 50, 20), 48);
        // Near the top of the file there is nothing more to walk up to.
        assert_eq!(centered_top(|_| 1, 3, 20), 0);
    }

    #[test]
    fn the_wheel_offsets_the_centered_row_and_a_click_pins_it() {
        assert_eq!(scrolled_top(40, 3, None, 100), 43);
        assert_eq!(scrolled_top(40, -3, None, 100), 37);
        // The offset stops at both ends of the file.
        assert_eq!(scrolled_top(40, -50, None, 100), 0);
        assert_eq!(scrolled_top(40, 500, None, 100), 99);
        // A pinned row overrides the centering and the offset.
        assert_eq!(scrolled_top(40, 3, Some(7), 100), 7);
        assert_eq!(scrolled_top(0, 0, None, 0), 0);
    }

    /// Screen rows as (split row, nth screen row of it), for split rows
    /// of these heights.
    fn rows_of(heights: &[usize]) -> impl Fn(usize) -> Vec<(usize, usize)> + '_ {
        move |at| (0..heights[at]).map(|nth| (at, nth)).collect()
    }

    #[test]
    fn the_window_fills_the_pane_down_from_its_top_row() {
        let (shown, first) = window(rows_of(&[1, 2, 2, 1]), 4, 1, 3);
        // The pane ends inside the third row.
        assert_eq!(shown, vec![(1, 0), (1, 1), (2, 0)]);
        assert_eq!(first, 1);
    }

    #[test]
    fn a_window_past_the_end_of_the_file_pulls_rows_in_above() {
        let (shown, first) = window(rows_of(&[1, 1, 1, 1, 1]), 5, 4, 3);
        assert_eq!(shown, vec![(2, 0), (3, 0), (4, 0)]);
        assert_eq!(first, 2);
        // A file shorter than the pane shows whole.
        let (shown, first) = window(rows_of(&[1, 2]), 2, 1, 9);
        assert_eq!(shown, vec![(0, 0), (1, 0), (1, 1)]);
        assert_eq!(first, 0);
    }

    #[test]
    fn a_window_cut_at_the_end_of_the_file_draws_the_same_again() {
        // Pulling the three-row line in overshoots the pane by two, so
        // only its last row shows.
        let heights = [1, 3, 1, 1, 1];
        let (shown, first) = window(rows_of(&heights), 5, 4, 4);
        assert_eq!(shown, vec![(1, 2), (2, 0), (3, 0), (4, 0)]);
        // The next frame starts from the row handed back.
        assert_eq!(window(rows_of(&heights), 5, first, 4), (shown, first));
    }
}
