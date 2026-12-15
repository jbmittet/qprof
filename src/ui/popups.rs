//! Modal popup renderers: Help, Sort, Filter, SaveView, Confirm,
//! RefreshInterval, Path, Detail/EXPLAIN, History delegation, and Error.

use super::{
    ACCENT, ERROR, MUTED, OK, SELECTED_BG, SORT_POPUP_TITLE, centered, history,
};
use crate::app::{ColumnLayout, DetailKind, FILTER_FIELDS, FilterForm, PathAction, Popup};
use crate::palette;
use qprof_core::model::{Metrics, SortColumn, SortSpec};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Wrap,
};

fn weight_text(column: SortColumn, weight: i32) -> String {
    if column == SortColumn::Query {
        "w=—".to_string()
    } else if weight > 0 {
        format!("w=+{weight}")
    } else {
        format!("w={weight}")
    }
}

fn weight_style(column: SortColumn, weight: i32) -> Style {
    if column == SortColumn::Query || weight == 0 {
        Style::default().fg(MUTED)
    } else if weight > 0 {
        Style::default().fg(OK)
    } else {
        Style::default().fg(Color::Yellow)
    }
}

/// Narrow read-only context required by popup renderers.
pub(super) struct PopupContext<'a> {
    pub sort: SortSpec,
    pub columns: &'a ColumnLayout,
    pub refresh_enabled: bool,
    pub metrics: Metrics,
}

/// Returns the clamped scroll offset when the popup is a detail.
pub(super) fn draw_popup(f: &mut Frame, ctx: PopupContext<'_>, popup: &Popup) -> Option<u16> {
    match popup {
        Popup::Help { scroll } => {
            let area = centered(
                f.area(),
                (f.area().width * 75 / 100).max(50),
                (f.area().height * 85 / 100).max(12),
            );
            let items: Vec<Line> = vec![
                help_line("Global", ""),
                help_line(
                    "1 / 2 / 3 / 4, Tab",
                    "switch between Queries, Sessions, Saved views and History",
                ),
                help_line("r / R", "refresh current tab / refresh everything"),
                help_line("A", "toggle auto-refresh"),
                help_line("I", "set the auto-refresh delay in seconds"),
                help_line("Ctrl+S", "save the current filters and ordering as a view"),
                help_line("W", "save current settings to the TOML file"),
                help_line("Ctrl+W", "reset the TOML settings file to defaults"),
                help_line("y", "copy SQL or the current plan/detail/error text"),
                help_line(
                    "Y",
                    "copy the whole query-detail panel (metrics, diagnosis, schema and SQL)",
                ),
                help_line(
                    "▌N (in EXPLAIN)",
                    "plan step N; its color matches the query text and step tags",
                ),
                help_line("? / F1", "this help"),
                help_line(
                    "Mouse wheel",
                    "scroll long popups or move the list selection",
                ),
                help_line("q / Ctrl+C", "quit"),
                Line::from(""),
                help_line("Queries", ""),
                help_line("j / k, PgUp/PgDn", "move the selection"),
                help_line(
                    "← / →",
                    "slide the Queries column window; Query and pinned columns stay visible",
                ),
                help_line(
                    "Enter",
                    "query details: full text, metrics, diagnosis, table columns/indexes",
                ),
                help_line("x (in a detail)", "EXPLAIN; cached until the detail closes"),
                help_line(
                    "w",
                    "watch/unwatch a query (tracks coalesced metrics + EXPLAIN plan changes)",
                ),
                help_line(
                    "t",
                    "open the query performance timeline, chart and plan-change log",
                ),
                help_line(
                    "Esc (in EXPLAIN)",
                    "return to the query detail; the plan stays cached",
                ),
                help_line(
                    "s",
                    "choose the sort column (sort key first, then pinned, then the rest); Enter applies, Space pins, d flips direction",
                ),
                help_line(
                    "+ / - (or = / _)",
                    "raise/lower the highlighted column's display weight; 0 restores the default order; W saves",
                ),
                help_line(
                    "0-9 (in the sort popup)",
                    "set the highlighted column's display weight directly; 0 clears it; W saves",
                ),
                help_line(
                    "h (in the sort popup)",
                    "hide or show the highlighted column; pinned columns cannot be hidden",
                ),
                help_line(
                    "H (in the sort popup)",
                    "hide all hideable columns, or show them all when every one is hidden",
                ),
                help_line(
                    "L",
                    "toggle compact / full column names in the table and sort popup; W saves",
                ),
                help_line("f", "edit filters (Tab/↑↓ move, Enter apply, Esc cancel)"),
                help_line("c", "clear all filters"),
                Line::from(""),
                help_line("Sessions", ""),
                help_line("Enter", "show the full current statement"),
                Line::from(""),
                help_line("Saved views", ""),
                help_line("Enter", "apply the selected view"),
                help_line("n", "save current filters as a new view"),
                help_line("d / e / E", "delete / export selected / export all views"),
                help_line("i", "import views from a JSON file"),
                Line::from(""),
                Line::from(Span::styled(
                    "Filter and sort criteria use engine-neutral names; metrics an engine cannot provide are hidden from the table and sort list.",
                    Style::default().fg(MUTED),
                )),
            ];
            return Some(render_scrollable_popup(
                f,
                area,
                " Help ",
                Paragraph::new(items).wrap(Wrap { trim: false }),
                *scroll,
                |percent| format!(" {percent}↑↓/PgUp/PgDn scroll · Esc / ? close "),
            ));
        }
        Popup::Sort {
            selected,
            direction,
            columns,
            ..
        } => {
            let height = (columns.len() as u16 + 5).min(f.area().height);
            let area = centered(f.area(), 76, height);
            let items: Vec<ListItem> = columns
                .iter()
                .enumerate()
                .map(|(index, col)| {
                    let current = *col == ctx.sort.column;
                    let shown_direction = if index == *selected {
                        direction.or_else(|| current.then_some(ctx.sort.desc))
                    } else if direction.is_none() && current {
                        Some(ctx.sort.desc)
                    } else {
                        None
                    };
                    let arrow = match shown_direction {
                        Some(true) => "▼",
                        Some(false) => "▲",
                        None => " ",
                    };
                    let label = format!("{arrow} {}", ctx.columns.labels.label(*col));
                    let hidden = ctx.columns.hidden.contains(col);
                    let mark = if hidden {
                        "✕"
                    } else if ctx.columns.sticky.contains(col) {
                        "*"
                    } else {
                        " "
                    };
                    let label_style = if current {
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    let mark_style = if hidden {
                        Style::default().fg(ERROR).add_modifier(Modifier::BOLD)
                    } else {
                        label_style
                    };
                    let hint = if *col == SortColumn::Query {
                        "always first · cannot be weighted"
                    } else {
                        col.hint().unwrap_or("")
                    };
                    let weight = ctx.columns.weights.get(col).copied().unwrap_or(0);
                    let weight_label = weight_text(*col, weight);
                    ListItem::new(Line::from(vec![
                        Span::styled(format!("{label:<22}"), label_style),
                        Span::styled(mark.to_string(), mark_style),
                        Span::raw(" "),
                        Span::styled(format!("{weight_label:<6}"), weight_style(*col, weight)),
                        Span::raw(" "),
                        Span::styled(hint.to_string(), Style::default().fg(MUTED)),
                    ]))
                })
                .collect();
            let mut state = ListState::default();
            state.select(Some(*selected));
            let list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(ACCENT))
                        .title(SORT_POPUP_TITLE),
                )
                .highlight_style(
                    Style::default()
                        .bg(SELECTED_BG)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("▸ ");
            f.render_widget(Clear, area);
            f.render_stateful_widget(list, area, &mut state);
        }
        Popup::Filter(form) => {
            let height = (FILTER_FIELDS.len() as u16 + 7).min(f.area().height);
            let area = centered(f.area(), 88, height);
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(" Filters — Tab/↑↓ move · Enter apply · Esc cancel ");
            let inner = block.inner(area);
            f.render_widget(block, area);
            let mut lines = Vec::new();
            for (i, field_label) in FILTER_FIELDS.iter().enumerate() {
                let selected = i == form.selected;
                let cursor = if selected { "▶ " } else { "  " };
                let label = format!("{field_label:<30}");
                let value = if FilterForm::is_toggle(i) {
                    let on = form.value(i) == "yes";
                    format!(
                        "[{}] {}",
                        if on { "x" } else { " " },
                        if on { "on" } else { "off" }
                    )
                } else {
                    let v = form.value(i);
                    if selected { format!("{v}▏") } else { v }
                };
                let style = if selected {
                    Style::default()
                        .bg(SELECTED_BG)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let content = format!("{cursor}{label} {value}");
                let padded = format!("{content:<width$}", width = inner.width as usize);
                lines.push(Line::from(Span::styled(padded, style)));
            }
            lines.push(Line::from(""));
            if let Some(err) = &form.error {
                lines.push(Line::from(Span::styled(
                    format!("⚠ {err}"),
                    Style::default().fg(ERROR),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "Space toggles on/off · empty fields ignored · criteria are ANDed.",
                    Style::default().fg(MUTED),
                )));
            }
            f.render_widget(Paragraph::new(lines), inner);
        }
        Popup::SaveView { name } => {
            let area = centered(f.area(), 64, 7);
            let text = vec![
                Line::from("Save the current filters and ordering as a reusable view."),
                Line::from(""),
                Line::from(vec![
                    Span::styled("Name: ", Style::default().fg(MUTED)),
                    Span::raw(name.clone()),
                    Span::styled("▏", Style::default().fg(ACCENT)),
                ]),
            ];
            render_popup_paragraph(
                f,
                area,
                " Save view ",
                Paragraph::new(text).wrap(Wrap { trim: false }),
                "Enter save · Esc cancel",
            );
        }
        Popup::Confirm(action) => {
            let (width, height, text) = match action {
                crate::app::ConfirmAction::OverwriteView { name } => (
                    64,
                    7,
                    vec![
                        Line::from(format!("A view named \"{name}\" already exists.")),
                        Line::from("Overwrite it with the current filters and ordering?"),
                    ],
                ),
                crate::app::ConfirmAction::DeleteView { name, .. } => (
                    64,
                    7,
                    vec![Line::from(format!("Delete the saved view \"{name}\"?"))],
                ),
                crate::app::ConfirmAction::DeleteHistory { preview, .. } => (
                    70,
                    7,
                    vec![Line::from(format!(
                        "Delete all recorded history and plans for \"{preview}\"?"
                    ))],
                ),
                crate::app::ConfirmAction::ResetSettings { path } => (
                    76,
                    8,
                    vec![
                        Line::from("Overwrite the settings file with the built-in defaults?"),
                        Line::from(""),
                        Line::from(Span::styled(
                            path.display().to_string(),
                            Style::default().fg(MUTED),
                        )),
                        Line::from("Current session values stay active until restart."),
                    ],
                ),
            };
            let area = centered(f.area(), width, height);
            render_popup_paragraph(
                f,
                area,
                action.title(),
                Paragraph::new(text).wrap(Wrap { trim: false }),
                action.prompt_hint(),
            );
        }
        Popup::RefreshInterval { value, error } => {
            let area = centered(f.area(), 70, 10);
            let state = if ctx.refresh_enabled { "on" } else { "off" };
            let mut text = vec![
                Line::from("How often the Queries/Sessions views refresh automatically."),
                Line::from(""),
                Line::from(vec![
                    Span::styled("Seconds: ", Style::default().fg(MUTED)),
                    Span::raw(value.clone()),
                    Span::styled("▏", Style::default().fg(ACCENT)),
                ]),
                Line::from(Span::styled(
                    format!("Auto-refresh is currently {state}."),
                    Style::default().fg(MUTED),
                )),
                Line::from(Span::styled(
                    "Backspace edits · Ctrl+U clears.",
                    Style::default().fg(MUTED),
                )),
            ];
            if let Some(err) = error {
                text.push(Line::from(Span::styled(
                    err.clone(),
                    Style::default().fg(ERROR),
                )));
            }
            render_popup_paragraph(
                f,
                area,
                " Refresh interval ",
                Paragraph::new(text).wrap(Wrap { trim: false }),
                "Enter apply · W apply & save · Esc cancel",
            );
        }
        Popup::Path { action, value } => {
            let (title, hint, what) = match action {
                PathAction::ExportSelected => (
                    " Export view to JSON ",
                    "Enter export · Esc cancel",
                    "File path for the selected view:",
                ),
                PathAction::ExportAll => (
                    " Export all views to JSON ",
                    "Enter export · Esc cancel",
                    "File path for all saved views:",
                ),
                PathAction::Import => (
                    " Import views from JSON ",
                    "Enter import · Esc cancel",
                    "Path of the JSON file to import:",
                ),
            };
            let area = centered(f.area(), 76, 7);
            let text = vec![
                Line::from(what),
                Line::from(""),
                Line::from(vec![
                    Span::raw(value.clone()),
                    Span::styled("▏", Style::default().fg(ACCENT)),
                ]),
                Line::from(Span::styled(
                    "Existing names are kept; imported duplicates are renamed.",
                    Style::default().fg(MUTED),
                )),
            ];
            render_popup_paragraph(
                f,
                area,
                title,
                Paragraph::new(text).wrap(Wrap { trim: false }),
                hint,
            );
        }
        Popup::Detail { doc, scroll, kind } => {
            let area = centered(
                f.area(),
                (f.area().width * 85 / 100).max(40),
                (f.area().height * 85 / 100).max(10),
            );
            let paragraph =
                Paragraph::new(palette::styled_lines(&doc.lines)).wrap(Wrap { trim: false });
            let title = format!(" {} ", doc.title);
            return Some(render_scrollable_popup(
                f,
                area,
                &title,
                paragraph,
                *scroll,
                |percent| match kind {
                    DetailKind::LivePlan | DetailKind::HistoryPlan => {
                        format!(" Esc back · {percent}↑↓/PgDn scroll ")
                    }
                    DetailKind::Query(_) => {
                        format!(" x EXPLAIN · {percent}↑↓/PgDn scroll · Esc close ")
                    }
                    DetailKind::Info => format!(" {percent}↑↓/PgDn scroll · Esc close "),
                },
            ));
        }
        Popup::History(state) => {
            history::draw_history_popup(f, ctx.metrics, state);
        }
        Popup::Error { title, body } => {
            let area = centered(
                f.area(),
                (f.area().width * 80 / 100).max(40),
                (f.area().height * 60 / 100).max(8),
            );
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ERROR))
                .title(Span::styled(
                    format!(" {title} "),
                    Style::default().fg(ERROR).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);
            f.render_widget(
                Paragraph::new(format!("{body}\n\nPress Esc or Enter to close."))
                    .wrap(Wrap { trim: false })
                    .style(Style::default().fg(Color::White)),
                inner,
            );
        }
    }
    None
}

/// Number of terminal rows a wrapped paragraph occupies at `width`.
///
/// This is the only use of ratatui's unstable `unstable-rendered-line-info`
/// feature (`Paragraph::line_count`, enabled in Cargo.toml). If a ratatui
/// upgrade changes or removes it, only this function needs updating.
fn wrapped_height(paragraph: &Paragraph, width: u16) -> usize {
    paragraph.line_count(width)
}

fn render_scrollable_popup(
    f: &mut Frame,
    area: Rect,
    title: &str,
    paragraph: Paragraph,
    requested_scroll: u16,
    make_hint: impl FnOnce(&str) -> String,
) -> u16 {
    let inner = Block::default().borders(Borders::ALL).inner(area);
    // Decide whether a scrollbar is needed using the full content width; when
    // it is, reserve the last column for the bar and recompute wrapping at the
    // narrower width.
    let needs_scrollbar =
        inner.width > 2 && wrapped_height(&paragraph, inner.width) > inner.height as usize;
    let content_area = if needs_scrollbar {
        Rect {
            width: inner.width - 1,
            ..inner
        }
    } else {
        inner
    };
    let total_lines = wrapped_height(&paragraph, content_area.width);
    let max_scroll = total_lines.saturating_sub(inner.height as usize) as u16;
    let scroll = requested_scroll.min(max_scroll);

    let percent = if max_scroll > 0 {
        let pct = ((scroll as f64 / max_scroll as f64) * 100.0).round() as u32;
        format!("{pct}% · ")
    } else {
        String::new()
    };
    let hint = make_hint(&percent);

    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(title.to_string())
        .title_bottom(Line::from(Span::styled(hint, Style::default().fg(MUTED))));
    f.render_widget(block, area);
    f.render_widget(paragraph.scroll((scroll, 0)), content_area);

    if needs_scrollbar && max_scroll > 0 {
        let scrollbar_area = Rect {
            x: inner.x + inner.width - 1,
            y: inner.y,
            width: 1,
            height: inner.height,
        };
        let scrollbar_positions = (max_scroll as usize).saturating_add(1);
        let mut state = ScrollbarState::new(scrollbar_positions)
            .position(scroll as usize)
            .viewport_content_length(inner.height as usize);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_style(Style::default().fg(ACCENT))
            .track_style(Style::default().fg(MUTED))
            .begin_style(Style::default().fg(MUTED))
            .end_style(Style::default().fg(MUTED));
        f.render_stateful_widget(scrollbar, scrollbar_area, &mut state);
    }
    scroll
}

fn render_popup_paragraph(
    f: &mut Frame,
    area: Rect,
    title: &str,
    paragraph: Paragraph,
    hint: &str,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(format!(" {title} "));
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    let hint_line = Line::from(Span::styled(hint.to_string(), Style::default().fg(MUTED)));
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    f.render_widget(paragraph, layout[0]);
    f.render_widget(Paragraph::new(hint_line), layout[1]);
}


fn help_line(keys: &str, description: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{keys:<22}"),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(description.to_string(), Style::default()),
    ])
}

