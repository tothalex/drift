//! The `?` keybinding overlay: a floating panel in the middle of the
//! screen, closed by any key. Borderless like the rest of the UI — a
//! slightly lifted background delineates it. Key rows come from the
//! keymap, so they can't drift from the actual bindings.

use ratatui::Frame;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::App;
use crate::ui::draw_panel;

/// Behaviors that aren't single-action bindings.
const EXTRA_ROWS: &[(&str, &str)] = &[
    ("1-9…", "repeat count, vim-style (10j)"),
    ("", ""),
    ("wheel", "scrolls the view; cursor stays put"),
    ("click", "opens a file / folds a folder"),
    ("drag", "select text; copies on release"),
];

/// Blank columns left of the keys and right of the longest row.
const MARGIN: usize = 3;

/// The key column is never narrower than this, so a keymap of short
/// keys still reads as two columns.
const KEYS_MIN: usize = 8;

pub fn draw(frame: &mut Frame, app: &App) {
    let mut rows: Vec<(String, &str)> = app.keymap.help_rows();
    rows.extend(EXTRA_ROWS.iter().map(|(k, v)| (k.to_string(), *v)));
    let (lines, width) = layout(&rows, Style::default().fg(app.theme.muted));
    draw_panel(frame, &app.theme, lines, width);
}

/// The rows as panel lines, and the panel width that shows the longest
/// of them whole. Both columns size to their content: keys can be
/// rebound to anything, and a description is only useful unclipped.
fn layout(rows: &[(String, &str)], description: Style) -> (Vec<Line<'static>>, u16) {
    let keys_width = rows
        .iter()
        .map(|(keys, _)| keys.chars().count())
        .max()
        .unwrap_or(0)
        .max(KEYS_MIN);
    let mut lines = vec![Line::default()];
    for (keys, action) in rows {
        lines.push(Line::from(vec![
            Span::raw(format!("{:MARGIN$}{keys:<keys_width$} ", "")),
            Span::styled(action.to_string(), description),
        ]));
    }
    let longest = lines.iter().map(Line::width).max().unwrap_or(0);
    (lines, (longest + MARGIN) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_is_as_wide_as_its_longest_row_needs() {
        let rows = vec![
            ("j / k".to_string(), "move"),
            (
                "f".to_string(),
                "a description well past any fixed panel width there was",
            ),
        ];
        let (lines, width) = layout(&rows, Style::default());
        let longest = MARGIN + KEYS_MIN + 1 + rows[1].1.chars().count();
        assert_eq!(lines[2].width(), longest);
        assert_eq!(width as usize, longest + MARGIN);
    }

    #[test]
    fn a_long_rebound_key_widens_its_column_for_every_row() {
        let rows = vec![
            ("ctrl-pagedown / ctrl-pageup".to_string(), "jump"),
            ("j".to_string(), "down"),
        ];
        let (lines, _) = layout(&rows, Style::default());
        let column = |line: &Line| line.spans[0].content.chars().count();
        assert_eq!(column(&lines[1]), column(&lines[2]));
        assert!(lines[1].spans[0].content.ends_with("ctrl-pageup "));
    }
}
