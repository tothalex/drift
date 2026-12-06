mod compose;
mod diff_view;
mod fetch_prompt;
mod file_list;
mod help;
mod icons;
mod lang_prompt;
mod peek;
mod picker;
mod split_view;
mod status_bar;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Clear, Paragraph};

use crate::app::App;
use crate::theme::Theme;

/// Columns before the code text: accent bar (1) + line number (4) + gap (1).
pub const CODE_GUTTER: u16 = 6;

/// The focused pane's header lights up: cursor keys act there.
fn header_style(theme: &Theme, focused: bool) -> Style {
    if focused {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.muted)
    }
}

/// Draw a centered floating panel over the app: clear the area, paint
/// the shared panel background. All overlays center identically. The
/// rect it landed in comes back — the board hangs its tooltip off it.
fn draw_panel(frame: &mut Frame, theme: &Theme, lines: Vec<Line<'static>>, width: u16) -> Rect {
    let area = frame.area();
    let width = width.min(area.width);
    let height = (lines.len() as u16 + 1).min(area.height);
    let panel = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, panel);
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(theme.panel_bg)),
        panel,
    );
    panel
}

/// First case-insensitive occurrence of `query_lower` in `content`, as a
/// byte range — guarded against lowercasing shifting char boundaries.
fn search_range(content: &str, query_lower: &str) -> Option<(usize, usize)> {
    let start = content.to_lowercase().find(query_lower)?;
    let end = start + query_lower.len();
    content.get(start..end).map(|_| (start, end))
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let [main, status] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
    // A hidden tree gives the code pane the full width (and no divider).
    let sidebar_width = if app.layout.tree_visible {
        Constraint::Percentage(app.layout.split_percent)
    } else {
        Constraint::Length(0)
    };
    let [sidebar, diff] = Layout::horizontal([sidebar_width, Constraint::Fill(1)])
        .spacing(if app.layout.tree_visible { 1 } else { 0 })
        .areas(main);

    let (tree_header, tree_content) = pane_areas(sidebar);
    let (code_header, code_content) = pane_areas(diff);

    // Geometry for mouse hit-testing: pane contents and the divider gap.
    app.layout.tree_area = tree_content;
    app.layout.code_area = code_content;
    app.layout.main_area = main;
    app.layout.divider_x = diff.x.saturating_sub(1);
    // A freshly opened view starts with its cursor on the middle line.
    app.apply_pending_center();

    if app.layout.tree_visible {
        file_list::draw(frame, app, tree_header, tree_content);
    }
    // An open peek replaces the code pane: the block as it reads now,
    // new side only. The diff comes back when it closes.
    if app.peek().is_some() {
        peek::draw(frame, app, code_header, code_content);
    } else if let Some(halves) = app.split_halves() {
        app.code.drawing_split(true);
        split_view::draw(frame, app, code_header, code_content, halves);
    } else {
        app.code.drawing_split(false);
        diff_view::draw(frame, app, code_header, code_content);
    }
    status_bar::draw(frame, app, status);
    // The clipped-name tooltip stays under the modal overlays.
    if app.layout.tree_visible
        && !app.help_open()
        && app.picker().is_none()
        && app.compose().is_none()
        && app.peek().is_none()
    {
        file_list::draw_path_tooltip(frame, app);
    }
    if app.help_open() {
        help::draw(frame, app);
    }
    lang_prompt::draw(frame, app);
    fetch_prompt::draw(frame, app);
    picker::draw(frame, app);
    compose::draw(frame, app);
}

/// Header row + content area of a pane, with a one-column left margin.
fn pane_areas(area: Rect) -> (Rect, Rect) {
    let area = Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(1),
        ..area
    };
    let [header, _, content] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(area);
    (header, content)
}
