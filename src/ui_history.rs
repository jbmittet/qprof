//! Rendering for the History tab and the interactive Query Timeline & Graph modal.

use crate::app::{App, HistoryPanel, HistoryViewState};
use chrono::{DateTime, Local};
use db_tools_core::fmt::{fmt_compact, fmt_ms};
use db_tools_core::history::{
    HistoryMetric, MetricSegment, TimeRange, before_after_summary, sparkline_string,
};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Axis, Block, Borders, Cell, Chart, Clear, Dataset, GraphType, List, ListItem, ListState,
    Paragraph, Row as TuiRow, Table, TableState,
};

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;
const OK: Color = Color::Green;
const ERROR: Color = Color::Red;
const PLAN_COLOR: Color = Color::Magenta;
const PLAN_SELECTED: Color = Color::Yellow;
const SELECTED_BG: Color = Color::Rgb(30, 60, 90);

pub fn draw_history_tab(f: &mut Frame, app: &App, state: &mut TableState, area: Rect) {
    let show_mysql = app.profile.metrics.mysql();
    let work_header = if show_mysql { "Exam/call" } else { "Blks/call" };

    let head = TuiRow::new(vec![
        Cell::from("★"),
        Cell::from("Query"),
        Cell::from(right("Segs")),
        Cell::from(right("Plans")),
        Cell::from(right("Latest mean")),
        Cell::from(right("Trend")),
        Cell::from(right(work_header)),
        Cell::from("Latency"),
        Cell::from("Last plan"),
    ])
    .style(
        Style::default()
            .fg(Color::Gray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<TuiRow> = app
        .history_items
        .iter()
        .map(|item| {
            let star = if item.watched {
                Cell::from("★").style(Style::default().fg(Color::Yellow))
            } else {
                Cell::from(" ")
            };
            let plans_style = if item.plan_count > 1 {
                Style::default()
                    .fg(PLAN_COLOR)
                    .add_modifier(Modifier::BOLD)
            } else if item.plan_count == 0 {
                Style::default().fg(MUTED)
            } else {
                Style::default()
            };
            let latest_mean = item
                .latest_mean_ms
                .map(fmt_ms)
                .unwrap_or_else(|| "—".to_string());
            let (trend_text, trend_style) = format_trend(item.prev_mean_ms, item.latest_mean_ms);
            let work_val = if show_mysql {
                item.latest_rows_exam_per_call
                    .map(|v| HistoryMetric::RowsExaminedPerCall.format_value(v))
            } else {
                item.latest_blocks_per_call
                    .map(|v| HistoryMetric::BlocksPerCall.format_value(v))
            }
            .unwrap_or_else(|| "—".to_string());
            let spark = sparkline_string(&item.sparkline_means, 10);
            let last_plan = item
                .last_plan_at
                .map(fmt_epoch_short)
                .unwrap_or_else(|| "—".to_string());

            TuiRow::new(vec![
                star,
                Cell::from(single_line(&item.digest_text)),
                Cell::from(right(item.segment_count.to_string())),
                Cell::from(right(item.plan_count.to_string())).style(plans_style),
                Cell::from(right(latest_mean)),
                Cell::from(right(trend_text)).style(trend_style),
                Cell::from(right(work_val)),
                Cell::from(spark).style(Style::default().fg(ACCENT)),
                Cell::from(last_plan).style(Style::default().fg(MUTED)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(2),
        Constraint::Min(24),
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Length(11),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(16),
    ];

    let store_label = app
        .history_store
        .path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "in-memory (demo)".to_string());
    let watched_count = app.history_items.iter().filter(|i| i.watched).count();
    let title = format!(
        " History · {} tracked ({} ★ watched) · {} ",
        app.history_items.len(),
        watched_count,
        store_label
    );

    let table = Table::new(rows, widths)
        .header(head)
        .column_spacing(1)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED))
                .title(Span::styled(title, Style::default().fg(ACCENT))),
        )
        .row_highlight_style(
            Style::default()
                .bg(SELECTED_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");

    state.select(if app.history_items.is_empty() {
        None
    } else {
        Some(app.h_selected)
    });
    f.render_stateful_widget(table, area, state);

    if app.history_items.is_empty() {
        overlay_message(
            f,
            area,
            "No recorded history yet. Press w on a query in Queries to watch it, or wait for refreshes.",
        );
    }
}

pub fn draw_history_popup(f: &mut Frame, app: &App, state: &HistoryViewState) {
    let area = centered(
        f.area(),
        (f.area().width * 94 / 100).max(66),
        (f.area().height * 92 / 100).max(20),
    );
    f.render_widget(Clear, area);

    let watch_badge = if state.history.watched {
        "★ Watched · "
    } else {
        ""
    };
    let digest_short = if state.history.identity.digest.len() > 16 {
        &state.history.identity.digest[..16]
    } else {
        &state.history.identity.digest
    };
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(
            format!(" Query timeline · {watch_badge}digest {digest_short} "),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(9),
            Constraint::Length(10),
        ])
        .split(inner);

    draw_history_header(f, state, chunks[0]);
    draw_history_chart(f, state, chunks[1]);
    draw_history_bottom(f, app, state, chunks[2]);
}

fn draw_history_header(f: &mut Frame, state: &HistoryViewState, area: Rect) {
    let sql_preview = truncate(
        &single_line(&state.history.digest_text),
        area.width.saturating_sub(2) as usize,
    );

    let mut metric_spans = vec![Span::styled("Metric: ", Style::default().fg(MUTED))];
    for (idx, metric) in state.metrics.iter().enumerate() {
        if idx > 0 {
            metric_spans.push(Span::raw(" "));
        }
        let active = idx == state.metric_idx;
        let style = if active {
            Style::default()
                .bg(ACCENT)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        metric_spans.push(Span::styled(format!(" {} ", metric.short_label()), style));
    }

    let mut range_spans = vec![Span::styled("Window: ", Style::default().fg(MUTED))];
    for range in TimeRange::ALL {
        let active = *range == state.range;
        let style = if active {
            Style::default()
                .bg(Color::White)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        range_spans.push(Span::styled(format!(" {} ", range.label()), style));
        range_spans.push(Span::raw(" "));
    }
    range_spans.push(Span::raw("  "));
    range_spans.push(Span::styled("── metric  ", Style::default().fg(ACCENT)));
    range_spans.push(Span::styled("│ plan change  ", Style::default().fg(PLAN_COLOR)));
    range_spans.push(Span::styled("│ reset", Style::default().fg(ERROR)));

    let lines = vec![
        Line::from(Span::styled(sql_preview, Style::default().fg(Color::White))),
        Line::from(metric_spans),
        Line::from(range_spans),
    ];
    f.render_widget(Paragraph::new(lines), area);
}

fn draw_history_chart(f: &mut Frame, state: &HistoryViewState, area: Rect) {
    let metric = state.active_metric();
    let active_points: Vec<(&MetricSegment, f64)> = state
        .history
        .segments
        .iter()
        .filter(|s| !s.is_reset)
        .filter_map(|s| s.metric_value(metric).map(|v| (s, v)))
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(MUTED))
        .title(Span::styled(
            format!(
                " {} · {} segment(s) · {} plan(s) ",
                metric.label(),
                active_points.len(),
                state.history.plans.len()
            ),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        ));

    if active_points.is_empty() {
        f.render_widget(block, area);
        overlay_message(
            f,
            area,
            "No interval data for this metric yet — wait for another refresh or switch metric/window.",
        );
        return;
    }

    // Collect X bounds across active segments, resets, and plan markers.
    let mut x_min = i64::MAX;
    let mut x_max = i64::MIN;
    let mut y_max = 0.0f64;
    for (seg, val) in &active_points {
        x_min = x_min.min(seg.started_at);
        x_max = x_max.max(seg.ended_at);
        if val.is_finite() {
            y_max = y_max.max(*val);
        }
    }
    for seg in &state.history.segments {
        if seg.is_reset {
            x_min = x_min.min(seg.started_at);
            x_max = x_max.max(seg.ended_at);
        }
    }
    for plan in &state.history.plans {
        x_min = x_min.min(plan.captured_at);
        x_max = x_max.max(plan.captured_at);
    }
    if x_min >= x_max {
        x_min -= 30;
        x_max += 30;
    }

    let y_min = 0.0f64;
    let y_top = match metric {
        HistoryMetric::NoIndexPct | HistoryMetric::CacheHitPct => 100.0,
        _ => {
            if y_max <= 0.0 {
                1.0
            } else {
                y_max * 1.15
            }
        }
    };

    // Build step-plateau coordinates: each steady-state segment spans
    // `[started_at, ended_at]` at its exact weighted mean.
    let mut line_pts: Vec<(f64, f64)> = Vec::with_capacity(active_points.len() * 2);
    for (seg, val) in &active_points {
        line_pts.push((seg.started_at as f64, *val));
        if seg.ended_at > seg.started_at {
            line_pts.push((seg.ended_at as f64, *val));
        }
    }

    // Build vertical marker segments for plan versions and counter resets.
    let mut plan_guides: Vec<(Vec<(f64, f64)>, bool)> = Vec::new();
    for (idx, plan) in state.history.plans.iter().enumerate() {
        let x = plan.captured_at as f64;
        let selected = state.panel == HistoryPanel::Plans && idx == state.plan_selected;
        plan_guides.push((vec![(x, y_min), (x, y_top)], selected));
    }
    let mut reset_guides: Vec<Vec<(f64, f64)>> = Vec::new();
    for seg in &state.history.segments {
        if seg.is_reset {
            let x = seg.started_at as f64;
            reset_guides.push(vec![(x, y_min), (x, y_top)]);
        }
    }

    let mut datasets: Vec<Dataset> = Vec::new();
    for guide in &reset_guides {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::default().fg(ERROR))
                .data(guide),
        );
    }
    for (guide, selected) in &plan_guides {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::default().fg(if *selected { PLAN_SELECTED } else { PLAN_COLOR }))
                .data(guide),
        );
    }
    datasets.push(
        Dataset::default()
            .marker(Marker::Braille)
            .graph_type(if line_pts.len() == 1 {
                GraphType::Scatter
            } else {
                GraphType::Line
            })
            .style(Style::default().fg(ACCENT))
            .data(&line_pts),
    );

    let span_secs = x_max - x_min;
    let x_mid = x_min + span_secs / 2;
    let x_labels = vec![
        Span::styled(fmt_axis_time(x_min, span_secs), Style::default().fg(MUTED)),
        Span::styled(fmt_axis_time(x_mid, span_secs), Style::default().fg(MUTED)),
        Span::styled(fmt_axis_time(x_max, span_secs), Style::default().fg(MUTED)),
    ];
    let y_labels = vec![
        Span::styled(metric.format_value(y_min), Style::default().fg(MUTED)),
        Span::styled(
            metric.format_value((y_min + y_top) / 2.0),
            Style::default().fg(MUTED),
        ),
        Span::styled(metric.format_value(y_top), Style::default().fg(MUTED)),
    ];

    let chart = Chart::new(datasets)
        .block(block)
        .x_axis(
            Axis::default()
                .bounds([x_min as f64, x_max as f64])
                .labels(x_labels)
                .style(Style::default().fg(MUTED)),
        )
        .y_axis(
            Axis::default()
                .bounds([y_min, y_top])
                .labels(y_labels)
                .style(Style::default().fg(MUTED)),
        );

    f.render_widget(chart, area);
}

fn draw_history_bottom(f: &mut Frame, app: &App, state: &HistoryViewState, area: Rect) {
    let plans_active = state.panel == HistoryPanel::Plans;
    let title = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            format!(" Plan changes ({}) ", state.history.plans.len()),
            if plans_active {
                Style::default()
                    .bg(PLAN_COLOR)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(MUTED)
            },
        ),
        Span::raw(" "),
        Span::styled(
            format!(" Segments ({}) ", state.history.segments.len()),
            if !plans_active {
                Style::default()
                    .bg(ACCENT)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(MUTED)
            },
        ),
        Span::styled("  Tab switch · Enter inspect plan ", Style::default().fg(MUTED)),
    ]);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(MUTED))
        .title(title);

    if plans_active {
        if state.history.plans.is_empty() {
            f.render_widget(block, area);
            overlay_message(
                f,
                area,
                "No EXPLAIN plans recorded yet. Press x to capture a baseline plan now.",
            );
            return;
        }
        let items: Vec<ListItem> = state
            .history
            .plans
            .iter()
            .enumerate()
            .map(|(idx, plan)| {
                let tag = format!("P{}", idx + 1);
                let ts = fmt_epoch_short(plan.captured_at);
                let desc = if idx == 0 {
                    plan.summary.as_str()
                } else if !plan.diff_summary.is_empty() {
                    plan.diff_summary.as_str()
                } else {
                    plan.summary.as_str()
                };
                let impact = if idx > 0 {
                    before_after_summary(
                        &state.history.segments,
                        plan.captured_at,
                        app.profile.metrics,
                    )
                } else {
                    None
                };
                let mut spans = vec![
                    Span::styled(
                        format!("{tag:<3} "),
                        Style::default()
                            .fg(PLAN_COLOR)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("{ts} "), Style::default().fg(MUTED)),
                    Span::styled(
                        format!("[{}] ", plan.plan_source.badge()),
                        Style::default().fg(Color::Yellow),
                    ),
                    Span::styled(desc.to_string(), Style::default().fg(Color::White)),
                ];
                if let Some(impact) = impact {
                    spans.push(Span::styled(
                        format!("  ·  {impact}"),
                        Style::default().fg(OK),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items)
            .block(block)
            .highlight_style(
                Style::default()
                    .bg(SELECTED_BG)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▸ ");
        let mut list_state = ListState::default().with_selected(Some(state.plan_selected));
        f.render_stateful_widget(list, area, &mut list_state);
    } else {
        if state.history.segments.is_empty() {
            f.render_widget(block, area);
            overlay_message(f, area, "No metric segments recorded in this window.");
            return;
        }
        let show_mysql = app.profile.metrics.mysql();
        let items: Vec<ListItem> = state
            .history
            .segments
            .iter()
            .map(|seg| {
                if seg.is_reset {
                    return ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{} ", fmt_epoch_short(seg.started_at)),
                            Style::default().fg(MUTED),
                        ),
                        Span::styled(
                            "↻ Counter reset / server restart",
                            Style::default().fg(ERROR).add_modifier(Modifier::BOLD),
                        ),
                    ]));
                }
                let span = format_segment_span(seg.started_at, seg.ended_at);
                let mean = seg
                    .mean_latency_ms()
                    .map(fmt_ms)
                    .unwrap_or_else(|| "—".into());
                let extra = if show_mysql {
                    let exam = seg
                        .rows_examined_per_call()
                        .map(|v| HistoryMetric::RowsExaminedPerCall.format_value(v))
                        .unwrap_or_else(|| "—".into());
                    let ratio = seg
                        .rows_examined_per_sent()
                        .map(|v| HistoryMetric::RowsExaminedPerSent.format_value(v))
                        .unwrap_or_else(|| "—".into());
                    let no_idx = seg
                        .no_index_pct()
                        .map(|v| format!("{v:.0}%"))
                        .unwrap_or_else(|| "—".into());
                    format!("exam/call {exam} · ratio {ratio} · no-idx {no_idx}")
                } else {
                    let blks = seg
                        .blocks_per_call()
                        .map(|v| HistoryMetric::BlocksPerCall.format_value(v))
                        .unwrap_or_else(|| "—".into());
                    let hit = seg
                        .cache_hit_pct()
                        .map(|v| format!("{v:.1}%"))
                        .unwrap_or_else(|| "—".into());
                    format!("blks/call {blks} · cache {hit}")
                };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{span} "), Style::default().fg(MUTED)),
                    Span::styled(
                        format!("({}×, {} calls) ", seg.sample_count, fmt_compact(seg.calls)),
                        Style::default().fg(Color::Gray),
                    ),
                    Span::styled(
                        format!("mean {mean}  "),
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(extra, Style::default().fg(Color::White)),
                ]))
            })
            .collect();
        let list = List::new(items)
            .block(block)
            .highlight_style(
                Style::default()
                    .bg(SELECTED_BG)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▸ ");
        let mut list_state = ListState::default().with_selected(Some(state.segment_selected));
        f.render_stateful_widget(list, area, &mut list_state);
    }
}

fn format_trend(prev: Option<f64>, curr: Option<f64>) -> (String, Style) {
    let (Some(p), Some(c)) = (prev, curr) else {
        return ("—".to_string(), Style::default().fg(MUTED));
    };
    if p <= 1e-6 {
        return ("—".to_string(), Style::default().fg(MUTED));
    }
    let pct = (c - p) / p * 100.0;
    if pct <= -10.0 {
        (format!("▼ {:.0}%", pct.abs()), Style::default().fg(OK))
    } else if pct >= 10.0 {
        (format!("▲ +{:.0}%", pct), Style::default().fg(ERROR))
    } else {
        ("≈ 0%".to_string(), Style::default().fg(MUTED))
    }
}

fn fmt_epoch_short(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn fmt_axis_time(ts: i64, span_secs: i64) -> String {
    let fmt = if span_secs <= 24 * 3_600 {
        "%H:%M"
    } else {
        "%m-%d %H:%M"
    };
    DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&Local).format(fmt).to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn format_segment_span(start: i64, end: i64) -> String {
    let s = DateTime::from_timestamp(start, 0).map(|dt| dt.with_timezone(&Local));
    let e = DateTime::from_timestamp(end, 0).map(|dt| dt.with_timezone(&Local));
    match (s, e) {
        (Some(s), Some(e)) if s.date_naive() == e.date_naive() => {
            format!("{}–{}", s.format("%m-%d %H:%M"), e.format("%H:%M"))
        }
        (Some(s), Some(e)) => {
            format!("{}–{}", s.format("%m-%d %H:%M"), e.format("%m-%d %H:%M"))
        }
        _ => format!("{start}–{end}"),
    }
}

fn right(s: impl Into<String>) -> Line<'static> {
    Line::from(s.into()).alignment(Alignment::Right)
}

fn single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else if max <= 1 {
        "…".to_string()
    } else {
        let mut out: String = s.chars().take(max - 1).collect();
        out.push('…');
        out
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

fn overlay_message(f: &mut Frame, area: Rect, msg: &str) {
    if area.height < 4 || area.width < 20 {
        return;
    }
    let width = (msg.chars().count() as u16 + 4).min(area.width.saturating_sub(4));
    let rect = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + area.height / 2,
        width,
        height: 1,
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            msg.to_string(),
            Style::default().fg(MUTED),
        ))),
        rect,
    );
}
