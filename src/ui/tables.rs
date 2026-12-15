//! Main-screen table renderers: Queries (sliding column window + dividers),
//! Sessions, and Saved Views.

use super::{
    ACCENT, COLUMN_SPACING, ERROR, HIGHLIGHT_SYMBOL, MUTED, SELECTED_BG, na_style, overlay_message,
    parse_time, right, short_time, single_line, truncate,
};
use crate::app::{HistoryState, QueriesState, SessionsState, ViewsState};
use chrono::{DateTime, Local, Utc};
use qprof_core::fmt::{fmt_compact, fmt_compact_opt, fmt_ms, fmt_rate};
use qprof_core::model::{
    ColumnLabels, Metrics, QueryRow, SortColumn, scroll_columns_for, sticky_columns_for,
};
use std::path::Path;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, HighlightSpacing, Row as TuiRow, Table, TableState};

/// Presentation for one Queries table column. The column identity stays
/// `SortColumn`; widths and cell formatters live here because they are ratatui
/// concerns. The order of `TABLE_COLUMNS` must match `model::COLUMN_ORDER`.
pub(super) struct ColumnSpec {
    pub(super) column: SortColumn,
    /// Alignment shared by the header and the cell contents: numeric/time
    /// values align right, text values align left.
    alignment: Alignment,
    /// Minimum width needed by the cell contents. The rendered width is
    /// [`Self::width`], which also reserves room for the header and its sort
    /// arrow.
    content_width: u16,
    cell: fn(&QueryRow) -> Cell<'static>,
}

impl ColumnSpec {
    /// Content width, or the width needed by the selected label — whichever is
    /// larger. The active sort column also reserves the two cells used by its
    /// ` ▼`/` ▲` arrow; other columns must not, or their right-aligned values
    /// drift away from the header.
    fn width(&self, labels: ColumnLabels, sorted: bool) -> u16 {
        let label = labels.label(self.column).chars().count() as u16;
        let header = label + if sorted { 2 } else { 0 };
        self.content_width.max(header)
    }
}

pub(super) const fn spec_for(column: SortColumn) -> ColumnSpec {
    match column {
        SortColumn::Query => ColumnSpec {
            column: SortColumn::Query,
            alignment: Alignment::Left,
            content_width: 20,
            cell: query_cell,
        },
        SortColumn::Calls => ColumnSpec {
            column: SortColumn::Calls,
            alignment: Alignment::Right,
            content_width: 7,
            cell: calls_cell,
        },
        SortColumn::TotalTime => ColumnSpec {
            column: SortColumn::TotalTime,
            alignment: Alignment::Right,
            content_width: 9,
            cell: total_time_cell,
        },
        SortColumn::MeanTime => ColumnSpec {
            column: SortColumn::MeanTime,
            alignment: Alignment::Right,
            content_width: 8,
            cell: mean_time_cell,
        },
        SortColumn::RowsExamined => ColumnSpec {
            column: SortColumn::RowsExamined,
            alignment: Alignment::Right,
            content_width: 9,
            cell: rows_examined_cell,
        },
        SortColumn::Schema => ColumnSpec {
            column: SortColumn::Schema,
            alignment: Alignment::Left,
            content_width: 14,
            cell: schema_cell,
        },
        SortColumn::Tables => ColumnSpec {
            column: SortColumn::Tables,
            alignment: Alignment::Left,
            content_width: 16,
            cell: tables_cell,
        },
        SortColumn::CallsPerSec => ColumnSpec {
            column: SortColumn::CallsPerSec,
            alignment: Alignment::Right,
            content_width: 7,
            cell: calls_per_sec_cell,
        },
        SortColumn::TimePerSec => ColumnSpec {
            column: SortColumn::TimePerSec,
            alignment: Alignment::Right,
            content_width: 8,
            cell: time_per_sec_cell,
        },
        SortColumn::RowsReturned => ColumnSpec {
            column: SortColumn::RowsReturned,
            alignment: Alignment::Right,
            content_width: 8,
            cell: rows_returned_cell,
        },
        SortColumn::User => ColumnSpec {
            column: SortColumn::User,
            alignment: Alignment::Left,
            content_width: 12,
            cell: user_cell,
        },
        SortColumn::MaxTime => ColumnSpec {
            column: SortColumn::MaxTime,
            alignment: Alignment::Right,
            content_width: 9,
            cell: max_time_cell,
        },
        SortColumn::NoIndexUsed => ColumnSpec {
            column: SortColumn::NoIndexUsed,
            alignment: Alignment::Right,
            content_width: 9,
            cell: no_index_cell,
        },
        SortColumn::BlocksTouched => ColumnSpec {
            column: SortColumn::BlocksTouched,
            alignment: Alignment::Right,
            content_width: 9,
            cell: blocks_cell,
        },
        SortColumn::CacheHit => ColumnSpec {
            column: SortColumn::CacheHit,
            alignment: Alignment::Right,
            content_width: 9,
            cell: cache_hit_cell,
        },
        SortColumn::LastSeen => ColumnSpec {
            column: SortColumn::LastSeen,
            alignment: Alignment::Right,
            content_width: 12,
            cell: last_seen_cell,
        },
    }
}

/// Rendered width of `column` under the selected label style. Only the active
/// sort column reserves space for the sort arrow.
fn column_width(column: SortColumn, labels: ColumnLabels, sort: SortColumn) -> u16 {
    spec_for(column).width(labels, column == sort)
}

fn query_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(single_line(&r.query))
}

fn calls_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(fmt_compact(r.calls)))
}

fn total_time_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(fmt_ms(r.total_time_ms)))
}

fn mean_time_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(fmt_ms(r.mean_time_ms)))
}

fn rows_examined_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(fmt_compact_opt(r.rows_examined))).style(na_style(r.rows_examined.is_none()))
}

fn schema_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(r.display_schema())
}

fn tables_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(r.table_summary())
}

fn rows_returned_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(fmt_compact_opt(r.rows_sent))).style(na_style(r.rows_sent.is_none()))
}

fn user_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(r.display_user())
}

fn max_time_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(
        r.max_time_ms.map(fmt_ms).unwrap_or_else(|| "—".to_string()),
    ))
    .style(na_style(r.max_time_ms.is_none()))
}

fn calls_per_sec_cell(r: &QueryRow) -> Cell<'static> {
    let value = r.interval.map(|i| fmt_rate(i.calls_per_sec()));
    Cell::from(right(value.clone().unwrap_or_else(|| "—".to_string())))
        .style(na_style(value.is_none()))
}

/// Execution time per second of wall time, e.g. `2.31 s` (≈ 2.3 busy
/// connections) or `4.00 ms`.
fn time_per_sec_cell(r: &QueryRow) -> Cell<'static> {
    let value = r.interval.map(|i| fmt_ms(i.time_per_sec() * 1_000.0));
    Cell::from(right(value.clone().unwrap_or_else(|| "—".to_string())))
        .style(na_style(value.is_none()))
}

fn no_index_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(fmt_compact_opt(r.no_index_used))).style(na_style(r.no_index_used.is_none()))
}

fn blocks_cell(r: &QueryRow) -> Cell<'static> {
    let blocks = r.blocks_touched();
    Cell::from(right(fmt_compact_opt(blocks))).style(na_style(blocks.is_none()))
}

fn cache_hit_cell(r: &QueryRow) -> Cell<'static> {
    let pct = r.cache_hit_pct();
    let text = pct
        .map(|p| format!("{p:.1}%"))
        .unwrap_or_else(|| "—".to_string());
    Cell::from(right(text)).style(na_style(pct.is_none()))
}

fn last_seen_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(fmt_last_seen(r.last_seen))).style(na_style(r.last_seen.is_none()))
}

fn fmt_last_seen(dt: Option<DateTime<Utc>>) -> String {
    dt.map(|d| d.with_timezone(&Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

/// Borders (2 cells) plus the `▸ ` row-selection symbol.
pub(super) const TABLE_CHROME: u16 = 4;

/// Width available to the sliding columns after Query and the sticky ones.
pub(super) fn scroll_budget(inner: u16, sticky: &[SortColumn], labels: ColumnLabels, sort: SortColumn) -> u16 {
    let sticky_width: u16 = sticky.iter().map(|c| column_width(*c, labels, sort)).sum();
    inner
        .saturating_sub(column_width(SortColumn::Query, labels, sort))
        .saturating_sub(sticky_width)
        .saturating_sub(sticky.len() as u16 * COLUMN_SPACING)
}

/// Smallest window start whose suffix still fits, so `→` stops at the end.
pub(super) fn max_scroll_offset(
    columns: &[SortColumn],
    budget: u16,
    labels: ColumnLabels,
    sort: SortColumn,
) -> usize {
    let Some(last) = columns.len().checked_sub(1) else {
        return 0;
    };
    let mut used = 0u16;
    let mut start = last;
    for i in (0..columns.len()).rev() {
        let cost = column_width(columns[i], labels, sort) + COLUMN_SPACING;
        if i == last || used + cost <= budget {
            used += cost;
            start = i;
        } else {
            break;
        }
    }
    start
}

/// Clamp `offset` to the width budget and return `[start, end)`.
fn visible_scroll_window(
    columns: &[SortColumn],
    offset: usize,
    budget: u16,
    labels: ColumnLabels,
    sort: SortColumn,
) -> (usize, usize) {
    if columns.is_empty() {
        return (0, 0);
    }
    let start = offset.min(max_scroll_offset(columns, budget, labels, sort));
    let mut used = 0u16;
    let mut end = start;
    for (i, column) in columns.iter().enumerate().skip(start) {
        let cost = column_width(*column, labels, sort) + COLUMN_SPACING;
        if i == start || used + cost <= budget {
            used += cost;
            end = i + 1;
        } else {
            break;
        }
    }
    (start, end)
}

/// Width consumed by a run of columns, including one inter-column gap each.
fn columns_cost(columns: &[SortColumn], labels: ColumnLabels, sort: SortColumn) -> u16 {
    columns
        .iter()
        .map(|c| column_width(*c, labels, sort) + COLUMN_SPACING)
        .sum()
}

/// Width the Query column keeps while the window slides. Taking the widest
/// window any offset can produce means Query absorbs the same leftover at every
/// offset instead of resizing as columns scroll in and out.
fn stable_query_width(
    inner: u16,
    sticky: &[SortColumn],
    scroll: &[SortColumn],
    labels: ColumnLabels,
    sort: SortColumn,
) -> u16 {
    let budget = scroll_budget(inner, sticky, labels, sort);
    let widest = (0..scroll.len())
        .map(|offset| {
            let (start, end) = visible_scroll_window(scroll, offset, budget, labels, sort);
            columns_cost(&scroll[start..end], labels, sort)
        })
        .max()
        .unwrap_or(0);
    let sticky_width: u16 = sticky.iter().map(|c| column_width(*c, labels, sort)).sum();
    inner
        .saturating_sub(sticky_width)
        .saturating_sub(sticky.len() as u16 * COLUMN_SPACING)
        .saturating_sub(widest)
        .max(column_width(SortColumn::Query, labels, sort))
}

/// Returns `(clamped_offset, cols_overflow)` for the scrollable Queries columns.
pub(super) fn draw_queries(
    f: &mut Frame,
    queries: &QueriesState,
    history: &HistoryState,
    metrics: Metrics,
    max_rows: usize,
    state: &mut TableState,
    area: Rect,
) -> (usize, bool) {
    let sort = queries.sort;
    let header = |label: &str, col: SortColumn, alignment: Alignment| -> Cell<'static> {
        let sorted = sort.column == col;
        let arrow = if sorted {
            if sort.desc { " ▼" } else { " ▲" }
        } else {
            ""
        };
        let style = if sorted {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        Cell::from(Line::from(format!("{label}{arrow}")).alignment(alignment)).style(style)
    };

    let hidden = queries.columns.hidden.clone();
    // `d` selects the column and its direction immediately, so the pinned area
    // follows the active sort column.
    let sticky = sticky_columns_for(
        metrics,
        sort.column,
        &queries.columns.sticky,
        &queries.columns.weights,
    );
    let scroll = scroll_columns_for(
        metrics,
        sort.column,
        &sticky,
        &hidden,
        &queries.columns.weights,
    );
    let labels = queries.columns.labels;
    let inner = area.width.saturating_sub(TABLE_CHROME);
    let query_width = stable_query_width(inner, &sticky, &scroll, labels, sort.column);
    let (start, end) = visible_scroll_window(
        &scroll,
        queries.columns.offset,
        scroll_budget(inner, &sticky, labels, sort.column),
        labels,
        sort.column,
    );

    let mut rendered = Vec::with_capacity(1 + sticky.len() + (end - start));
    rendered.push(SortColumn::Query);
    rendered.extend(sticky.iter().copied());
    rendered.extend(scroll[start..end].iter().copied());

    let mut head_cells = Vec::with_capacity(rendered.len());
    let mut col_widths = Vec::with_capacity(rendered.len());
    for column in &rendered {
        let spec = spec_for(*column);
        head_cells.push(header(labels.label(spec.column), *column, spec.alignment));
        col_widths.push(if *column == SortColumn::Query {
            query_width
        } else {
            spec.width(labels, *column == sort.column)
        });
    }
    let widths: Vec<Constraint> = col_widths
        .iter()
        .map(|width| Constraint::Length(*width))
        .collect();
    // The bottom margin gives the header a blank row where we draw the
    // horizontal rule below the column names.
    let head = TuiRow::new(head_cells)
        .bottom_margin(1)
        .style(Style::default().add_modifier(Modifier::BOLD));

    let rows: Vec<TuiRow> = queries
        .visible
        .iter()
        .map(|r| {
            let watched = history.is_row_watched(r);
            TuiRow::new(
                rendered
                    .iter()
                    .map(|column| {
                        if *column == SortColumn::Query && watched {
                            Cell::from(Line::from(vec![
                                Span::styled("★ ", Style::default().fg(Color::Yellow)),
                                Span::raw(single_line(&r.query)),
                            ]))
                        } else {
                            (spec_for(*column).cell)(r)
                        }
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect();

    let mut title = format!(
        " Queries · {} match{} of {} · {}",
        queries.visible.len(),
        if queries.visible.len() == 1 { "" } else { "es" },
        queries.all.len(),
        sort.summary()
    );
    if start > 0 || end < scroll.len() {
        title.push_str(&format!(" · cols {}-{}/{}", start + 1, end, scroll.len()));
        if start > 0 {
            title.push_str(" ◀");
        }
        if end < scroll.len() {
            title.push_str(" ▶");
        }
    }
    title.push(' ');
    let mut title_spans = vec![Span::styled(title, Style::default().fg(ACCENT))];
    if queries.truncated {
        title_spans.push(Span::styled(
            format!("· ⚠ capped at {max_rows} (--max-rows) "),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if !hidden.is_empty() {
        title_spans.push(Span::styled(
            format!("· ⚠ {} hidden (s, h/H) ", hidden.len()),
            Style::default().fg(ERROR).add_modifier(Modifier::BOLD),
        ));
    }
    let border_style = if hidden.is_empty() {
        Style::default().fg(MUTED)
    } else {
        // A hidden column is easy to forget about; keep the reminder visible.
        Style::default().fg(ERROR)
    };

    let table = Table::new(rows, widths)
        .header(head)
        .column_spacing(COLUMN_SPACING)
        .highlight_spacing(HighlightSpacing::Always)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(Line::from(title_spans)),
        )
        .row_highlight_style(
            Style::default()
                .bg(SELECTED_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(HIGHLIGHT_SYMBOL);

    state.select(if queries.visible.is_empty() {
        None
    } else {
        Some(queries.selected)
    });
    f.render_stateful_widget(table, area, state);

    // The table has no vertical borders of its own, so paint a divider into
    // the middle of each inter-column gap. Doing it after the render keeps the
    // dividers aligned with the current sliding window.
    let table_inner = area.inner(Margin::new(1, 1));
    // Header row plus the blank margin row that holds the horizontal rule.
    let body_height = table_inner.height.saturating_sub(2);
    let visible_rows = queries
        .visible
        .len()
        .saturating_sub(state.offset())
        .min(body_height as usize) as u16;
    draw_column_separators(f, area, &col_widths, visible_rows);

    if queries.visible.is_empty() {
        let msg = if queries.all.is_empty() {
            "No query statistics yet. Press r to refresh."
        } else {
            "No query matches the current filters. Press c to clear them or f to edit."
        };
        overlay_message(f, area, msg);
    }
    (start, start > 0 || end < scroll.len())
}

/// Paint the column grid: a muted vertical rule in the middle of each
/// inter-column gap, plus a horizontal rule on the header's bottom-margin row.
/// `widths` is in rendered order, with Query first. The spacing is
/// `COLUMN_SPACING` cells, so each vertical rule keeps one blank cell on each
/// side.
fn draw_column_separators(f: &mut Frame, area: Rect, widths: &[u16], visible_rows: u16) {
    if widths.len() < 2 {
        return;
    }
    let inner = area.inner(Margin::new(1, 1));
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let mut x = inner.x + HIGHLIGHT_SYMBOL.chars().count() as u16;
    let mut gaps = Vec::with_capacity(widths.len() - 1);
    for (i, width) in widths.iter().enumerate() {
        x += *width;
        if i + 1 < widths.len() {
            gaps.push(x + COLUMN_SPACING / 2);
            x += COLUMN_SPACING;
        }
    }
    let rule_y = inner.y + 1;
    let bottom = (inner.y + 2 + visible_rows).min(inner.bottom());
    let buf = f.buffer_mut();
    for y in inner.y..bottom {
        for &gap in &gaps {
            if gap < inner.right() {
                grid_cell(buf, gap, y, "│");
            }
        }
    }
    if rule_y < inner.bottom() {
        for x in inner.x..inner.right() {
            let symbol = if gaps.contains(&x) { "┼" } else { "─" };
            grid_cell(buf, x, rule_y, symbol);
        }
    }
}

/// Style one grid-line cell without disturbing the row background.
fn grid_cell(buf: &mut ratatui::buffer::Buffer, x: u16, y: u16, symbol: &str) {
    let cell = &mut buf[(x, y)];
    cell.set_symbol(symbol);
    cell.set_style(Style::default().fg(MUTED).remove_modifier(Modifier::BOLD));
}

pub(super) fn draw_sessions(
    f: &mut Frame,
    sessions: &SessionsState,
    state: &mut TableState,
    area: Rect,
) {
    let head = TuiRow::new(vec![
        Cell::from("PID"),
        Cell::from("User"),
        Cell::from("Host"),
        Cell::from("Database"),
        Cell::from("State"),
        Cell::from(right("Duration")),
        Cell::from("Query"),
    ])
    .style(
        Style::default()
            .fg(Color::Gray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<TuiRow> = sessions
        .items
        .iter()
        .map(|s| {
            TuiRow::new(vec![
                Cell::from(s.id.clone()),
                Cell::from(s.user.clone().unwrap_or_else(|| "—".into())),
                Cell::from(s.host.clone().unwrap_or_else(|| "—".into())),
                Cell::from(s.database.clone().unwrap_or_else(|| "—".into())),
                Cell::from(s.state.clone().unwrap_or_else(|| "—".into())),
                Cell::from(right(
                    s.duration_ms.map(fmt_ms).unwrap_or_else(|| "—".into()),
                )),
                Cell::from(
                    s.query
                        .as_deref()
                        .map(single_line)
                        .unwrap_or_else(|| "(idle)".into()),
                ),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(8),
        Constraint::Length(12),
        Constraint::Length(17),
        Constraint::Length(12),
        Constraint::Length(14),
        Constraint::Length(10),
        Constraint::Min(24),
    ];
    let table = Table::new(rows, widths)
        .header(head)
        .column_spacing(1)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED))
                .title(Span::styled(
                    " Sessions · live connections and current statements ",
                    Style::default().fg(ACCENT),
                )),
        )
        .row_highlight_style(
            Style::default()
                .bg(SELECTED_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");

    state.select(if sessions.items.is_empty() {
        None
    } else {
        Some(sessions.selected)
    });
    f.render_stateful_widget(table, area, state);

    if sessions.items.is_empty() {
        overlay_message(f, area, "No sessions returned. Press r to refresh.");
    }
}

pub(super) fn draw_views(
    f: &mut Frame,
    views: &ViewsState,
    store_path: &Path,
    state: &mut TableState,
    area: Rect,
) {
    let head = TuiRow::new(vec![
        Cell::from("Name"),
        Cell::from("Engine"),
        Cell::from("Sort"),
        Cell::from("Filters"),
        Cell::from("Updated"),
    ])
    .style(
        Style::default()
            .fg(Color::Gray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<TuiRow> = views
        .items
        .iter()
        .map(|v| {
            TuiRow::new(vec![
                Cell::from(v.name.clone()),
                Cell::from(
                    v.engine
                        .map(|e| e.label().to_string())
                        .unwrap_or_else(|| "any".into()),
                ),
                Cell::from(v.sort.summary()),
                Cell::from(truncate(&v.filters.summary(), 90)),
                Cell::from(short_time(&parse_time(&v.updated_at))),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(24),
        Constraint::Length(11),
        Constraint::Length(18),
        Constraint::Min(30),
        Constraint::Length(18),
    ];
    let table = Table::new(rows, widths)
        .header(head)
        .column_spacing(1)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED))
                .title(Span::styled(
                    format!(
                        " Saved views · {} · {} ",
                        views.items.len(),
                        store_path.display()
                    ),
                    Style::default().fg(ACCENT),
                )),
        )
        .row_highlight_style(
            Style::default()
                .bg(SELECTED_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");

    state.select(if views.items.is_empty() {
        None
    } else {
        Some(views.selected)
    });
    f.render_stateful_widget(table, area, state);

    if views.items.is_empty() {
        overlay_message(
            f,
            area,
            "No saved views yet. Set filters, then press Ctrl+S (or n here) to save one. Press i to import JSON.",
        );
    }
}

