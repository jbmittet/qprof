//! Rendering for the History tab and the interactive Query Timeline & Graph modal.

use crate::app::{HistoryPanel, HistoryState, HistoryViewState};
use super::{
    ACCENT, ERROR, MUTED, OK, SELECTED_BG, centered, overlay_message, right, single_line, truncate,
};
use chrono::{DateTime, Local};
use qprof_core::fmt::{fmt_compact, fmt_ms};
use qprof_core::history::{
    HistoryMetric, MetricSegment, SegmentKind, TimeRange, before_after_summary, sparkline_string,
};
use qprof_core::model::Metrics;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Axis, Block, Borders, Cell, Chart, Clear, Dataset, GraphType, List, ListItem, ListState,
    Paragraph, Row as TuiRow, Table, TableState,
};
use std::path::Path;

const PLAN_COLOR: Color = Color::Magenta;
const PLAN_SELECTED: Color = Color::Yellow;

pub fn draw_history_tab(
    f: &mut Frame,
    history: &HistoryState,
    metrics: Metrics,
    history_path: Option<&Path>,
    state: &mut TableState,
    area: Rect,
) {
    let work_header = match (metrics.rows_examined(), metrics.shared_blocks()) {
        (true, true) => "Work/call",
        (true, false) => "Exam/call",
        (false, true) => "Blks/call",
        (false, false) => "Work/call",
    };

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

    let rows: Vec<TuiRow> = history
        .items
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
            let work_val = if metrics.rows_examined() {
                item.latest_rows_exam_per_call
                    .map(|v| HistoryMetric::RowsExaminedPerCall.format_value(v))
            } else {
                None
            }
            .or_else(|| {
                metrics.shared_blocks().then(|| {
                    item.latest_blocks_per_call
                        .map(|v| HistoryMetric::BlocksPerCall.format_value(v))
                })?
            })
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

    let store_label = history_path
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "in-memory (demo)".to_string());
    let watched_count = history.items.iter().filter(|i| i.watched).count();
    let title = format!(
        " History · {} tracked ({} ★ watched) · {} ",
        history.items.len(),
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

    state.select(if history.items.is_empty() {
        None
    } else {
        Some(history.selected)
    });
    f.render_stateful_widget(table, area, state);

    if history.items.is_empty() {
        overlay_message(
            f,
            area,
            "No recorded history yet. Press w on a query in Queries to watch it, or wait for refreshes.",
        );
    }
}

pub fn draw_history_popup(f: &mut Frame, metrics: Metrics, state: &HistoryViewState) {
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
    draw_history_chart(f, metrics, state, chunks[1]);
    draw_history_bottom(f, metrics, state, chunks[2]);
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
    range_spans.push(Span::styled("━━ selected  ", Style::default().fg(PLAN_SELECTED)));
    range_spans.push(Span::styled("── metric  ", Style::default().fg(ACCENT)));
    range_spans.push(Span::styled("│ plan  ", Style::default().fg(PLAN_COLOR)));
    range_spans.push(Span::styled("│ reset", Style::default().fg(ERROR)));

    let lines = vec![
        Line::from(Span::styled(sql_preview, Style::default().fg(Color::White))),
        Line::from(metric_spans),
        Line::from(range_spans),
    ];
    f.render_widget(Paragraph::new(lines), area);
}

/// One vertical guide marker (plan version `P1`/`P2` or counter reset `R`) on
/// the history chart.
#[derive(Debug, Clone)]
struct ChartMarker {
    x: f64,
    label: String,
    selected: bool,
    guide: Vec<(f64, f64)>,
}

/// Pure, widget-independent view model for the History timeline chart:
/// bounds, axis labels, step-plateau series, selection highlights, and markers.
#[derive(Debug, Clone)]
struct HistoryChartModel {
    metric: HistoryMetric,
    active_count: usize,
    plan_count: usize,
    callout: Option<String>,
    x_bounds: [f64; 2],
    y_bounds: [f64; 2],
    x_labels: [String; 3],
    y_labels: [String; 3],
    line_pts: Vec<(f64, f64)>,
    highlight_pts: Vec<(f64, f64)>,
    bracket_guides: Vec<Vec<(f64, f64)>>,
    plan_markers: Vec<ChartMarker>,
    reset_markers: Vec<ChartMarker>,
    floating_label: Option<(f64, f64, String)>,
}

impl HistoryChartModel {
    fn build(state: &HistoryViewState, metrics: Metrics) -> Self {
        let metric = state.active_metric();

        // Assign sequential `S1`, `S2`, … tags to active segments so the chart
        // callout and bottom list share the exact same labels.
        let mut seg_labels: Vec<String> = Vec::with_capacity(state.history.segments.len());
        let mut active_num = 0usize;
        for seg in &state.history.segments {
            if seg.is_reset() {
                seg_labels.push("R".to_string());
            } else {
                active_num += 1;
                seg_labels.push(format!("S{active_num}"));
            }
        }

        let active_points: Vec<(usize, &MetricSegment, f64)> = state
            .history
            .segments
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.is_reset())
            .filter_map(|(i, s)| s.metric_value(metric).map(|v| (i, s, v)))
            .collect();

        let callout = selected_chart_callout(metrics, state, &seg_labels, metric);
        let plan_count = state.history.plans.len();

        if active_points.is_empty() {
            return Self {
                metric,
                active_count: 0,
                plan_count,
                callout,
                x_bounds: [0.0, 1.0],
                y_bounds: [0.0, 1.0],
                x_labels: [String::new(), String::new(), String::new()],
                y_labels: [String::new(), String::new(), String::new()],
                line_pts: Vec::new(),
                highlight_pts: Vec::new(),
                bracket_guides: Vec::new(),
                plan_markers: Vec::new(),
                reset_markers: Vec::new(),
                floating_label: None,
            };
        }

        // Collect X bounds across active segments, resets, and plan markers, then
        // add ~4% horizontal padding so P1 and the latest segment stay off the axes.
        let mut data_min = i64::MAX;
        let mut data_max = i64::MIN;
        let mut y_max = 0.0f64;
        for (_, seg, val) in &active_points {
            data_min = data_min.min(seg.started_at);
            data_max = data_max.max(seg.ended_at);
            if val.is_finite() {
                y_max = y_max.max(*val);
            }
        }
        for seg in &state.history.segments {
            if seg.is_reset() {
                data_min = data_min.min(seg.started_at);
                data_max = data_max.max(seg.ended_at);
            }
        }
        for plan in &state.history.plans {
            data_min = data_min.min(plan.captured_at);
            data_max = data_max.max(plan.captured_at);
        }
        if data_min >= data_max {
            data_min -= 30;
            data_max += 30;
        }
        let span_secs = data_max - data_min;
        let x_pad = (span_secs as f64 * 0.04).max(1.0);
        let x_lo = data_min as f64 - x_pad;
        let x_hi = data_max as f64 + x_pad;

        let y_min = 0.0f64;
        let y_top = match metric {
            HistoryMetric::NoIndexPct | HistoryMetric::CacheHitPct => 100.0,
            _ => {
                if y_max <= 0.0 {
                    1.0
                } else {
                    y_max * 1.22
                }
            }
        };

        // Build step-plateau coordinates for the full metric curve.
        let mut line_pts: Vec<(f64, f64)> = Vec::with_capacity(active_points.len() * 2);
        for (_, seg, val) in &active_points {
            line_pts.push((seg.started_at as f64, *val));
            if seg.ended_at > seg.started_at {
                line_pts.push((seg.ended_at as f64, *val));
            }
        }

        // Build highlighted curve & edge guides for the currently selected item.
        let mut highlight_pts: Vec<(f64, f64)> = Vec::new();
        let mut bracket_guides: Vec<Vec<(f64, f64)>> = Vec::new();
        let mut floating_label: Option<(f64, f64, String)> = None;

        match state.panel {
            HistoryPanel::Plans => {
                if let Some(plan) = state.history.plans.get(state.plan_selected) {
                    let win_start = plan.captured_at;
                    let win_end = state
                        .history
                        .plans
                        .get(state.plan_selected + 1)
                        .map(|next| next.captured_at)
                        .unwrap_or(data_max);
                    for (_, seg, val) in &active_points {
                        let s = seg.started_at.max(win_start);
                        let e = seg.ended_at.min(win_end);
                        if e >= s {
                            highlight_pts.push((s as f64, *val));
                            if e > s {
                                highlight_pts.push((e as f64, *val));
                            }
                        }
                    }
                }
            }
            HistoryPanel::Segments => {
                if let Some(seg) = state.history.segments.get(state.segment_selected)
                    && !seg.is_reset()
                {
                    let tag = &seg_labels[state.segment_selected];
                    if let Some(val) = seg.metric_value(metric) {
                        highlight_pts.push((seg.started_at as f64, val));
                        if seg.ended_at > seg.started_at {
                            highlight_pts.push((seg.ended_at as f64, val));
                        }
                        bracket_guides.push(vec![
                            (seg.started_at as f64, y_min),
                            (seg.started_at as f64, val),
                        ]);
                        if seg.ended_at > seg.started_at {
                            bracket_guides.push(vec![
                                (seg.ended_at as f64, y_min),
                                (seg.ended_at as f64, val),
                            ]);
                        }
                        let mid_x = (seg.started_at as f64 + seg.ended_at as f64) / 2.0;
                        floating_label =
                            Some((mid_x, val, format!(" {tag}: {} ", metric.format_value(val))));
                    } else {
                        bracket_guides.push(vec![
                            (seg.started_at as f64, y_min),
                            (seg.started_at as f64, y_top),
                        ]);
                        if seg.ended_at > seg.started_at {
                            bracket_guides.push(vec![
                                (seg.ended_at as f64, y_min),
                                (seg.ended_at as f64, y_top),
                            ]);
                        }
                    }
                }
            }
        }

        // Build vertical marker lines for plan versions and counter resets.
        let plan_markers = state
            .history
            .plans
            .iter()
            .enumerate()
            .map(|(idx, plan)| {
                let x = plan.captured_at as f64;
                ChartMarker {
                    x,
                    label: format!("P{}", idx + 1),
                    selected: state.panel == HistoryPanel::Plans && idx == state.plan_selected,
                    guide: vec![(x, y_min), (x, y_top)],
                }
            })
            .collect();

        let reset_markers = state
            .history
            .segments
            .iter()
            .enumerate()
            .filter(|(_, seg)| seg.is_reset())
            .map(|(idx, seg)| {
                let x = seg.started_at as f64;
                ChartMarker {
                    x,
                    label: "R".to_string(),
                    selected: state.panel == HistoryPanel::Segments
                        && idx == state.segment_selected,
                    guide: vec![(x, y_min), (x, y_top)],
                }
            })
            .collect();

        let x_mid = data_min + span_secs / 2;
        let x_labels = [
            fmt_axis_time(data_min, span_secs),
            fmt_axis_time(x_mid, span_secs),
            fmt_axis_time(data_max, span_secs),
        ];
        let y_labels = [
            metric.format_value(y_min),
            metric.format_value((y_min + y_top) / 2.0),
            metric.format_value(y_top),
        ];

        Self {
            metric,
            active_count: active_points.len(),
            plan_count,
            callout,
            x_bounds: [x_lo, x_hi],
            y_bounds: [y_min, y_top],
            x_labels,
            y_labels,
            line_pts,
            highlight_pts,
            bracket_guides,
            plan_markers,
            reset_markers,
            floating_label,
        }
    }

    fn is_empty(&self) -> bool {
        self.active_count == 0
    }

    fn map_x(&self, x: f64, plot: Rect) -> u16 {
        let [lo, hi] = self.x_bounds;
        let frac = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
        plot.x + (frac * plot.width.saturating_sub(1) as f64).round() as u16
    }

    fn map_y(&self, y: f64, plot: Rect) -> u16 {
        let [lo, hi] = self.y_bounds;
        let frac = ((y - lo) / (hi - lo)).clamp(0.0, 1.0);
        plot.bottom().saturating_sub(1)
            - (frac * plot.height.saturating_sub(1) as f64).round() as u16
    }
}

fn draw_history_chart(f: &mut Frame, metrics: Metrics, state: &HistoryViewState, area: Rect) {
    let model = HistoryChartModel::build(state, metrics);

    let mut title_spans = vec![Span::styled(
        format!(
            " {} · {} segment(s) · {} plan(s) ",
            model.metric.label(),
            model.active_count,
            model.plan_count
        ),
        Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
    )];
    if let Some(text) = &model.callout {
        title_spans.push(Span::styled(
            format!("· ▸ {text} "),
            Style::default()
                .fg(PLAN_SELECTED)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(MUTED))
        .title(Line::from(title_spans));

    if model.is_empty() {
        f.render_widget(block, area);
        overlay_message(
            f,
            area,
            "No interval data for this metric yet — wait for another refresh or switch metric/window.",
        );
        return;
    }

    let mut datasets: Vec<Dataset> = Vec::new();
    for marker in &model.reset_markers {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::default().fg(if marker.selected { PLAN_SELECTED } else { ERROR }))
                .data(&marker.guide),
        );
    }
    for marker in &model.plan_markers {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::default().fg(if marker.selected {
                    PLAN_SELECTED
                } else {
                    PLAN_COLOR
                }))
                .data(&marker.guide),
        );
    }
    for guide in &model.bracket_guides {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::default().fg(Color::Yellow))
                .data(guide),
        );
    }
    datasets.push(
        Dataset::default()
            .marker(Marker::Braille)
            .graph_type(if model.line_pts.len() == 1 {
                GraphType::Scatter
            } else {
                GraphType::Line
            })
            .style(Style::default().fg(ACCENT))
            .data(&model.line_pts),
    );
    if !model.highlight_pts.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::HalfBlock)
                .graph_type(if model.highlight_pts.len() == 1 {
                    GraphType::Scatter
                } else {
                    GraphType::Line
                })
                .style(Style::default().fg(PLAN_SELECTED))
                .data(&model.highlight_pts),
        );
    }

    let x_labels: Vec<Span> = model
        .x_labels
        .iter()
        .map(|s| Span::styled(s.clone(), Style::default().fg(MUTED)))
        .collect();
    let y_labels: Vec<Span> = model
        .y_labels
        .iter()
        .map(|s| Span::styled(s.clone(), Style::default().fg(MUTED)))
        .collect();

    let chart = Chart::new(datasets)
        .block(block)
        .x_axis(
            Axis::default()
                .bounds(model.x_bounds)
                .labels(x_labels)
                .style(Style::default().fg(MUTED)),
        )
        .y_axis(
            Axis::default()
                .bounds(model.y_bounds)
                .labels(y_labels)
                .style(Style::default().fg(MUTED)),
        );

    f.render_widget(chart, area);

    // Pin crisp `P1`/`P2`/`R` badges at the top of each vertical guide and an
    // inline value tag next to the highlighted segment using the exact plot
    // geometry discovered from the rendered axis corner.
    if let Some(plot) = find_chart_plot_area(f.buffer_mut(), area) {
        let buf = f.buffer_mut();
        // Paint unselected markers first so selected badges always stay visible on top.
        let mut selected_top_badge: Option<(u16, String, Style)> = None;
        for marker in &model.reset_markers {
            let col = model.map_x(marker.x, plot);
            if marker.selected {
                selected_top_badge = Some((
                    col,
                    format!("▸{}", marker.label),
                    Style::default()
                        .bg(ERROR)
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                paint_badge(
                    buf,
                    plot,
                    col,
                    plot.y,
                    &marker.label,
                    Style::default().fg(ERROR).add_modifier(Modifier::BOLD),
                );
            }
        }
        for marker in &model.plan_markers {
            let col = model.map_x(marker.x, plot);
            if marker.selected {
                selected_top_badge = Some((
                    col,
                    format!("▸{}", marker.label),
                    Style::default()
                        .bg(PLAN_SELECTED)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                paint_badge(
                    buf,
                    plot,
                    col,
                    plot.y,
                    &marker.label,
                    Style::default().fg(PLAN_COLOR).add_modifier(Modifier::BOLD),
                );
            }
        }
        if let Some((col, text, style)) = selected_top_badge {
            paint_badge(buf, plot, col, plot.y, &text, style);
        }

        if let Some((mid_x, val, label)) = &model.floating_label {
            let col = model.map_x(*mid_x, plot);
            let val_row = model.map_y(*val, plot);
            // Place above the plateau unless that would collide with the top
            // row of P#/R badges, in which case place just below the plateau.
            let label_row = if val_row >= plot.y + 2 {
                val_row - 1
            } else {
                (val_row + 1).min(plot.bottom().saturating_sub(1))
            };
            paint_badge(
                buf,
                plot,
                col,
                label_row,
                label,
                Style::default()
                    .bg(PLAN_SELECTED)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            );
        }
    }
}

fn selected_chart_callout(
    metrics: Metrics,
    state: &HistoryViewState,
    seg_labels: &[String],
    metric: HistoryMetric,
) -> Option<String> {
    match state.panel {
        HistoryPanel::Plans => {
            let plan = state.history.plans.get(state.plan_selected)?;
            let tag = format!("P{}", state.plan_selected + 1);
            let ts = fmt_epoch_short(plan.captured_at);
            if state.plan_selected > 0
                && let Some(impact) =
                    before_after_summary(&state.history.segments, plan.captured_at, metrics)
            {
                return Some(format!("{tag} ({ts}) · {impact}"));
            }
            Some(format!("{tag} ({ts}) · {}", truncate(&plan.summary, 36)))
        }
        HistoryPanel::Segments => {
            let seg = state.history.segments.get(state.segment_selected)?;
            let SegmentKind::Active(active) = &seg.kind else {
                return Some(format!(
                    "R · Counter reset ({})",
                    fmt_epoch_short(seg.started_at)
                ));
            };
            let tag = &seg_labels[state.segment_selected];
            let span = format_segment_span(seg.started_at, seg.ended_at);
            let val = seg
                .metric_value(metric)
                .map(|v| metric.format_value(v))
                .unwrap_or_else(|| "n/a".to_string());
            Some(format!("{tag} ({span}) · {val} ({}×)", active.sample_count))
        }
    }
}

/// Locate the chart's inner plotting rectangle by finding the `└` axis corner
/// that ratatui just drew.
fn find_chart_plot_area(buf: &ratatui::buffer::Buffer, area: Rect) -> Option<Rect> {
    if area.width < 6 || area.height < 5 {
        return None;
    }
    let x_start = area.x + 1;
    let x_end = area.right().saturating_sub(1);
    let y_start = area.y + 1;
    let y_end = area.bottom().saturating_sub(1);

    for y in (y_start..y_end).rev() {
        for x in x_start..x_end {
            if buf[(x, y)].symbol() == "└" {
                let plot_x = x + 1;
                let plot_w = x_end.saturating_sub(plot_x);
                let plot_h = y.saturating_sub(y_start);
                if plot_w >= 2 && plot_h >= 2 {
                    return Some(Rect {
                        x: plot_x,
                        y: y_start,
                        width: plot_w,
                        height: plot_h,
                    });
                }
                return None;
            }
        }
    }
    None
}

/// Paint a short text badge centered on `anchor_x`, clamped inside `plot`.
fn paint_badge(
    buf: &mut ratatui::buffer::Buffer,
    plot: Rect,
    anchor_x: u16,
    y: u16,
    text: &str,
    style: Style,
) {
    if y < plot.y || y >= plot.bottom() || plot.width == 0 {
        return;
    }
    let width = text.chars().count() as u16;
    if width == 0 || width > plot.width {
        return;
    }
    let min_x = plot.x;
    let max_x = plot.right().saturating_sub(width);
    let start_x = anchor_x.saturating_sub(width / 2).clamp(min_x, max_x);
    buf.set_string(start_x, y, text, style);
}

fn draw_history_bottom(f: &mut Frame, metrics: Metrics, state: &HistoryViewState, area: Rect) {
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
                        metrics,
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
        let mut active_num = 0usize;
        let items: Vec<ListItem> = state
            .history
            .segments
            .iter()
            .map(|seg| {
                let SegmentKind::Active(active) = &seg.kind else {
                    return ListItem::new(Line::from(vec![
                        Span::styled(
                            "R   ",
                            Style::default().fg(ERROR).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("{} ", fmt_epoch_short(seg.started_at)),
                            Style::default().fg(MUTED),
                        ),
                        Span::styled(
                            "↻ Counter reset / server restart",
                            Style::default().fg(ERROR).add_modifier(Modifier::BOLD),
                        ),
                    ]));
                };
                active_num += 1;
                let tag = format!("S{active_num}");
                let span = format_segment_span(seg.started_at, seg.ended_at);
                let mean = seg
                    .mean_latency_ms()
                    .map(fmt_ms)
                    .unwrap_or_else(|| "—".into());
                let extra = if metrics.rows_examined()
                    && (seg.rows_examined_per_call().is_some() || !metrics.shared_blocks())
                {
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
                    Span::styled(
                        format!("{tag:<3} "),
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("{span} "), Style::default().fg(MUTED)),
                    Span::styled(
                        format!(
                            "({}×, {} calls) ",
                            active.sample_count,
                            fmt_compact(active.calls)
                        ),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::QueryHistory;
    use qprof_core::history::{CounterDelta, DigestIdentity, PlanSource, PlanVersion};

    fn sample_state(panel: HistoryPanel) -> HistoryViewState {
        let seg1 = MetricSegment::from_delta(
            1_000,
            2_000,
            &CounterDelta {
                elapsed_secs: 1_000.0,
                calls: 100,
                time_ms: 10_000.0,
                rows_examined: Some(500_000),
                rows_sent: Some(1_000),
                ..Default::default()
            },
        );
        let reset = MetricSegment::reset_marker(2_050);
        let seg2 = MetricSegment::from_delta(
            2_100,
            3_100,
            &CounterDelta {
                elapsed_secs: 1_000.0,
                calls: 100,
                time_ms: 500.0,
                rows_examined: Some(1_000),
                rows_sent: Some(1_000),
                ..Default::default()
            },
        );
        let plan1 = PlanVersion {
            id: 1,
            plan_hash: "h1".into(),
            captured_at: 1_000,
            plan_source: PlanSource::Demo,
            summary: "orders: ALL".into(),
            canonical_json: "{}".into(),
            rendered_plan: "ALL".into(),
            diff_summary: "initial plan".into(),
        };
        let plan2 = PlanVersion {
            id: 2,
            plan_hash: "h2".into(),
            captured_at: 2_050,
            plan_source: PlanSource::Demo,
            summary: "orders: range".into(),
            canonical_json: "{}".into(),
            rendered_plan: "range".into(),
            diff_summary: "orders: ALL → range".into(),
        };
        HistoryViewState {
            query_id: 1,
            history: QueryHistory {
                identity: DigestIdentity {
                    digest: "d1".into(),
                    schema: Some("shop".into()),
                    database: None,
                    user: None,
                },
                digest_text: "SELECT * FROM orders WHERE id = ?".into(),
                watched: true,
                segments: vec![seg1, reset, seg2],
                plans: vec![plan1, plan2],
            },
            metrics: vec![HistoryMetric::MeanLatency, HistoryMetric::CacheHitPct],
            metric_idx: 0,
            range: TimeRange::All,
            panel,
            plan_selected: 1,
            segment_selected: 2,
            live_row: None,
        }
    }

    #[test]
    fn chart_model_builds_bounds_markers_and_plan_highlight() {
        let state = sample_state(HistoryPanel::Plans);
        let model = HistoryChartModel::build(&state, Metrics::MYSQL);
        assert!(!model.is_empty());
        assert_eq!(model.active_count, 2);
        assert_eq!(model.plan_count, 2);
        assert_eq!(model.plan_markers.len(), 2);
        assert!(!model.plan_markers[0].selected);
        assert!(model.plan_markers[1].selected);
        assert_eq!(model.reset_markers.len(), 1);
        // X bounds include 4% horizontal padding around [1000, 3100].
        assert!(model.x_bounds[0] < 1_000.0);
        assert!(model.x_bounds[1] > 3_100.0);
        // Y top is 122% of max mean latency (100 ms).
        assert!((model.y_bounds[1] - 122.0).abs() < 1e-6);
        // Selected plan P2 covers seg2 ([2100, 3100]) only.
        assert_eq!(model.highlight_pts, vec![(2_100.0, 5.0), (3_100.0, 5.0)]);
        assert!(model.callout.as_deref().unwrap().contains("P2"));
    }

    #[test]
    fn chart_model_builds_segment_brackets_floating_label_and_coord_mapping() {
        let state = sample_state(HistoryPanel::Segments);
        let model = HistoryChartModel::build(&state, Metrics::MYSQL);
        assert_eq!(model.bracket_guides.len(), 2);
        let (mid_x, val, label) = model.floating_label.as_ref().expect("floating label");
        assert!((*mid_x - 2_600.0).abs() < 1e-6);
        assert!((*val - 5.0).abs() < 1e-6);
        assert!(label.contains("S2:"), "{label}");

        let plot = Rect::new(10, 5, 41, 11);
        assert_eq!(model.map_x(model.x_bounds[0], plot), 10);
        assert_eq!(model.map_x(model.x_bounds[1], plot), 50);
        assert_eq!(model.map_y(model.y_bounds[0], plot), 15);
        assert_eq!(model.map_y(model.y_bounds[1], plot), 5);
    }

    #[test]
    fn chart_model_handles_empty_metric_gracefully() {
        let mut state = sample_state(HistoryPanel::Plans);
        // CacheHitPct is None on MySQL-only segments.
        state.metric_idx = 1;
        let model = HistoryChartModel::build(&state, Metrics::MYSQL);
        assert!(model.is_empty());
        assert!(model.line_pts.is_empty());
    }
}
