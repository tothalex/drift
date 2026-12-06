//! Blame on screen: the readout at the right of the code pane's header,
//! and the line-history panel down the right edge.

use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;

use crate::app::App;
use crate::app::blame::{NOT_COMMITTED, Readout, fit_readout, readout_text};

/// Columns kept clear between the header's own text and the readout.
const READOUT_GAP: u16 = 2;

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
