use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, Padding, Paragraph, Wrap};

use crate::app::{App, MODIFY_FIELDS, Mode};
use crate::db::{Task, parse_quick_add};

/// Catppuccin Mocha. Shared with the CLI `list` output as raw RGB.
pub mod mocha {
    pub type Rgb = (u8, u8, u8);
    pub const BASE: Rgb = (0x1e, 0x1e, 0x2e);
    pub const MANTLE: Rgb = (0x18, 0x18, 0x25);
    pub const CRUST: Rgb = (0x11, 0x11, 0x1b);
    pub const SURFACE0: Rgb = (0x31, 0x32, 0x44);
    pub const SURFACE1: Rgb = (0x45, 0x47, 0x5a);
    pub const OVERLAY0: Rgb = (0x6c, 0x70, 0x86);
    pub const OVERLAY1: Rgb = (0x7f, 0x84, 0x9c);
    pub const SUBTEXT0: Rgb = (0xa6, 0xad, 0xc8);
    pub const TEXT: Rgb = (0xcd, 0xd6, 0xf4);
    pub const RED: Rgb = (0xf3, 0x8b, 0xa8);
    pub const PEACH: Rgb = (0xfa, 0xb3, 0x87);
    pub const YELLOW: Rgb = (0xf9, 0xe2, 0xaf);
    pub const GREEN: Rgb = (0xa6, 0xe3, 0xa1);
    pub const TEAL: Rgb = (0x94, 0xe2, 0xd5);
    pub const SKY: Rgb = (0x89, 0xdc, 0xeb);
    pub const BLUE: Rgb = (0x89, 0xb4, 0xfa);
    pub const LAVENDER: Rgb = (0xb4, 0xbe, 0xfe);
    pub const MAUVE: Rgb = (0xcb, 0xa6, 0xf7);
    pub const PINK: Rgb = (0xf5, 0xc2, 0xe7);
}
use mocha::*;

/// Nerd Font glyphs.
pub mod icon {
    pub const UNCHECKED: &str = "\u{f0131}"; // nf-md-checkbox_blank_outline
    pub const CHECKED: &str = "\u{f0132}"; // nf-md-checkbox_marked
    pub const HIGH: &str = "\u{f06a}"; // nf-fa-exclamation_circle
    pub const DOT: &str = "\u{25cf}";
    pub const PROJECT: &str = "\u{f07b}"; // nf-fa-folder
    pub const NOTE: &str = "\u{f0f6}"; // nf-fa-file_text_o
    pub const SEARCH: &str = "\u{f002}"; // nf-fa-search
    pub const CALENDAR: &str = "\u{f073}"; // nf-fa-calendar
    pub const CLOCK: &str = "\u{f017}"; // nf-fa-clock_o
    pub const PENCIL: &str = "\u{f040}"; // nf-fa-pencil
}

const fn c(rgb: Rgb) -> Color {
    Color::Rgb(rgb.0, rgb.1, rgb.2)
}

fn fg(rgb: Rgb) -> Style {
    Style::new().fg(c(rgb))
}

pub fn priority_color(p: i64) -> Rgb {
    match p {
        1 => RED,
        2 => YELLOW,
        _ => OVERLAY1,
    }
}

pub fn priority_icon(p: i64) -> &'static str {
    if p == 1 { icon::HIGH } else { icon::DOT }
}

pub fn priority_name(p: i64) -> &'static str {
    match p {
        1 => "High",
        2 => "Medium",
        _ => "Low",
    }
}

/// Short relative label for a due date, with its colour. Completed tasks are
/// never shown as overdue.
pub fn due_badge(t: &Task) -> Option<(String, Rgb)> {
    let (due, n) = (t.due.as_deref()?, t.due_in?);
    Some(match n {
        _ if t.done => (due.to_string(), OVERLAY0),
        ..0 => (format!("{}d overdue", -n), RED),
        0 => ("today".into(), PEACH),
        1 => ("tomorrow".into(), YELLOW),
        2..=7 => (format!("in {n}d"), BLUE),
        _ => (due.to_string(), SUBTEXT0),
    })
}

fn panel(title: Line<'static>, focused: bool) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(fg(if focused { LAVENDER } else { SURFACE1 }))
        .title(title)
        .padding(Padding::new(1, 1, 0, 0))
        .style(Style::new().bg(c(BASE)).fg(c(TEXT)))
}

pub fn draw(f: &mut Frame, app: &mut App) {
    f.render_widget(Block::new().style(Style::new().bg(c(BASE))), f.area());
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let id_width = app
        .tasks
        .iter()
        .map(|t| t.id.to_string().len())
        .max()
        .unwrap_or(1);
    let lines: Vec<Line> = app.tasks.iter().map(|t| task_line(t, id_width)).collect();
    let content = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let list_w = list_width(body.width, content);
    let [left, right] =
        Layout::horizontal([Constraint::Length(list_w), Constraint::Min(0)]).areas(body);

    draw_header(f, app, header);
    draw_list(f, app, left, lines);
    if right.width > 0 {
        draw_preview(f, app, right);
    }
    draw_footer(f, app, footer);

    match app.mode {
        Mode::Add => draw_add(f, app),
        Mode::Modify => draw_modify(f, app),
        Mode::ConfirmDelete => draw_confirm(f, app),
        Mode::Projects => draw_projects(f, app),
        Mode::Help => draw_help(f),
        Mode::Normal | Mode::Search => {}
    }
}

/// Task list width for a body `total` columns wide whose longest task line is
/// `content` columns. The list gets 60-75% and grows with its content; the
/// notes pane keeps at least 34 columns, and is dropped below 72 columns.
fn list_width(total: u16, content: u16) -> u16 {
    const PREVIEW_MIN: u16 = 34;
    // Borders (2) + horizontal padding (2) + highlight symbol (1).
    const CHROME: u16 = 5;
    if total < 72 {
        return total;
    }
    let hi = (total - PREVIEW_MIN).min(total * 3 / 4);
    let lo = (total * 3 / 5).min(hi);
    (content + CHROME).clamp(lo, hi)
}

fn pill(text: String, bg: Rgb) -> Span<'static> {
    Span::styled(
        format!(" {text} "),
        Style::new().bg(c(bg)).fg(c(CRUST)).bold(),
    )
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let bar = Style::new().bg(c(MANTLE));
    let project = app.project_filter.clone().unwrap_or_else(|| "All".into());
    let mut left = vec![
        pill(format!("{} rtask", icon::CHECKED), MAUVE),
        Span::raw(" "),
        pill(format!("{} {project}", icon::PROJECT), TEAL),
    ];
    if !app.show_done {
        left.extend([Span::raw(" "), pill("hiding done".into(), SURFACE1)]);
    }
    if !app.search.is_empty() {
        left.extend([
            Span::raw(" "),
            pill(format!("{} {}", icon::SEARCH, app.search), PEACH),
        ]);
    }
    let (pending, done) = app.counts();
    let right = Line::from(vec![
        Span::styled(format!("{} {pending} pending", icon::UNCHECKED), fg(YELLOW)),
        Span::styled("  ", fg(OVERLAY0)),
        Span::styled(format!("{} {done} done ", icon::CHECKED), fg(GREEN)),
    ]);
    f.render_widget(Paragraph::new(Line::from(left)).style(bar), area);
    f.render_widget(Paragraph::new(right).alignment(Alignment::Right), area);
}

fn task_line(t: &Task, id_width: usize) -> Line<'static> {
    let (status, status_style) = if t.done {
        (icon::CHECKED, fg(GREEN))
    } else {
        (icon::UNCHECKED, fg(OVERLAY1))
    };
    let title_style = if t.done {
        fg(OVERLAY0).add_modifier(Modifier::CROSSED_OUT)
    } else {
        fg(TEXT)
    };
    let mut spans = vec![
        Span::styled(format!("{:>id_width$} ", t.id), fg(OVERLAY0)),
        Span::styled(format!("{status} "), status_style),
        Span::styled(
            format!("{} ", priority_icon(t.priority)),
            fg(priority_color(t.priority)),
        ),
        Span::styled(t.title.clone(), title_style),
        Span::styled(
            format!("  #{}", t.project),
            fg(TEAL).add_modifier(Modifier::DIM),
        ),
    ];
    if let Some((label, color)) = due_badge(t) {
        spans.push(Span::styled(
            format!("  {} {label}", icon::CALENDAR),
            fg(color),
        ));
    }
    if !t.notes.is_empty() {
        spans.push(Span::styled(format!(" {}", icon::NOTE), fg(BLUE)));
    }
    Line::from(spans)
}

fn draw_list(f: &mut Frame, app: &mut App, area: Rect, lines: Vec<Line<'static>>) {
    let title = Line::from(vec![
        Span::styled(" Tasks ", fg(MAUVE).bold()),
        Span::styled(format!("{} ", app.tasks.len()), fg(OVERLAY0)),
    ]);
    let block = panel(title, true);
    app.list_height = block.inner(area).height as usize;

    if app.tasks.is_empty() {
        let msg = if app.search.is_empty() {
            "No tasks. Press 'a' to add one."
        } else {
            "No matches."
        };
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(centered_hint(inner, msg), inner);
        return;
    }
    let items: Vec<ListItem> = lines.into_iter().map(ListItem::new).collect();
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().bg(c(SURFACE0)).bold())
        .highlight_symbol(Span::styled("\u{258c}", fg(MAUVE)))
        .scroll_padding(2);
    f.render_stateful_widget(list, area, &mut app.list_state);
}

fn centered_hint(area: Rect, msg: &str) -> Paragraph<'static> {
    let mut lines = vec![Line::raw(""); (area.height / 2).saturating_sub(1) as usize];
    lines.push(Line::styled(msg.to_string(), fg(OVERLAY0).italic()));
    Paragraph::new(lines)
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true })
}

/// Project, priority, created / modified (local time) and due, above the notes.
fn details(t: &Task) -> Vec<Line<'static>> {
    let label =
        |icon: &str, name: &str, color: Rgb| Span::styled(format!("{icon} {name:<9}"), fg(color));
    let mut due = vec![label(icon::CALENDAR, "Due", PEACH)];
    match (&t.due, due_badge(t)) {
        (Some(d), Some((rel, color))) if rel != *d => {
            due.push(Span::styled(d.clone(), fg(TEXT)));
            due.push(Span::styled(format!("  {rel}"), fg(color).bold()));
        }
        (Some(d), _) => due.push(Span::styled(d.clone(), fg(TEXT))),
        (None, _) => due.push(Span::styled("none  (m to set)", fg(OVERLAY0))),
    }
    let status = if t.done {
        ("done", GREEN)
    } else {
        ("pending", YELLOW)
    };
    vec![
        Line::from(vec![
            Span::styled(format!("{} #{}", icon::PROJECT, t.project), fg(TEAL)),
            Span::styled("   ", fg(OVERLAY0)),
            Span::styled(
                format!(
                    "{} {}",
                    priority_icon(t.priority),
                    priority_name(t.priority)
                ),
                fg(priority_color(t.priority)),
            ),
            Span::styled("   ", fg(OVERLAY0)),
            Span::styled(status.0, fg(status.1)),
        ]),
        Line::from(vec![
            label(icon::CLOCK, "Created", OVERLAY1),
            Span::styled(t.created_local.clone(), fg(SUBTEXT0)),
        ]),
        Line::from(vec![
            label(icon::PENCIL, "Modified", OVERLAY1),
            Span::styled(t.updated_local.clone(), fg(SUBTEXT0)),
        ]),
        Line::from(due),
    ]
}

fn draw_preview(f: &mut Frame, app: &App, area: Rect) {
    let Some(t) = app.selected() else {
        f.render_widget(
            panel(Line::styled(" Notes ", fg(MAUVE).bold()), false),
            area,
        );
        return;
    };
    let title = Line::from(vec![
        Span::styled(format!(" {} ", icon::NOTE), fg(BLUE)),
        Span::styled(format!("{} ", t.title), fg(MAUVE).bold()),
    ]);
    let block = panel(title, false);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let meta = details(t);
    let [meta_area, rule_area, notes_area] = Layout::vertical([
        Constraint::Length(meta.len() as u16),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);
    f.render_widget(Paragraph::new(meta), meta_area);
    f.render_widget(
        Paragraph::new(Line::styled(
            "\u{2500}".repeat(rule_area.width as usize),
            fg(SURFACE0),
        )),
        rule_area,
    );
    if t.notes.trim().is_empty() {
        f.render_widget(
            centered_hint(notes_area, "Press 'e' to open Markdown notes in $EDITOR"),
            notes_area,
        );
    } else {
        f.render_widget(
            Paragraph::new(render_markdown(&t.notes)).wrap(Wrap { trim: false }),
            notes_area,
        );
    }
}

/// Line-based Markdown styling: headings, bullets, task boxes, quotes,
/// fenced code, rules, and inline `code` / **bold** / *italic*.
pub fn render_markdown(src: &str) -> Text<'static> {
    let mut out = Vec::new();
    let mut in_fence = false;
    let code = Style::new().fg(c(GREEN)).bg(c(MANTLE));
    for raw in src.lines() {
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out.push(Line::styled(
                format!(" {}", trimmed.trim_start_matches('`')),
                fg(OVERLAY0),
            ));
            continue;
        }
        if in_fence {
            out.push(Line::styled(format!("  {raw}"), code));
            continue;
        }
        let indent = " ".repeat(raw.len() - trimmed.len());
        let line = if let Some((level, text)) = heading(trimmed) {
            let (color, mark) = match level {
                1 => (MAUVE, "\u{2588} "),
                2 => (BLUE, "\u{258c} "),
                _ => (LAVENDER, "\u{258f} "),
            };
            let mut l = Line::from(Span::styled(mark, fg(color)));
            l.extend(inline(text, fg(color).bold()));
            if level == 1 {
                out.push(Line::raw(""));
            }
            l
        } else if let Some(rest) = ["- [ ] ", "* [ ] "]
            .iter()
            .find_map(|p| trimmed.strip_prefix(p))
        {
            prefixed(
                &indent,
                format!("{} ", icon::UNCHECKED),
                OVERLAY1,
                rest,
                fg(TEXT),
            )
        } else if let Some(rest) = ["- [x] ", "- [X] ", "* [x] "]
            .iter()
            .find_map(|p| trimmed.strip_prefix(p))
        {
            prefixed(
                &indent,
                format!("{} ", icon::CHECKED),
                GREEN,
                rest,
                fg(OVERLAY0),
            )
        } else if let Some(rest) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|p| trimmed.strip_prefix(p))
        {
            prefixed(&indent, "\u{2022} ".into(), PEACH, rest, fg(TEXT))
        } else if let Some((num, rest)) = ordered(trimmed) {
            prefixed(&indent, format!("{num}. "), PEACH, rest, fg(TEXT))
        } else if let Some(rest) = trimmed.strip_prefix('>') {
            prefixed(
                &indent,
                "\u{2502} ".into(),
                SURFACE1,
                rest.trim_start(),
                fg(SUBTEXT0).italic(),
            )
        } else if matches!(trimmed, "---" | "***" | "___") {
            Line::styled("\u{2500}".repeat(40), fg(SURFACE1))
        } else {
            Line::from(inline(raw, fg(TEXT)))
        };
        out.push(line);
    }
    Text::from(out)
}

fn heading(s: &str) -> Option<(usize, &str)> {
    let level = s.chars().take_while(|&ch| ch == '#').count();
    if (1..=6).contains(&level) {
        s[level..].strip_prefix(' ').map(|t| (level, t))
    } else {
        None
    }
}

fn ordered(s: &str) -> Option<(&str, &str)> {
    let digits = s.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    s[digits..]
        .strip_prefix(". ")
        .map(|rest| (&s[..digits], rest))
}

fn prefixed(indent: &str, marker: String, color: Rgb, rest: &str, base: Style) -> Line<'static> {
    let mut l = Line::from(vec![
        Span::raw(indent.to_string()),
        Span::styled(marker, fg(color)),
    ]);
    l.extend(inline(rest, base));
    l
}

/// Splits a line into spans for `code`, **bold** and *italic* / _italic_.
fn inline(s: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut rest = s;
    let flush = |plain: &mut String, spans: &mut Vec<Span<'static>>| {
        if !plain.is_empty() {
            spans.push(Span::styled(std::mem::take(plain), base));
        }
    };
    let mut prev: Option<char> = None;
    while let Some(ch) = rest.chars().next() {
        // `_` only opens emphasis at a word boundary, so snake_case stays plain.
        let underscore_ok = ch != '_' || prev.is_none_or(|p| !p.is_alphanumeric());
        let (delim, style): (&str, Style) = if rest.starts_with('`') {
            ("`", Style::new().fg(c(PINK)).bg(c(SURFACE0)))
        } else if underscore_ok && (rest.starts_with("**") || rest.starts_with("__")) {
            (&rest[..2], base.bold())
        } else if underscore_ok && (ch == '*' || ch == '_') {
            (&rest[..1], base.italic())
        } else {
            plain.push(ch);
            prev = Some(ch);
            rest = &rest[ch.len_utf8()..];
            continue;
        };
        let after = &rest[delim.len()..];
        match after.find(delim).filter(|&i| i > 0) {
            Some(end) => {
                flush(&mut plain, &mut spans);
                let body = &after[..end];
                let body = if delim == "`" {
                    format!(" {body} ")
                } else {
                    body.to_string()
                };
                spans.push(Span::styled(body, style));
                rest = &after[end + delim.len()..];
                prev = delim.chars().last();
            }
            None => {
                plain.push_str(delim);
                prev = delim.chars().last();
                rest = after;
            }
        }
    }
    flush(&mut plain, &mut spans);
    spans
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let bar = Style::new().bg(c(MANTLE));
    let line = if app.mode == Mode::Search {
        Line::from(vec![
            Span::styled(format!(" {} ", icon::SEARCH), fg(PEACH)),
            Span::styled(format!("{}\u{2588}", app.search), fg(TEXT)),
            Span::styled("   Enter keep · Esc clear", fg(OVERLAY0)),
        ])
    } else if let Some(msg) = &app.status {
        let color = if msg.starts_with("error") { RED } else { GREEN };
        Line::from(Span::styled(format!(" {msg}"), fg(color)))
    } else {
        let keys = [
            // Most used first: the bar is cut off on narrow terminals.
            ("?", "help"),
            ("a", "add"),
            ("spc", "done"),
            ("m", "modify"),
            ("e", "note"),
            ("p", "projects"),
            ("/", "search"),
            ("dd", "del"),
            ("u", "undo"),
            ("1-3", "prio"),
            ("H", "hide done"),
            ("j/k", "move"),
            ("q", "quit"),
        ];
        let mut spans = vec![Span::raw(" ")];
        for (k, d) in keys {
            spans.push(Span::styled(k, fg(MAUVE).bold()));
            spans.push(Span::styled(format!(" {d}  "), fg(SUBTEXT0)));
        }
        Line::from(spans)
    };
    f.render_widget(Paragraph::new(line).style(bar), area);
}

fn modal(f: &mut Frame, title: &str, color: Rgb, w: u16, h: u16) -> (Rect, Block<'static>) {
    let area = f.area().centered(
        Constraint::Length(w.min(f.area().width)),
        Constraint::Length(h),
    );
    f.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(fg(color))
        .title(Line::styled(format!(" {title} "), fg(color).bold()))
        .padding(Padding::new(2, 2, 1, 0))
        .style(Style::new().bg(c(MANTLE)).fg(c(TEXT)));
    (area, block)
}

fn input_line(label: &str, value: &str, active: bool) -> Line<'static> {
    let label_style = if active {
        fg(MAUVE).bold()
    } else {
        fg(OVERLAY1)
    };
    let mut spans = vec![
        Span::styled(format!("{label:<9}"), label_style),
        Span::styled(value.to_string(), fg(TEXT)),
    ];
    if active {
        spans.push(Span::styled("\u{2588}", fg(LAVENDER)));
    }
    Line::from(spans)
}

fn draw_projects(f: &mut Frame, app: &App) {
    let opts = app.project_options();
    let h = (opts.len() as u16 + 3).min(f.area().height);
    let (area, block) = modal(f, "Projects", TEAL, 40, h);
    let block = block.padding(Padding::new(1, 1, 0, 0));
    let items: Vec<ListItem> = opts
        .into_iter()
        .map(|(p, n)| {
            let active = p == app.project_filter;
            let name = p.unwrap_or_else(|| "All".into());
            ListItem::new(Line::from(vec![
                Span::styled(format!("{} ", icon::PROJECT), fg(TEAL)),
                Span::styled(
                    format!("{name:<24}"),
                    if active { fg(TEAL).bold() } else { fg(TEXT) },
                ),
                Span::styled(format!("{n:>4}"), fg(OVERLAY1)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().bg(c(SURFACE0)).bold())
        .highlight_symbol(Span::styled("\u{258c}", fg(TEAL)));
    let mut state = ratatui::widgets::ListState::default().with_selected(Some(app.project_cursor));
    f.render_stateful_widget(list, area, &mut state);
}

fn draw_add(f: &mut Frame, app: &App) {
    let (area, block) = modal(f, "New task", GREEN, 72, 10);
    let q = parse_quick_add(&app.input);
    let project = q
        .project
        .or_else(|| app.project_filter.clone())
        .unwrap_or_else(|| "inbox".into());
    let prio = q.priority.unwrap_or(2);
    let mut preview = vec![
        Span::styled("Preview  ", fg(OVERLAY1)),
        Span::styled(
            format!("{} ", priority_icon(prio)),
            fg(priority_color(prio)),
        ),
        Span::styled(q.title, fg(TEXT)),
        Span::styled(format!("  #{project}"), fg(TEAL)),
    ];
    if let Some(raw) = &q.due {
        preview.push(due_preview(app, raw));
    }
    let lines = vec![
        input_line("Task", &app.input, true),
        Line::raw(""),
        Line::from(preview),
        Line::raw(""),
        Line::styled(
            "#project  !1 !2 !3 priority  @fri @+3d @2026-12-20 due",
            fg(OVERLAY0),
        ),
        Line::styled("Enter save  ·  Esc cancel", fg(OVERLAY0)),
    ];
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_modify(f: &mut Frame, app: &App) {
    let (area, block) = modal(f, "Modify task", BLUE, 72, 11);
    let mut lines: Vec<Line> = MODIFY_FIELDS
        .iter()
        .zip(&app.modify)
        .enumerate()
        .map(|(i, (label, value))| input_line(label, value, i == app.modify_field))
        .collect();
    lines.push(Line::from(vec![
        Span::raw(" ".repeat(9)),
        due_preview(app, &app.modify[3]),
    ]));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Due: YYYY-MM-DD, today, tomorrow, +3d, +2w, fri, or empty",
        fg(OVERLAY0),
    ));
    lines.push(Line::styled(
        "Tab/↑↓ field  ·  Enter save  ·  Esc cancel",
        fg(OVERLAY0),
    ));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// Live "→ 2026-12-19" / "invalid date" hint for a due expression.
fn due_preview(app: &App, raw: &str) -> Span<'static> {
    match app.preview_due(raw) {
        Ok(Some(d)) => Span::styled(format!("  {} {d}", icon::CALENDAR), fg(PEACH)),
        Ok(None) if raw.trim().is_empty() => Span::raw(""),
        Ok(None) => Span::styled("  no due date", fg(OVERLAY0)),
        Err(_) => Span::styled("  invalid date", fg(RED)),
    }
}

fn draw_confirm(f: &mut Frame, app: &App) {
    let Some(t) = app.selected() else { return };
    let (area, block) = modal(f, "Delete task", RED, 60, 7);
    let lines = vec![
        Line::from(vec![
            Span::styled(format!("#{} ", t.id), fg(OVERLAY1)),
            Span::styled(t.title.clone(), fg(TEXT).bold()),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled("y", fg(RED).bold()),
            Span::styled(" delete   ", fg(SUBTEXT0)),
            Span::styled("n", fg(GREEN).bold()),
            Span::styled(" cancel", fg(SUBTEXT0)),
        ]),
    ];
    f.render_widget(Paragraph::new(lines).block(block), area);
}

const HELP: &[(&str, &str)] = &[
    ("j / ↓   k / ↑", "move down / up"),
    ("g   G", "top / bottom"),
    ("Ctrl-d   Ctrl-u", "half page down / up"),
    ("a", "add (inline #project !1 @fri)"),
    ("m", "modify title/project/priority/due"),
    ("Space / Enter", "toggle done"),
    ("dd / x", "delete (confirm y/n)"),
    ("1  2  3", "set priority high / med / low"),
    ("u", "undo last change (CLI too)"),
    ("e / i", "edit note in $EDITOR"),
    ("/", "search title, project, notes"),
    ("Esc", "clear search"),
    ("p", "pick project (j/k, Enter)"),
    ("Tab / Shift-Tab", "next / previous project"),
    ("H", "show / hide completed"),
    ("?", "toggle this help"),
    ("q / Ctrl-c", "quit"),
];

fn draw_help(f: &mut Frame) {
    let (area, block) = modal(f, "Keys", MAUVE, 60, HELP.len() as u16 + 4);
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("{k:<18}"), fg(SKY).bold()),
                Span::styled(*d, fg(TEXT)),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(spans: &[Span]) -> Vec<String> {
        spans.iter().map(|s| s.content.to_string()).collect()
    }

    #[test]
    fn inline_styles() {
        let s = inline("a **b** *c* `d` e*", Style::new());
        assert_eq!(texts(&s), ["a ", "b", " ", "c", " ", " d ", " e*"]);
        assert!(s[1].style.add_modifier.contains(Modifier::BOLD));
        assert!(s[3].style.add_modifier.contains(Modifier::ITALIC));
        assert_eq!(
            texts(&inline("my_snake_case _it_", Style::new())),
            ["my_snake_case ", "it"]
        );
    }

    #[test]
    fn renders_every_mode_at_any_size() {
        use crate::db::Db;
        use ratatui::{Terminal, backend::TestBackend};
        let db = Db::open_at(std::path::Path::new(":memory:")).unwrap();
        db.add(
            "Fix deploy",
            "work",
            1,
            "# Plan\n- a **b** `c`\n```\nx\n```",
            Some("2020-01-01"),
        )
        .unwrap();
        db.add("Done thing", "inbox", 3, "", None).unwrap();
        db.toggle_done(2).unwrap();
        let mut app = App::new(db).unwrap();
        for (w, h) in [(120, 40), (60, 12), (20, 5), (1, 1)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            for mode in [
                Mode::Normal,
                Mode::Search,
                Mode::Add,
                Mode::Modify,
                Mode::ConfirmDelete,
                Mode::Projects,
                Mode::Help,
            ] {
                app.mode = mode;
                term.draw(|f| draw(f, &mut app)).unwrap();
            }
        }
        let mut term = Terminal::new(TestBackend::new(120, 20)).unwrap();
        app.mode = Mode::Normal;
        term.draw(|f| draw(f, &mut app)).unwrap();
        let screen = format!("{:?}", term.backend().buffer());
        for want in [
            "Fix deploy",
            "Plan",
            "Created",
            "Modified",
            "overdue",
            "2020-01-01",
        ] {
            assert!(screen.contains(want), "screen is missing {want:?}");
        }
    }

    #[test]
    fn list_width_follows_terminal_and_content() {
        // Narrow terminals: list only.
        assert_eq!(list_width(60, 40), 60);
        // Short lines: list takes 60%.
        assert_eq!(list_width(100, 20), 60);
        // Long lines grow the list, capped at 75% / 34 columns of notes.
        assert_eq!(list_width(100, 60), 65);
        assert_eq!(list_width(100, 200), 66);
        assert_eq!(list_width(200, 200), 150);
        // Never leaves the notes pane under 34 columns.
        assert_eq!(list_width(72, 200), 38);
    }

    #[test]
    fn markdown_lines() {
        let t = render_markdown("# Title\n- item\n```\ncode\n```\n2. two");
        // blank line before h1, then h1, bullet, fence, code, fence, ordered
        assert_eq!(t.lines.len(), 7);
        assert!(t.lines[1].to_string().contains("Title"));
        assert!(t.lines[2].to_string().contains("\u{2022} item"));
        assert!(t.lines[6].to_string().contains("2. two"));
    }
}
