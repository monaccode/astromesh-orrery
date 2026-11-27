//! Drawing: tab bar, bordered panes with an emulated screen inside, and the status bar.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::app::{App, Mode};
use crate::detect::PaneState;
use crate::layout::{inner, pane_rects};
use crate::pane::PaneId;

const AMBER: Color = Color::Rgb(0xf5, 0xa6, 0x23);

pub struct PaneView<'a> {
    pub id: PaneId,
    pub title: String,
    pub state: PaneState,
    pub screen: &'a vt100::Screen,
}

/// Renders a leader such as `ctrl+space`.
fn leader_label(key: &KeyEvent) -> String {
    let mut parts = Vec::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        parts.push("ctrl".to_string());
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        parts.push("alt".to_string());
    }
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        parts.push("shift".to_string());
    }
    parts.push(match key.code {
        KeyCode::Char(' ') => "space".to_string(),
        KeyCode::Char(c) => c.to_string(),
        other => format!("{other:?}").to_lowercase(),
    });
    parts.join("+")
}

fn state_label(state: PaneState) -> String {
    match state {
        PaneState::Running => "running".into(),
        PaneState::NeedsYou => "◆ needs you".into(),
        PaneState::Exited(Some(code)) => format!("exited ({code})"),
        PaneState::Exited(None) => "exited".into(),
    }
}

fn state_of(views: &[PaneView], id: PaneId) -> Option<PaneState> {
    views.iter().find(|v| v.id == id).map(|v| v.state)
}

pub fn draw(f: &mut Frame, app: &App, views: &[PaneView]) {
    let area = f.area();
    if area.height < 2 {
        return;
    }
    let bar = Rect::new(area.x, area.y, area.width, 1);
    let body = Rect::new(area.x, area.y + 1, area.width, area.height - 2);
    let status = Rect::new(area.x, area.y + area.height - 1, area.width, 1);

    draw_tab_bar(f, app, views, bar);
    draw_panes(f, app, views, body);
    draw_status_bar(f, app, views, status);
}

fn draw_tab_bar(f: &mut Frame, app: &App, views: &[PaneView], area: Rect) {
    let mut spans = Vec::new();
    for (i, tab) in app.tabs.iter().enumerate() {
        let waiting = tab
            .panes
            .iter()
            .any(|id| state_of(views, *id) == Some(PaneState::NeedsYou));
        let mut text = format!("{}:{}", i + 1, tab.name);
        if waiting {
            text.push_str(" ◆");
        }
        let style = if i == app.active {
            Style::new()
                .fg(Color::Black)
                .bg(AMBER)
                .add_modifier(Modifier::BOLD)
        } else if waiting {
            Style::new().fg(AMBER)
        } else {
            Style::new().add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(format!(" {text} "), style));
        spans.push(Span::raw(" "));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_panes(f: &mut Frame, app: &App, views: &[PaneView], body: Rect) {
    let Some(tab) = app.tabs.get(app.active) else {
        return;
    };
    let rects = pane_rects(body, tab.panes.len(), tab.split.clone());
    for (i, (id, rect)) in tab.panes.iter().zip(rects).enumerate() {
        let focused = i == tab.focus;
        let view = views.iter().find(|v| v.id == *id);
        let border = if focused {
            Style::new().fg(AMBER)
        } else {
            Style::new().add_modifier(Modifier::DIM)
        };
        let mut block = Block::default().borders(Borders::ALL).border_style(border);
        if let Some(v) = view {
            block = block.title(format!(" {} · {} ", v.title, state_label(v.state)));
        }
        f.render_widget(block, rect);
        let Some(v) = view else { continue };
        let content = inner(rect);
        render_screen(v.screen, content, f.buffer_mut());
        if focused && !v.screen.hide_cursor() {
            let (row, col) = v.screen.cursor_position();
            if col < content.width && row < content.height {
                f.set_cursor_position(Position::new(content.x + col, content.y + row));
            }
        }
    }
}

fn draw_status_bar(f: &mut Frame, app: &App, views: &[PaneView], area: Rect) {
    let left = match app.mode {
        Mode::Normal => {
            let l = leader_label(&app.leader);
            format!(" {l} n new · x close · w next waiting · q quit")
        }
        Mode::Leader => " LEADER".to_string(),
        Mode::PickKind => " NEW: 1 claude 2 codex 3 shell".to_string(),
    };
    let style = Style::new().fg(Color::Black).bg(Color::Gray);
    f.render_widget(Paragraph::new(left).style(style), area);
    let waiting = app
        .tabs
        .iter()
        .flat_map(|t| t.panes.iter())
        .filter(|id| state_of(views, **id) == Some(PaneState::NeedsYou))
        .count();
    if waiting > 0 {
        let text = format!("{waiting} waiting ");
        let width = text.chars().count() as u16;
        if width <= area.width {
            let r = Rect::new(area.x + area.width - width, area.y, width, 1);
            let warn = Style::new()
                .fg(Color::Black)
                .bg(AMBER)
                .add_modifier(Modifier::BOLD);
            f.render_widget(Paragraph::new(text).style(warn), r);
        }
    }
}

fn convert_color(c: vt100::Color) -> Option<Color> {
    match c {
        vt100::Color::Default => None,
        vt100::Color::Idx(i) => Some(Color::Indexed(i)),
        vt100::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
    }
}

/// Copies the emulated screen into `buf`, clipped to `area` and to the buffer.
pub fn render_screen(screen: &vt100::Screen, area: Rect, buf: &mut Buffer) {
    let area = area.intersection(buf.area);
    let (rows, cols) = screen.size();
    for row in 0..area.height.min(rows.get()) {
        let mut col = 0;
        while col < area.width.min(cols.get()) {
            let Some(cell) = screen.cell(row, col) else {
                break;
            };
            if cell.is_wide_continuation() {
                col += 1;
                continue;
            }
            let mut style = Style::new();
            if let Some(fg) = convert_color(cell.fgcolor()) {
                style = style.fg(fg);
            }
            if let Some(bg) = convert_color(cell.bgcolor()) {
                style = style.bg(bg);
            }
            for (on, m) in [
                (cell.bold(), Modifier::BOLD),
                (cell.dim(), Modifier::DIM),
                (cell.italic(), Modifier::ITALIC),
                (cell.underline(), Modifier::UNDERLINED),
                (cell.inverse(), Modifier::REVERSED),
            ] {
                if on {
                    style = style.add_modifier(m);
                }
            }
            let contents = cell.contents();
            let symbol = if contents.is_empty() { " " } else { contents };
            let target = &mut buf[(area.x + col, area.y + row)];
            target.set_symbol(symbol).set_style(style);
            if cell.is_wide() {
                // The glyph covers the next cell: empty it, as ratatui does for wide text.
                if col + 1 < area.width {
                    buf[(area.x + col + 1, area.y + row)].set_symbol("");
                }
                col += 2;
            } else {
                col += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::parse_leader;
    use crate::session::Split;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::num::NonZeroU16;

    fn parser(text: &str) -> vt100::Parser {
        let mut p = vt100::Parser::new(
            NonZeroU16::new(10).unwrap(),
            NonZeroU16::new(40).unwrap(),
            0,
        );
        p.process(text.as_bytes());
        p
    }

    fn app(panes: &[PaneId]) -> App {
        let mut app = App::new(parse_leader("ctrl+space").unwrap());
        let t = app.add_tab("main".into(), Split::Vertical);
        for id in panes {
            app.add_pane(t, *id);
        }
        app
    }

    fn render(app: &App, views: &[PaneView]) -> Buffer {
        let mut term = Terminal::new(TestBackend::new(80, 14)).unwrap();
        term.draw(|f| draw(f, app, views)).unwrap();
        term.backend().buffer().clone()
    }

    fn row(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    }

    fn view(p: &vt100::Parser, id: PaneId, state: PaneState) -> PaneView<'_> {
        PaneView {
            id,
            title: "claude".into(),
            state,
            screen: p.screen(),
        }
    }

    #[test]
    fn pane_text_is_drawn() {
        let p = parser("hello");
        let buf = render(&app(&[1]), &[view(&p, 1, PaneState::Running)]);
        assert!(row(&buf, 2).contains("hello"));
    }

    #[test]
    fn title_shows_needs_you() {
        let p = parser("");
        let buf = render(&app(&[1]), &[view(&p, 1, PaneState::NeedsYou)]);
        assert!(row(&buf, 1).contains("claude · ◆ needs you"));
        assert!(row(&buf, 0).contains("1:main ◆"));
    }

    #[test]
    fn exited_title_shows_code() {
        let p = parser("");
        let buf = render(&app(&[1]), &[view(&p, 1, PaneState::Exited(Some(1)))]);
        assert!(row(&buf, 1).contains("exited (1)"));
    }

    #[test]
    fn status_bar_counts_waiting() {
        let p = parser("");
        let views = [
            view(&p, 1, PaneState::NeedsYou),
            view(&p, 2, PaneState::NeedsYou),
        ];
        let buf = render(&app(&[1, 2]), &views);
        let last = row(&buf, 13);
        assert!(last.contains("2 waiting"));
        assert!(last.contains("ctrl+space n new"));
    }

    #[test]
    fn leader_mode_shown_in_status_bar() {
        let p = parser("");
        let mut a = app(&[1]);
        a.mode = Mode::Leader;
        let buf = render(&a, &[view(&p, 1, PaneState::Running)]);
        assert!(row(&buf, 13).contains("LEADER"));
        a.mode = Mode::PickKind;
        let buf = render(&a, &[view(&p, 1, PaneState::Running)]);
        assert!(row(&buf, 13).contains("NEW: 1 claude 2 codex 3 shell"));
    }

    #[test]
    fn colors_are_copied() {
        let p = parser("\x1b[31mR");
        let buf = render(&app(&[1]), &[view(&p, 1, PaneState::Running)]);
        assert_eq!(buf[(1, 2)].symbol(), "R");
        assert_eq!(buf[(1, 2)].fg, Color::Indexed(1));
    }

    #[test]
    fn dim_is_copied() {
        let p = parser("\x1b[2mD");
        let buf = render(&app(&[1]), &[view(&p, 1, PaneState::Running)]);
        assert_eq!(buf[(1, 2)].symbol(), "D");
        assert!(buf[(1, 2)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn pane_without_view_is_empty_box_and_wide_chars_skip_continuation() {
        let buf = render(&app(&[1]), &[]);
        assert!(!row(&buf, 1).contains("running"));
        let p = parser("日本a");
        let buf = render(&app(&[1]), &[view(&p, 1, PaneState::Running)]);
        // Wide glyphs sit two cells apart; the continuation cell is not drawn over.
        assert_eq!(buf[(1, 2)].symbol(), "日");
        assert_eq!(buf[(3, 2)].symbol(), "本");
        assert_eq!(buf[(5, 2)].symbol(), "a");
    }
}
