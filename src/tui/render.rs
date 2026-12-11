// SPDX-License-Identifier: MPL-2.0
use super::{clean, Graph, Page, State};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Position, Rect, Size},
    style::{Color, Modifier, Style},
    symbols::Marker,
    text::{Line, Span, Text},
    widgets::{
        Axis, Block, Borders, Chart, Clear, Dataset, GraphType, List, ListItem, Paragraph,
        Sparkline, Wrap,
    },
    Frame,
};

const BRAND: &str = "EVOLITH";

#[derive(Clone, Copy)]
struct Colors {
    text: Color,
    muted: Color,
    accent: Color,
    green: Color,
    warn: Color,
    danger: Color,
    bg: Color,
    focus: Color,
}

impl Colors {
    fn new(theme: &str, custom: Option<&str>) -> Self {
        let mut colors = match theme {
            "dark" => Self {
                text: Color::Rgb(217, 226, 239),
                muted: Color::Rgb(143, 161, 185),
                accent: Color::Rgb(140, 179, 255),
                green: Color::Rgb(108, 210, 177),
                warn: Color::Rgb(236, 192, 110),
                danger: Color::Rgb(255, 136, 157),
                bg: Color::Rgb(14, 20, 31),
                focus: Color::Rgb(32, 43, 64),
            },
            "light" => Self {
                text: Color::Rgb(29, 40, 58),
                muted: Color::Rgb(76, 88, 108),
                accent: Color::Rgb(28, 78, 156),
                green: Color::Rgb(22, 110, 78),
                warn: Color::Rgb(132, 85, 11),
                danger: Color::Rgb(159, 38, 64),
                bg: Color::Rgb(245, 248, 252),
                focus: Color::Rgb(220, 232, 248),
            },
            _ => Self {
                text: Color::Reset,
                muted: Color::Gray,
                accent: Color::Cyan,
                green: Color::Green,
                warn: Color::Yellow,
                danger: Color::Red,
                bg: Color::Reset,
                focus: Color::Reset,
            },
        };
        if let Some(value) = custom
            .and_then(|value| value.strip_prefix('#'))
            .and_then(|value| u32::from_str_radix(value, 16).ok())
        {
            colors.accent = Color::Rgb((value >> 16) as u8, (value >> 8) as u8, value as u8);
        }
        colors
    }
    fn text(self) -> Style {
        Style::default().fg(self.text)
    }
    fn quiet(self) -> Style {
        Style::default().fg(self.muted)
    }
    fn strong(self) -> Style {
        Style::default()
            .fg(self.accent)
            .add_modifier(Modifier::BOLD)
    }
}

fn cuts(
    area: Rect,
    direction: Direction,
    constraints: impl IntoIterator<Item = Constraint>,
) -> std::rc::Rc<[Rect]> {
    Layout::new(direction, constraints).split(area)
}

fn shell(area: Rect, state: &State) -> (Rect, Rect, Rect, Rect, Rect) {
    let editor_lines = if state.form.is_some() {
        area.height.saturating_sub(6)
    } else {
        (state.editor.position().0 as u16 + 2).clamp(3, 8)
    };
    let slices = cuts(
        area,
        Direction::Vertical,
        [
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(editor_lines),
            Constraint::Length(1),
        ],
    );
    let body = slices[1];
    let (nav, main) = if state.sidebar && area.width >= 98 && state.form.is_none() {
        let sections = cuts(
            body,
            Direction::Horizontal,
            [Constraint::Length(22), Constraint::Min(1)],
        );
        (sections[0], sections[1])
    } else {
        (Rect::default(), body)
    };
    (slices[0], nav, main, slices[2], slices[3])
}

pub fn click(state: &mut State, size: Size, x: u16, y: u16) {
    if state.approval.is_some() || state.ask_delete || state.ask_restore.is_some() || state.palette
    {
        return;
    }
    let (_, nav, body, input, _) = shell(Rect::new(0, 0, size.width, size.height), state);
    if nav.contains(Position::new(x, y)) {
        let row = y.saturating_sub(nav.y + 1) as usize;
        if let Some(page) = Page::NAV.get(row).copied() {
            state.goto(page);
        }
    } else if input.contains(Position::new(x, y)) {
        state.browser_focus = false;
    } else if body.contains(Position::new(x, y)) {
        if state.page == Page::Agent {
            let colors = Colors::new(&state.settings.theme, state.settings.accent.as_deref());
            let lines = conversation(state, colors);
            let width = usize::from(body.width.max(1));
            let heights = lines
                .iter()
                .map(|line| line.width().max(1).div_ceil(width))
                .collect::<Vec<_>>();
            let offset = heights
                .iter()
                .sum::<usize>()
                .saturating_sub(usize::from(body.height))
                .saturating_sub(state.scroll);
            let mut rows = 0;
            let target = offset + usize::from(y.saturating_sub(body.y));
            state.selected_line = heights.iter().position(|height| {
                rows += height;
                rows > target
            });
        } else {
            state.browser_focus = true;
            let row = y.saturating_sub(body.y + 1) as usize
                + list_start(state.selection, body.height.saturating_sub(1) as usize);
            if row < state.filtered().len() {
                state.selection = row;
            }
        }
    }
}

fn list_start(selection: usize, max: usize) -> usize {
    selection.saturating_sub(max.saturating_sub(1))
}

pub fn draw(frame: &mut Frame, state: &State) {
    let area = frame.area();
    let c = Colors::new(&state.settings.theme, state.settings.accent.as_deref());
    frame.render_widget(Block::default().style(Style::default().bg(c.bg)), area);
    if area.height < 7 || area.width < 24 {
        frame.render_widget(
            Paragraph::new("Evolith · enlarge terminal").style(c.strong()),
            area,
        );
        return;
    }
    let (head, nav, body, input, footer) = shell(area, state);
    let brand = Span::styled(format!(" {BRAND} "), c.strong());
    let page = Span::styled(
        format!("  {}", state.page.title()),
        c.text().add_modifier(Modifier::BOLD),
    );
    let session = state
        .session
        .as_ref()
        .map(|session| format!("    {}", clean(&session.title)))
        .unwrap_or_default();
    let header = vec![
        Line::from(vec![brand, page, Span::styled(session, c.quiet())]),
        Line::from(Span::styled(format!("  {}", status_line(state)), c.quiet())),
    ];
    frame.render_widget(Paragraph::new(header), head);
    if !nav.is_empty() {
        let rows = Page::NAV
            .iter()
            .enumerate()
            .map(|(index, page)| {
                let style = if *page == state.page {
                    c.strong().bg(c.focus)
                } else {
                    c.quiet()
                };
                ListItem::new(format!(
                    " {} {:<14}",
                    if *page == state.page { "▸" } else { " " },
                    page.title()
                ))
                .style(style)
                .style(if index == 0 && state.working() {
                    style.fg(c.green)
                } else {
                    style
                })
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            List::new(rows).block(
                Block::default()
                    .borders(Borders::RIGHT | Borders::TOP)
                    .border_style(c.quiet()),
            ),
            nav,
        );
    }
    if state.form.is_some() {
        let message = if state.form_error.is_empty() {
            "Edit JSON · Ctrl+S validate and save · Ctrl+E external editor · Esc back"
        } else {
            &state.form_error
        };
        frame.render_widget(
            Paragraph::new(clean(message)).style(if state.form_error == "Valid" {
                Style::default().fg(c.green)
            } else {
                c.quiet()
            }),
            body,
        );
    } else if state.page == Page::Agent {
        let lines = conversation(state, c);
        draw_text(frame, body, lines, state.scroll, true, c);
    } else {
        draw_panel(frame, state, body, c);
    }
    draw_editor(frame, state, input, c);
    let status = state
        .alerts
        .as_ref()
        .map(|text| (text.as_str(), Style::default().fg(c.danger)))
        .unwrap_or_else(|| {
            let value = if state.form.is_some() {
                "Ctrl+S save · Ctrl+E editor · Ctrl+Z undo · Esc back"
            } else if state.working() {
                "Ctrl+C cancel · Alt+R reasoning · Alt+T tool details · PgUp history"
            } else if state.status == "Ready" {
                state.page.hint()
            } else {
                &state.status
            };
            (value, c.quiet())
        });
    frame.render_widget(
        Paragraph::new(format!(
            "  {}   │   Ctrl+{} palette · F12 sidebar",
            clean(status.0),
            state.settings.command_palette_key
        ))
        .style(status.1),
        footer,
    );
    if state.palette {
        palette(frame, state, c);
    }
    if let Some(approval) = &state.approval {
        let area = centered(frame.area(), 76, 16);
        frame.render_widget(Clear, area);
        let block = Block::bordered()
            .style(c.text().bg(c.bg))
            .border_style(Style::default().fg(c.warn))
            .title(Span::styled(" Tool approval ", c.strong()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let parts = cuts(
            inner,
            Direction::Vertical,
            [Constraint::Min(1), Constraint::Length(2)],
        );
        let content = clean(&format!(
            "{}\n\n{}",
            approval.name,
            serde_json::to_string_pretty(&approval.arguments).unwrap_or_default()
        ));
        let width = usize::from(parts[0].width.max(1));
        let height = content
            .lines()
            .map(|line| {
                unicode_width::UnicodeWidthStr::width(line)
                    .max(1)
                    .div_ceil(width)
            })
            .sum::<usize>();
        let maximum = height
            .saturating_sub(usize::from(parts[0].height))
            .min(65535) as u16;
        frame.render_widget(
            Paragraph::new(content)
                .style(c.text())
                .wrap(Wrap { trim: false })
                .scroll((state.approval_scroll.min(maximum), 0)),
            parts[0],
        );
        frame.render_widget(
            Paragraph::new(
                if cfg!(windows) { "Ctrl+Y once  ·  Ctrl+S scoped session grant  ·  N deny\n↑↓ or mouse to inspect arguments" } else { "Y once  ·  S scoped session grant  ·  N deny\n↑↓ or mouse to inspect arguments" },
            )
            .style(c.strong()),
            parts[1],
        );
    }
    if let Some(checkpoint) = &state.ask_restore {
        modal(
            frame,
            c,
            "Tracked-file recovery",
            format!(
                "{}

{}

Y  Restore checked paths     N  Keep current files",
                checkpoint.id,
                checkpoint.preview()
            ),
            c.warn,
        );
    }
    if let Some(id) = &state.ask_model_delete {
        modal(
            frame,
            c,
            "Remove model",
            format!(
                "{id}

Remove an archived model from the catalog? Existing sessions retain their pinned configuration.

Y  Remove    N  Keep"
            ),
            c.danger,
        );
    }
    if state.ask_delete {
        modal(
            frame,
            c,
            "Delete session",
            format!(
                "Remove this session record?\n\n{}  Delete     N  Keep",
                if cfg!(windows) { "Ctrl+Y" } else { "Y" }
            ),
            c.danger,
        );
    }
}

fn status_line(state: &State) -> String {
    let pin = state
        .session
        .as_ref()
        .map(|item| (&item.config, item.checkpoint.as_str()));
    let selected = state
        .model
        .as_ref()
        .and_then(|item| item.active().ok())
        .map(|item| (&item.config, item.id.as_str()));
    let mut parts = Vec::new();
    if let Some((config, checkpoint)) = pin.or(selected) {
        parts.push(format!("{} / {}", config.model.provider, config.model.id));
        parts.push(format!(
            "checkpoint {}",
            checkpoint.chars().take(17).collect::<String>()
        ));
        parts.push(format!("Genome {}", config.genome["schema_version"]));
        if let Some(entry) = &state.model {
            if state
                .session
                .as_ref()
                .is_none_or(|session| session.model_id == entry.id)
            {
                parts.push(if entry.locked { "locked" } else { "unlocked" }.into());
            }
        }
        let data = &state.latest_usage;
        if let Some(tokens) = data["usage"]["prompt_tokens"].as_u64() {
            parts.push(format!(
                "input {tokens}/{} reported",
                config.model.context_limit
            ));
        }
        if let Some(cache) = data["usage"]["cached"].as_u64() {
            parts.push(format!("cache {cache}"));
        }
        if let Some(latency) = data["duration_ms"].as_u64() {
            parts.push(format!("{latency}ms"));
            if latency > 0 {
                if let Some(tokens) = data["usage"]["completion_tokens"].as_u64() {
                    parts.push(format!(
                        "{:.1} tok/s avg",
                        tokens as f64 * 1000.0 / latency as f64
                    ));
                }
            }
        }
        if let Some(turn) = state
            .session
            .as_ref()
            .and_then(|session| session.turns.last())
        {
            if let Some(tokens) = turn.metrics["tokens"].as_u64() {
                parts.push(format!("last {tokens} tok"));
            }
            if turn.metrics["priced_requests"].as_u64().unwrap_or(0) > 0 {
                if let Some(cost) = turn.metrics["measured_micro_usd"].as_u64() {
                    parts.push(format!("est ${:.6}", cost as f64 / 1e6));
                }
            }
        }
    } else {
        parts.push("No model selected".into());
    }
    if state.deterministic_test {
        parts.push("deterministic test".into());
    }
    if !state.git_branch.is_empty() {
        parts.push(format!("git {}", state.git_branch));
    }
    parts.push(state.workdir.display().to_string());
    clean(&parts.join("  ·  "))
}

fn conversation(state: &State, c: Colors) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(session) = &state.session {
        let matches = session
            .turns
            .iter()
            .rev()
            .filter(|turn| {
                state.chat_filter.is_empty()
                    || turn.user.to_lowercase().contains(&state.chat_filter)
                    || turn.answer.to_lowercase().contains(&state.chat_filter)
            })
            .skip(state.history_page * 80)
            .take(80)
            .collect::<Vec<_>>();
        let mut bytes = 0;
        let limited = matches
            .into_iter()
            .take_while(|turn| {
                bytes += turn.user.len().min(16000) + turn.answer.len().min(40000);
                bytes <= 192_000
            })
            .collect::<Vec<_>>();
        for turn in limited.into_iter().rev() {
            lines.push(Line::styled(" You", c.strong()));
            lines.extend(literal(&limit_text(&turn.user, 16000), c.text()));
            lines.push(Line::styled(
                format!(" Model  ·  {}", clean(&turn.status)),
                Style::default().fg(c.green),
            ));
            lines.extend(markdown(&limit_text(&turn.answer, 40000), c));
            if let Some(checkpoint) = &turn.code_checkpoint {
                lines.push(Line::styled(
                    format!(" Project checkpoint {checkpoint}"),
                    c.quiet(),
                ));
            }
            lines.push(Line::raw(""));
        }
    }
    if state.working() {
        lines.push(Line::styled(" You", c.strong()));
        lines.extend(literal(&state.current_task, c.text()));
        lines.push(Line::styled(" Model", Style::default().fg(c.green)));
        let response = if state.stream.is_empty() {
            &state.answer_live
        } else {
            &state.stream
        };
        lines.extend(markdown(response, c));
        if !state.reasoning.is_empty() {
            lines.push(Line::styled(
                if state.show_reasoning {
                    " Reasoning · Alt+R hide"
                } else {
                    " Reasoning folded · Alt+R show"
                },
                c.quiet(),
            ));
            if state.show_reasoning {
                lines.extend(literal(&state.reasoning, c.quiet()));
            }
        }
        for item in &state.live_tools {
            let text = if state.show_tool_results {
                item.as_str()
            } else {
                item.lines().next().unwrap_or("")
            };
            lines.extend(literal(&format!("  {text}"), c.quiet()));
        }
    }
    if !state.pending.is_empty() {
        lines.push(Line::styled(
            format!(" {} queued message(s)", state.pending.len()),
            Style::default().fg(c.warn),
        ));
    }
    if lines.is_empty() {
        lines.push(Line::styled("  Start a coding session", c.strong()));
        lines.push(Line::raw(""));
        if state.model.is_none() {
            lines.push(Line::styled(
                "  Add a model with /model-add, or launch with --model MODEL.json.",
                c.text(),
            ));
        } else {
            lines.push(Line::styled(
                "  Describe a task or use /new. This session pins its model and Genome.",
                c.text(),
            ));
        }
        lines.push(Line::styled(
            "  Ctrl+P opens the command palette. /files browses your workspace.",
            c.quiet(),
        ));
    }
    if let Some(index) = state.selected_line {
        if let Some(line) = lines.get_mut(index) {
            line.style = line.style.bg(c.focus).add_modifier(Modifier::REVERSED);
        }
    }
    lines
}

pub fn copy_text(state: &State) -> String {
    if state.page == Page::Agent {
        if let Some(index) = state.selected_line {
            let c = Colors::new(&state.settings.theme, state.settings.accent.as_deref());
            if let Some(line) = conversation(state, c).get(index) {
                return line.to_string();
            }
        }
        state
            .session
            .as_ref()
            .and_then(|session| session.turns.last())
            .map(|turn| turn.answer.clone())
            .unwrap_or_default()
    } else if state.detail.is_empty() {
        state.panel.body.clone()
    } else {
        state.detail.clone()
    }
}

fn limit_text(value: &str, bytes: usize) -> std::borrow::Cow<'_, str> {
    if value.len() <= bytes {
        return value.into();
    }
    let mut end = bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[Output folded · export session or inspect trace for full text]",
        &value[..end]
    )
    .into()
}

fn literal(text: &str, style: Style) -> Vec<Line<'static>> {
    clean(text)
        .lines()
        .map(|line| Line::styled(line.to_owned(), style))
        .collect()
}

fn markdown(text: &str, c: Colors) -> Vec<Line<'static>> {
    let safe = clean(text);
    let mut lines = Vec::new();
    let mut row = Vec::new();
    let mut code = false;
    let mut emphasis = 0usize;
    let parser = Parser::new_ext(
        &safe,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    );
    for event in parser.take(18000) {
        match event {
            Event::Text(text) => {
                for (index, line) in text.split('\n').enumerate() {
                    if index > 0 {
                        lines.push(Line::from(std::mem::take(&mut row)));
                    }
                    if code {
                        for word in line
                            .split_inclusive(|c: char| c.is_whitespace() || "(){}:;,".contains(c))
                        {
                            let token =
                                word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
                            let style = if matches!(
                                token,
                                "fn" | "let"
                                    | "pub"
                                    | "use"
                                    | "impl"
                                    | "match"
                                    | "return"
                                    | "def"
                                    | "class"
                                    | "import"
                                    | "const"
                                    | "function"
                                    | "if"
                                    | "else"
                                    | "async"
                                    | "await"
                            ) {
                                c.strong()
                            } else {
                                Style::default().fg(c.green)
                            };
                            row.push(Span::styled(word.to_owned(), style));
                        }
                    } else {
                        row.push(Span::styled(
                            line.to_owned(),
                            if emphasis > 0 { c.strong() } else { c.text() },
                        ));
                    }
                }
            }
            Event::Code(code) => row.push(Span::styled(
                code.into_string(),
                Style::default().fg(c.green),
            )),
            Event::Start(Tag::CodeBlock(_)) => {
                code = true;
                row.push(Span::styled(" ─ code", c.quiet()));
                lines.push(Line::from(std::mem::take(&mut row)));
            }
            Event::End(TagEnd::CodeBlock) => {
                code = false;
                if !row.is_empty() {
                    lines.push(Line::from(std::mem::take(&mut row)));
                }
            }
            Event::Start(Tag::Strong | Tag::Emphasis | Tag::Heading { .. }) => emphasis += 1,
            Event::End(TagEnd::Strong | TagEnd::Emphasis) => emphasis = emphasis.saturating_sub(1),
            Event::End(TagEnd::Heading(_)) => {
                emphasis = emphasis.saturating_sub(1);
                lines.push(Line::from(std::mem::take(&mut row)));
            }
            Event::Start(Tag::Item) => row.push(Span::styled(" • ", c.accent)),
            Event::Start(Tag::BlockQuote(_)) => row.push(Span::styled(" │ ", c.muted)),
            Event::Start(Tag::TableCell) if !row.is_empty() => {
                row.push(Span::styled(" │ ", c.muted))
            }
            Event::End(TagEnd::TableRow | TagEnd::TableHead | TagEnd::Paragraph | TagEnd::Item)
            | Event::HardBreak => {
                if !row.is_empty() {
                    lines.push(Line::from(std::mem::take(&mut row)));
                }
            }
            Event::SoftBreak => row.push(Span::raw(" ")),
            Event::Rule => lines.push(Line::styled(" ─────────────", c.quiet())),
            Event::TaskListMarker(checked) => {
                row.push(Span::raw(if checked { "[x] " } else { "[ ] " }))
            }
            _ => {}
        }
    }
    if !row.is_empty() {
        lines.push(Line::from(row));
    }
    lines
}

fn draw_text(
    frame: &mut Frame,
    area: Rect,
    lines: Vec<Line<'static>>,
    scroll: usize,
    bottom: bool,
    c: Colors,
) {
    if area.is_empty() {
        return;
    }
    let width = usize::from(area.width.max(1));
    let count = lines
        .iter()
        .map(|line| line.width().max(1).div_ceil(width))
        .sum::<usize>();
    let max = count.saturating_sub(usize::from(area.height));
    let offset = if bottom {
        max.saturating_sub(scroll)
    } else {
        max.saturating_sub(scroll)
            .min(if scroll == 0 { 0 } else { max })
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .style(c.text())
            .wrap(Wrap { trim: false })
            .scroll((offset.min(65535) as u16, 0)),
        area,
    );
}

fn draw_panel(frame: &mut Frame, state: &State, area: Rect, c: Colors) {
    let list = state.filtered();
    let selected = state.chosen();
    let detail = if !state.detail.is_empty() {
        state.detail.as_str()
    } else if state.panel.body.is_empty() {
        selected
            .and_then(|index| state.panel.detail.get(index))
            .map(String::as_str)
            .unwrap_or("")
    } else {
        &state.panel.body
    };
    let (left, right) = if list.is_empty() {
        (Rect::default(), area)
    } else if area.width >= 76 {
        let values = cuts(
            area,
            Direction::Horizontal,
            [Constraint::Percentage(38), Constraint::Percentage(62)],
        );
        (values[0], values[1])
    } else {
        let values = cuts(
            area,
            Direction::Vertical,
            [Constraint::Percentage(38), Constraint::Percentage(62)],
        );
        (values[0], values[1])
    };
    if !left.is_empty() {
        let max = left.height.saturating_sub(1) as usize;
        let start = list_start(state.selection, max);
        let rows = list
            .iter()
            .skip(start)
            .take(max)
            .map(|index| {
                let label = &state.panel.rows[*index].1;
                let style = if Some(*index) == selected {
                    c.strong().bg(c.focus)
                } else {
                    c.text()
                };
                ListItem::new(format!(
                    " {} {}",
                    if Some(*index) == selected { "›" } else { " " },
                    clean(label)
                ))
                .style(style)
            })
            .collect::<Vec<_>>();
        frame.render_widget(
            List::new(rows).block(
                Block::default()
                    .borders(Borders::TOP)
                    .border_style(c.quiet())
                    .title(Span::styled(
                        if state.filter.is_empty() {
                            format!(" {} ", state.page.title())
                        } else {
                            format!(" Filter: {} ", clean(&state.filter))
                        },
                        c.quiet(),
                    )),
            ),
            left,
        );
    }
    let right = match state.graph {
        Graph::Rates if !state.panel.scores.is_empty() => {
            let sections = cuts(
                right,
                Direction::Vertical,
                [Constraint::Length(4), Constraint::Min(1)],
            );
            let points = state
                .panel
                .scores
                .iter()
                .map(|(_, score)| *score)
                .collect::<Vec<_>>();
            frame.render_widget(
                Sparkline::default()
                    .data(&points)
                    .max(100)
                    .style(Style::default().fg(c.accent))
                    .block(Block::default().title(" Measured success rates · 0–100% ")),
                sections[0],
            );
            sections[1]
        }
        graph @ (Graph::Progress | Graph::Tradeoff) => {
            let (points, title, label, style) = match graph {
                Graph::Progress => (
                    &state.panel.progress,
                    " Recent completed trials · success rate ",
                    "Trial",
                    GraphType::Line,
                ),
                _ => (
                    &state.panel.tradeoff,
                    " Validation quality vs. recorded tokens ",
                    "Tokens",
                    GraphType::Scatter,
                ),
            };
            if points.is_empty() || right.height < 14 {
                right
            } else {
                let max = points.iter().map(|(x, _)| *x).fold(1.0, f64::max);
                let min = if matches!(graph, Graph::Progress) {
                    points.first().map_or(0.0, |(x, _)| *x - 1.0)
                } else {
                    0.0
                };
                let sections = cuts(
                    right,
                    Direction::Vertical,
                    [Constraint::Length(10), Constraint::Min(1)],
                );
                let data = Dataset::default()
                    .marker(Marker::Dot)
                    .graph_type(style)
                    .style(c.strong())
                    .data(points);
                frame.render_widget(
                    Chart::new(vec![data])
                        .block(Block::default().title(title))
                        .x_axis(
                            Axis::default()
                                .title(label)
                                .bounds([min, max])
                                .labels([format!("{min:.0}"), format!("{max:.0}")]),
                        )
                        .y_axis(Axis::default().bounds([0.0, 100.0]).labels(["0%", "100%"])),
                    sections[0],
                );
                sections[1]
            }
        }
        _ => right,
    };
    let mut lines = literal(
        if detail.is_empty() {
            state.page.hint()
        } else {
            detail
        },
        c.text(),
    );
    if state.page == Page::Project || state.page == Page::Checkpoints {
        for line in &mut lines {
            let text = line.to_string();
            if text.starts_with('+') {
                line.style = Style::default().fg(c.green);
            } else if text.starts_with('-') {
                line.style = Style::default().fg(c.danger);
            }
        }
    }
    let offset = state.scroll;
    if offset > 0 && !lines.is_empty() {
        let skip = offset.min(lines.len().saturating_sub(1));
        lines.drain(..skip);
    }
    draw_text(frame, right, lines, 0, false, c);
}

fn draw_editor(frame: &mut Frame, state: &State, area: Rect, c: Colors) {
    let label = if state.form.is_some() {
        " Configuration draft "
    } else if state.pending.is_empty() {
        " Input "
    } else {
        " Input · queued "
    };
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(if state.browser_focus {
            c.quiet()
        } else {
            c.strong()
        })
        .title(Span::styled(label, c.strong()));
    let inner = block.inner(area);
    let (line, col) = state.editor.position();
    let visible = usize::from(inner.height);
    let offset = line.saturating_sub(visible.saturating_sub(1));
    let horizontal = col.saturating_sub(usize::from(inner.width).saturating_sub(1));
    frame.render_widget(
        Paragraph::new(clean(&state.editor.text))
            .block(block)
            .style(c.text())
            .scroll((offset.min(65535) as u16, horizontal.min(65535) as u16)),
        area,
    );
    if !state.browser_focus
        && !state.palette
        && state.approval.is_none()
        && !state.ask_delete
        && !inner.is_empty()
    {
        frame.set_cursor_position(Position::new(
            inner.x + (col - horizontal).min(inner.width.saturating_sub(1) as usize) as u16,
            inner.y + (line - offset).min(inner.height.saturating_sub(1) as usize) as u16,
        ));
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width.saturating_sub(2));
    let height = height.min(area.height.saturating_sub(2));
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn modal(frame: &mut Frame, c: Colors, title: &str, body: String, border: Color) {
    let area = centered(frame.area(), 76, 16);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(clean(&body))
            .wrap(Wrap { trim: false })
            .style(c.text().bg(c.bg))
            .block(
                Block::bordered()
                    .border_style(Style::default().fg(border))
                    .title(Span::styled(format!(" {title} "), c.strong())),
            ),
        area,
    );
}

fn palette(frame: &mut Frame, state: &State, c: Colors) {
    let area = centered(frame.area(), 78, 17);
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_style(c.strong())
        .title(" Command palette ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = vec![
        Line::styled(
            format!(" › {}", clean(&state.palette_editor.text)),
            c.strong(),
        ),
        Line::raw(""),
    ];
    let max = inner.height.saturating_sub(3) as usize;
    let start = list_start(state.palette_row, max);
    for (row, (command, label)) in state
        .palette_items()
        .into_iter()
        .enumerate()
        .skip(start)
        .take(max)
    {
        let style = if row == state.palette_row {
            c.strong().bg(c.focus).add_modifier(Modifier::REVERSED)
        } else {
            c.text()
        };
        lines.push(Line::styled(format!(" /{command:<21} {label}"), style));
    }
    lines.push(
        Line::styled(" ↑↓ choose   Enter run   Tab insert   Esc close", c.quiet())
            .alignment(Alignment::Left),
    );
    frame.render_widget(Paragraph::new(lines), inner);
}
