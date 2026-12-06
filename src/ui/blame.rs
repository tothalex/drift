//! Blame on screen: the readout at the right of the code pane's header,
//! and the line-history panel down the right edge.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};

use crate::app::App;
use crate::app::blame::{
    HistoryPicker, NOT_COMMITTED, Readout, fit_readout, history_row, readout_text,
};

/// Columns kept clear between the header's own text and the readout.
const READOUT_GAP: u16 = 2;
/// The history panel's share of the terminal width, and its floor.
const PANEL_PERCENT: u16 = 45;
const PANEL_MIN_WIDTH: u16 = 48;
/// The panel's left margin, matching the pickers' captions.
const MARGIN: u16 = 3;
/// Rows the commit list may take before the message below it scrolls
/// the list instead.
const LIST_ROWS: usize = 10;

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// The blame readout, right-aligned in what the header's path and
/// diffstat (`used` columns) leave free.
pub fn draw_readout(frame: &mut Frame, app: &App, header: Rect, used: u16) {
    let text = match app.blame_readout() {
        Readout::Hidden => return,
        Readout::Loading => "blame…".to_string(),
        Readout::NotCommitted => NOT_COMMITTED.to_string(),
        Readout::Commit(commit) => readout_text(commit, now()),
    };
    let taken = used.saturating_add(READOUT_GAP).min(header.width);
    let area = Rect {
        x: header.x + taken,
        width: header.width - taken,
        ..header
    };
    let Some(text) = fit_readout(&text, area.width as usize) else {
        return;
    };
    let style = Style::default().fg(app.theme.muted);
    frame.render_widget(
        Paragraph::new(Span::styled(text, style)).alignment(Alignment::Right),
        area,
    );
}

/// The line-history panel: the commits behind one line, newest first,
/// over the whole message of the one under the cursor.
pub fn draw_history(frame: &mut Frame, app: &App, history: &HistoryPicker) {
    let screen = frame.area();
    // The status bar stays visible under the panel.
    let height = screen.height.saturating_sub(1);
    let width = (u32::from(screen.width) * u32::from(PANEL_PERCENT) / 100) as u16;
    let width = width.max(PANEL_MIN_WIDTH).min(screen.width);
    let panel = Rect {
        x: screen.x + screen.width - width,
        y: screen.y,
        width,
        height,
    };
    let lines = history_lines(app, history, width, height);
    let background = Style::default().bg(app.theme.panel_bg);
    frame.render_widget(Clear, panel);
    frame.render_widget(Block::new().style(background), panel);
    let list_height = (lines.len() as u16 + 1).min(panel.height);
    let [list, detail] =
        Layout::vertical([Constraint::Length(list_height), Constraint::Min(0)]).areas(panel);
    frame.render_widget(Paragraph::new(lines), list);
    // The message wraps inside its own inset, so continuation lines
    // keep the panel's margin.
    if let Some(step) = history.steps.get(history.cursor) {
        let inset = Rect {
            x: detail.x + MARGIN,
            width: detail.width.saturating_sub(MARGIN + 1),
            ..detail
        };
        frame.render_widget(
            Paragraph::new(step.message.as_str()).wrap(Wrap { trim: false }),
            inset,
        );
    }
}

/// The panel's caption and its commit rows, windowed around the cursor
/// like the flat pickers.
fn history_lines(
    app: &App,
    history: &HistoryPicker,
    width: u16,
    height: u16,
) -> Vec<Line<'static>> {
    let theme = &app.theme;
    let muted = Style::default().fg(theme.muted);
    let title = format!("history of {}", history.title);
    let mut lines = vec![super::picker::caption(app, title)];
    if history.loading {
        lines.push(Line::from(Span::styled("   walking the history…", muted)));
    } else if history.steps.is_empty() {
        lines.push(Line::from(Span::styled(
            "   no history for this line",
            muted,
        )));
    }
    let (offset, rows) = list_window(history.steps.len(), history.cursor, height);
    let now = now();
    let room = width.saturating_sub(MARGIN + 1) as usize;
    for (index, step) in history.steps.iter().enumerate().skip(offset).take(rows) {
        let mut line = Line::from(format!("   {}", history_row(step, now, room)));
        if index == history.cursor {
            line.style = Style::default()
                .bg(theme.select_bg)
                .add_modifier(Modifier::BOLD);
        }
        lines.push(line);
    }
    lines
}

/// Which of `len` commits the list shows — the first one and how many —
/// around `cursor`, in a panel `height` rows tall. The caption and the
/// gap above the message come out of the height, so the cursor's row
/// is never below the screen.
fn list_window(len: usize, cursor: usize, height: u16) -> (usize, usize) {
    let rows = len
        .min(LIST_ROWS)
        .min(usize::from(height.saturating_sub(2)));
    let offset = cursor
        .saturating_sub(rows / 2)
        .min(len.saturating_sub(rows));
    (offset, rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_history_list_keeps_its_cursor_inside_a_short_panel() {
        // Eight rows of panel: the caption, six commits, the gap.
        assert_eq!(list_window(20, 0, 8), (0, 6));
        assert_eq!(list_window(20, 19, 8), (14, 6));
        // Room to spare changes nothing.
        assert_eq!(list_window(20, 19, 40), (10, LIST_ROWS));
        assert_eq!(list_window(3, 1, 40), (0, 3));
    }
}
