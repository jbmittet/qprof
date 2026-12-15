use crate::app::{App, DetailKind, FILTER_FIELDS, FilterForm, PathAction, Popup};
use crate::palette;
use crate::tab::Tab;
use crate::ui_history;
use chrono::{DateTime, Local, Utc};
use qprof_core::fmt::{fmt_compact, fmt_compact_opt, fmt_ms, fmt_rate};
use qprof_core::model::{
    ColumnLabels, QueryRow, SortColumn, scroll_columns_for, sticky_columns_for,
};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Cell, Clear, HighlightSpacing, List, ListItem, ListState, Paragraph,
    Row as TuiRow, Scrollbar, ScrollbarOrientation, ScrollbarState, Table, TableState, Wrap,
};

pub(crate) const ACCENT: Color = Color::Cyan;
pub(crate) const MUTED: Color = Color::DarkGray;
pub(crate) const ERROR: Color = Color::Red;
pub(crate) const OK: Color = Color::Green;
pub(crate) const SELECTED_BG: Color = Color::Rgb(30, 60, 90);
/// Blank cells between columns. The middle cell is painted with a divider.
const COLUMN_SPACING: u16 = 3;
const HIGHLIGHT_SYMBOL: &str = "▸ ";
const SORT_POPUP_TITLE: &str =
    " Sort by — Enter apply · d asc/desc · +/- or 0-9 weight · W save · Esc ";
const SORT_POPUP_HINTS: &str =
    "Sort: ↑↓ · +/-/0-9 weight · Space pin · h hide · H all · L labels · W save · Esc";

/// Presentation-only state that persists between frames: the scroll offsets
/// ratatui keeps for each table. Owned by the event loop, not by `App`.
#[derive(Debug, Default)]
pub struct ViewState {
    q_table: TableState,
    s_table: TableState,
    v_table: TableState,
    h_table: TableState,
}

/// Values the renderer had to fit to the actual screen. `App::apply_clamped`
/// adopts them so the next key press starts from what is visible (e.g. the
/// first `↑` after over-scrolling a detail moves immediately).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Clamped {
    /// First scrollable Queries column actually shown.
    pub q_col_offset: Option<usize>,
    /// Scroll offset of the open detail popup.
    pub detail_scroll: Option<u16>,
}

/// Draw one frame. Reads `app` only; layout feedback is returned.
pub fn draw(f: &mut Frame, app: &App, view: &mut ViewState) -> Clamped {
    let mut clamped = Clamped::default();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(f.area());

    draw_header(f, app, chunks[0]);
    let mut cols_overflow = false;
    match app.tab {
        Tab::Queries => {
            let (offset, overflow) = draw_queries(f, app, &mut view.q_table, chunks[1]);
            clamped.q_col_offset = Some(offset);
            cols_overflow = overflow;
        }
        Tab::Sessions => draw_sessions(f, app, &mut view.s_table, chunks[1]),
        Tab::Views => draw_views(f, app, &mut view.v_table, chunks[1]),
        Tab::History => ui_history::draw_history_tab(f, app, &mut view.h_table, chunks[1]),
    }
    draw_footer(f, app, chunks[2], cols_overflow);

    if let Some(popup) = &app.modal.active {
        clamped.detail_scroll = draw_popup(f, app, popup);
    }
    clamped
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let engine_color = match app.profile.engine {
        Some(qprof_core::model::Engine::MySql) => Color::Yellow,
        Some(qprof_core::model::Engine::Postgres) => Color::Blue,
        None => Color::Magenta,
    };
    let mut tabs = Vec::new();
    for (i, (tab, label)) in [
        (Tab::Queries, "Queries"),
        (Tab::Sessions, "Sessions"),
        (Tab::Views, "Saved views"),
        (Tab::History, "History"),
    ]
    .into_iter()
    .enumerate()
    {
        let active = app.tab == tab;
        let style = if active {
            Style::default()
                .bg(ACCENT)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(MUTED)
        };
        if i > 0 {
            tabs.push(Span::raw(" "));
        }
        tabs.push(Span::styled(format!(" {} {} ", i + 1, label), style));
    }

    let auto = if app.refresh.enabled {
        format!("auto {}s", app.refresh.interval_secs)
    } else {
        format!("auto off ({}s)", app.refresh.interval_secs)
    };
    let count = match app.tab {
        Tab::Queries => {
            let rates = match app.queries.rate_window {
                Some(window) => format!("rates over last {:.1} s", window.as_secs_f64()),
                None => "rates after next refresh".to_string(),
            };
            format!(
                "{} / {} rows · {rates}",
                app.queries.visible.len(),
                app.queries.all.len()
            )
        }
        Tab::Sessions => format!("{} sessions", app.sessions.items.len()),
        Tab::Views => format!("{} views", app.views.items.len()),
        Tab::History => {
            let watched = app.history.items.iter().filter(|i| i.watched).count();
            format!("{} tracked ({watched} ★)", app.history.items.len())
        }
    };
    let filter_summary = if app.queries.filter.is_empty() {
        "none".to_string()
    } else {
        app.queries.filter.summary()
    };
    let mut title_spans = vec![
        Span::styled(
            "qprof",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" — query performance", Style::default().fg(MUTED)),
        Span::raw("   "),
        Span::styled(
            format!(" {} ", app.profile.label()),
            Style::default()
                .fg(Color::Black)
                .bg(engine_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(app.connection.clone(), Style::default().fg(Color::Gray)),
    ];
    if app.refresh.stale_since.is_some() {
        title_spans.push(Span::raw("  "));
        title_spans.push(Span::styled(
            " STALE (refresh failed) ",
            Style::default()
                .fg(Color::White)
                .bg(ERROR)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let text = vec![
        Line::from(title_spans),
        Line::from(tabs),
        Line::from(vec![
            Span::styled("Filters: ", Style::default().fg(MUTED)),
            Span::raw(truncate(
                &filter_summary,
                area.width.saturating_sub(50) as usize,
            )),
            Span::styled("   Sort: ", Style::default().fg(MUTED)),
            Span::styled(
                app.queries.sort.summary(),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("   "),
            Span::styled(count, Style::default().fg(MUTED)),
            Span::raw("   "),
            Span::styled(
                auto,
                Style::default().fg(if app.refresh.enabled { OK } else { MUTED }),
            ),
        ]),
    ];
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(MUTED))
        .title(Span::styled(
            " performance explorer ",
            Style::default().fg(ACCENT),
        ));
    f.render_widget(Paragraph::new(text).block(block), area);
}

/// Presentation for one Queries table column. The column identity stays
/// `SortColumn`; widths and cell formatters live here because they are ratatui
/// concerns. The order of `TABLE_COLUMNS` must match `model::COLUMN_ORDER`.
struct ColumnSpec {
    column: SortColumn,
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

const fn spec_for(column: SortColumn) -> ColumnSpec {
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
    Cell::from(right(fmt_compact_opt(r.blocks_touched))).style(na_style(r.blocks_touched.is_none()))
}

fn cache_hit_cell(r: &QueryRow) -> Cell<'static> {
    let text = r
        .cache_hit_pct
        .map(|pct| format!("{pct:.1}%"))
        .unwrap_or_else(|| "—".to_string());
    Cell::from(right(text)).style(na_style(r.cache_hit_pct.is_none()))
}

fn last_seen_cell(r: &QueryRow) -> Cell<'static> {
    Cell::from(right(fmt_last_seen(r.last_seen))).style(na_style(r.last_seen.is_none()))
}

fn fmt_last_seen(dt: Option<DateTime<Utc>>) -> String {
    dt.map(|d| d.with_timezone(&Local).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".to_string())
}

/// Borders (2 cells) plus the `▸ ` row-selection symbol.
const TABLE_CHROME: u16 = 4;

/// Width available to the sliding columns after Query and the sticky ones.
fn scroll_budget(inner: u16, sticky: &[SortColumn], labels: ColumnLabels, sort: SortColumn) -> u16 {
    let sticky_width: u16 = sticky.iter().map(|c| column_width(*c, labels, sort)).sum();
    inner
        .saturating_sub(column_width(SortColumn::Query, labels, sort))
        .saturating_sub(sticky_width)
        .saturating_sub(sticky.len() as u16 * COLUMN_SPACING)
}

/// Smallest window start whose suffix still fits, so `→` stops at the end.
fn max_scroll_offset(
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
fn draw_queries(f: &mut Frame, app: &App, state: &mut TableState, area: Rect) -> (usize, bool) {
    let sort = app.queries.sort;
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

    let hidden = app.queries.columns.hidden.clone();
    // `d` selects the column and its direction immediately, so the pinned area
    // follows the active sort column.
    let sticky = sticky_columns_for(
        app.profile.metrics,
        sort.column,
        &app.queries.columns.sticky,
        &app.queries.columns.weights,
    );
    let scroll = scroll_columns_for(
        app.profile.metrics,
        sort.column,
        &sticky,
        &hidden,
        &app.queries.columns.weights,
    );
    let labels = app.queries.columns.labels;
    let inner = area.width.saturating_sub(TABLE_CHROME);
    let query_width = stable_query_width(inner, &sticky, &scroll, labels, sort.column);
    let (start, end) = visible_scroll_window(
        &scroll,
        app.queries.columns.offset,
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

    let rows: Vec<TuiRow> = app
        .queries
        .visible
        .iter()
        .map(|r| {
            let watched = app.is_row_watched(r);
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
        app.queries.visible.len(),
        if app.queries.visible.len() == 1 { "" } else { "es" },
        app.queries.all.len(),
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
    if app.queries.truncated {
        title_spans.push(Span::styled(
            format!("· ⚠ capped at {} (--max-rows) ", app.config.max_rows),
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

    state.select(if app.queries.visible.is_empty() {
        None
    } else {
        Some(app.queries.selected)
    });
    f.render_stateful_widget(table, area, state);

    // The table has no vertical borders of its own, so paint a divider into
    // the middle of each inter-column gap. Doing it after the render keeps the
    // dividers aligned with the current sliding window.
    let table_inner = area.inner(Margin::new(1, 1));
    // Header row plus the blank margin row that holds the horizontal rule.
    let body_height = table_inner.height.saturating_sub(2);
    let visible_rows = app
        .queries
        .visible
        .len()
        .saturating_sub(state.offset())
        .min(body_height as usize) as u16;
    draw_column_separators(f, area, &col_widths, visible_rows);

    if app.queries.visible.is_empty() {
        let msg = if app.queries.all.is_empty() {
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

fn draw_sessions(f: &mut Frame, app: &App, state: &mut TableState, area: Rect) {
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

    let rows: Vec<TuiRow> = app
        .sessions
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

    state.select(if app.sessions.items.is_empty() {
        None
    } else {
        Some(app.sessions.selected)
    });
    f.render_stateful_widget(table, area, state);

    if app.sessions.items.is_empty() {
        overlay_message(f, area, "No sessions returned. Press r to refresh.");
    }
}

fn draw_views(f: &mut Frame, app: &App, state: &mut TableState, area: Rect) {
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

    let rows: Vec<TuiRow> = app
        .views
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
                        app.views.items.len(),
                        app.store.path().display()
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

    state.select(if app.views.items.is_empty() {
        None
    } else {
        Some(app.views.selected)
    });
    f.render_stateful_widget(table, area, state);

    if app.views.items.is_empty() {
        overlay_message(
            f,
            area,
            "No saved views yet. Set filters, then press Ctrl+S (or n here) to save one. Press i to import JSON.",
        );
    }
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect, cols_overflow: bool) {
    let status_style = if app.banner.is_error {
        Style::default().fg(ERROR).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(OK)
    };
    let status = if app.banner.text.is_empty() {
        "Ready — press ? for help".to_string()
    } else {
        app.banner.text.clone()
    };
    let refreshed = app
        .refresh
        .last_completed
        .map(|t| {
            format!(
                "  ·  refreshed {}",
                t.with_timezone(&Local).format("%H:%M:%S")
            )
        })
        .unwrap_or_default();
    let (keys, context) = footer_hints(app, cols_overflow);
    let lines = vec![
        Line::from(vec![
            Span::styled(status, status_style),
            Span::styled(refreshed, Style::default().fg(MUTED)),
        ]),
        Line::from(Span::styled(keys, Style::default().fg(MUTED))),
        Line::from(Span::styled(context, Style::default().fg(MUTED))),
    ];
    f.render_widget(Paragraph::new(lines), area);
}

/// The first line is global and identical on every normal screen. The second
/// line is context-specific, and follows the popup while one is open so the
/// footer never advertises a shortcut that does nothing.
fn footer_hints(app: &App, cols_overflow: bool) -> (&'static str, &'static str) {
    const GLOBAL: &str =
        "1-4/Tab · j/k · Enter · r refresh · A auto · I delay · W save · ? help · q quit";
    match &app.modal.active {
        None => {
            let context = match app.tab {
                Tab::Queries if cols_overflow => {
                    "Queries: s sort · ←→ cols · f filter · c clear · w watch · t timeline · Ctrl+S view · y SQL"
                }
                Tab::Queries => {
                    "Queries: s sort · f filter · c clear · w watch · t timeline · Ctrl+S view · y SQL"
                }
                Tab::Sessions => "Sessions: Enter full statement · y copy statement",
                Tab::Views => "Views: Enter apply · n save · d delete · e/E export · i import",
                Tab::History => {
                    "History: Enter timeline · w watch · x check plan · d delete · y copy SQL"
                }
            };
            (GLOBAL, context)
        }
        Some(Popup::Help { .. }) => (
            "Help: ↑↓/PgUp/PgDn scroll · A auto · W save · Esc/Enter close",
            "",
        ),
        Some(Popup::Sort { .. }) => (SORT_POPUP_HINTS, ""),
        Some(Popup::Filter(_)) => (
            "Filters: Tab/↑↓ field · Space toggle · Enter apply · Esc cancel",
            "",
        ),
        Some(Popup::SaveView { .. }) => ("Type a view name · Enter save · Esc cancel", ""),
        Some(Popup::Confirm(action)) => (action.footer_hint(), ""),
        Some(Popup::RefreshInterval { .. }) => (
            "Interval: type seconds · Enter apply · W apply & save · Esc cancel",
            "",
        ),
        Some(Popup::Path { .. }) => ("Type a path · Enter confirm · Esc cancel", ""),
        Some(Popup::Detail { kind, .. }) => match kind {
            DetailKind::LivePlan => (
                "EXPLAIN: ↑↓/PgUp/PgDn scroll · A auto · W save · y copy · Esc back",
                "",
            ),
            DetailKind::HistoryPlan => (
                "Stored plan: ↑↓/PgUp/PgDn scroll · A auto · W save · y copy · Esc back",
                "",
            ),
            DetailKind::Query(_) => (
                "Detail: ↑↓/PgDn · x EXPLAIN · t timeline · w watch · y SQL · Y panel · Esc",
                "",
            ),
            DetailKind::Info => (
                "Detail: ↑↓/PgDn scroll · A auto · W save · y copy · Esc close",
                "",
            ),
        },
        Some(Popup::History(_)) => (
            "Timeline: ←→/m metric · [/] window · Tab plans/segments · Enter inspect · x plan · w watch · Esc",
            "",
        ),
        Some(Popup::Error { .. }) => ("Error: A auto · W save · y copy · Esc/Enter close", ""),
    }
}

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

/// Returns the clamped scroll offset when the popup is a detail.
fn draw_popup(f: &mut Frame, app: &App, popup: &Popup) -> Option<u16> {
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
                    let current = *col == app.queries.sort.column;
                    let shown_direction = if index == *selected {
                        direction.or_else(|| current.then_some(app.queries.sort.desc))
                    } else if direction.is_none() && current {
                        Some(app.queries.sort.desc)
                    } else {
                        None
                    };
                    let arrow = match shown_direction {
                        Some(true) => "▼",
                        Some(false) => "▲",
                        None => " ",
                    };
                    let label = format!("{arrow} {}", app.queries.columns.labels.label(*col));
                    let hidden = app.queries.columns.hidden.contains(col);
                    let mark = if hidden {
                        "✕"
                    } else if app.queries.columns.sticky.contains(col) {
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
                    let weight = app.queries.columns.weights.get(col).copied().unwrap_or(0);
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
            let state = if app.refresh.enabled { "on" } else { "off" };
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
            ui_history::draw_history_popup(f, app, state);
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

pub(crate) fn overlay_message(f: &mut Frame, area: Rect, msg: &str) {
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

pub(crate) fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

pub(crate) fn right(s: impl Into<String>) -> Line<'static> {
    Line::from(s.into()).alignment(Alignment::Right)
}

fn na_style(missing: bool) -> Style {
    if missing {
        Style::default().fg(MUTED)
    } else {
        Style::default()
    }
}

pub(crate) fn single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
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

fn short_time(dt: &Option<DateTime<Local>>) -> String {
    match dt {
        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
        None => "—".to_string(),
    }
}

fn parse_time(s: &str) -> Option<DateTime<Local>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Local))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::StartupSettings;
    use crate::config;
    use crate::store::Store;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use qprof_core::model::{
        COLUMN_ORDER, ColumnLabels, ColumnWeights, Engine, Metrics, SortColumn, SortSpec,
        SourceProfile, hideable_columns,
    };
    use qprof_db::demo::DemoSource;
    use qprof_db::worker::DbHandle;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn wheel(kind: MouseEventKind) -> MouseEvent {
        MouseEvent {
            kind,
            column: 10,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    /// Select a column in the open sort popup by identity. The popup is ordered
    /// by weights, so counting `Down` presses would couple tests to the order.
    fn highlight_sort_column(app: &mut App, column: SortColumn) {
        let Some(Popup::Sort {
            selected,
            direction,
            columns,
            ..
        }) = &mut app.modal.active
        else {
            panic!("sort popup is not open");
        };
        *selected = columns
            .iter()
            .position(|candidate| *candidate == column)
            .unwrap_or_else(|| panic!("{} is not in the sort popup", column.label()));
        *direction = None;
    }

    /// X position of a column header, used to detect width jumps.
    fn header_x(screen: &str, label: &str) -> usize {
        screen
            .lines()
            .find(|line| {
                line.contains("Query") && line.contains(label) && !line.contains("Queries ·")
            })
            .unwrap_or_else(|| panic!("header line containing {label} not found"))
            .find(label)
            .expect("label position")
    }

    struct Fixture {
        app: App,
        view: ViewState,
        store_path: PathBuf,
        config_path: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.store_path.display()));
            }
            let _ = std::fs::remove_file(&self.config_path);
        }
    }

    fn fixture() -> Fixture {
        fixture_engine(SourceProfile::DEMO)
    }

    fn fixture_engine(profile: SourceProfile) -> Fixture {
        fixture_startup(
            profile,
            StartupSettings {
                auto_refresh: false,
                ..Default::default()
            },
        )
    }

    fn fixture_startup(profile: SourceProfile, startup: StartupSettings) -> Fixture {
        fixture_with(
            DbHandle::inline(Box::new(DemoSource::new())),
            profile,
            startup,
        )
    }

    fn fixture_with(db: DbHandle, profile: SourceProfile, startup: StartupSettings) -> Fixture {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let store_path = std::env::temp_dir().join(format!(
            "qprof_ui_test_{}_{}_{}.sqlite3",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            seq
        ));
        let config_path = store_path.with_extension("toml");
        let store = Store::open(&store_path).unwrap();
        let mut startup = startup;
        startup.config_path = config_path.clone();
        let app = App::new(
            db,
            store,
            profile,
            "synthetic demo dataset".into(),
            startup,
        );
        Fixture {
            app,
            view: ViewState::default(),
            store_path,
            config_path,
        }
    }

    fn render(fx: &mut Fixture, width: u16, height: u16) -> String {
        let buffer = render_buffer(fx, width, height);
        screen_of(&buffer, width)
    }

    fn render_buffer(fx: &mut Fixture, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut clamped = Clamped::default();
        terminal
            .draw(|f| clamped = draw(f, &fx.app, &mut fx.view))
            .unwrap();
        fx.app.apply_clamped(clamped);
        terminal.backend().buffer().clone()
    }

    fn screen_of(buffer: &ratatui::buffer::Buffer, width: u16) -> String {
        buffer
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Whether a Queries table header row contains `label` (the status line may
    /// also mention a column name, so search only the header row).
    fn header_has(screen: &str, label: &str) -> bool {
        screen.lines().any(|line| {
            line.contains("Query") && line.contains(label) && !line.contains("Queries ·")
        })
    }

    #[test]
    fn renders_query_table_and_tabs() {
        let mut fx = fixture();
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("qprof"));
        assert!(screen.contains("Queries"));
        assert!(screen.contains("Sessions"));
        assert!(screen.contains("Saved views"));
        assert!(screen.contains("Rows examined"));
        assert!(screen.contains("Calls/s"));
        assert!(screen.contains("Time/s"));
        // The first snapshot has no rates yet; the header says when they come.
        assert!(screen.contains("rates after next refresh"));
        // Table column shows the summary ("orders +1"), which stays inside the
        // column width even though the Query cell is clipped by the sliding
        // window.
        assert!(screen.contains("orders"));
        assert!(screen.contains("21 / 21 rows"));
        let schema_header = screen.find("Schema").expect("schema column header");
        let table_header = screen.find("Table").expect("table column header");
        assert!(
            schema_header < table_header,
            "Schema must be displayed before Table"
        );
    }

    #[test]
    fn sort_popup_changes_ordering() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Sort by"));
        assert!(screen.contains("Rows examined"));
        fx.app.handle_key(key(KeyCode::Down)); // Total time -> Calls (sticky)
        fx.app.handle_key(key(KeyCode::Down)); // Calls -> Mean time
        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.queries.sort.column, SortColumn::MeanTime);
        assert!(fx.app.queries.sort.desc);
        assert!(fx.app.modal.active.is_none());
    }

    #[test]
    fn sort_popup_orders_sort_key_then_sticky_then_rest() {
        fn popup_columns(app: &App) -> (Vec<SortColumn>, usize) {
            match &app.modal.active {
                Some(Popup::Sort {
                    columns, selected, ..
                }) => (columns.clone(), *selected),
                _ => panic!("sort popup closed"),
            }
        }

        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        let (columns, selected) = popup_columns(&fx.app);
        // Default sort TotalTime leads; the other pinned column follows.
        assert_eq!(selected, 0);
        assert_eq!(
            &columns[..3],
            &[
                SortColumn::TotalTime,
                SortColumn::Calls,
                SortColumn::MeanTime
            ]
        );
        assert_eq!(columns.last(), Some(&SortColumn::Query));

        // Pinning a column moves it into the sticky group immediately.
        highlight_sort_column(&mut fx.app, SortColumn::Schema);
        fx.app.handle_key(key(KeyCode::Char(' ')));
        let (columns, selected) = popup_columns(&fx.app);
        assert_eq!(
            &columns[..3],
            &[SortColumn::TotalTime, SortColumn::Calls, SortColumn::Schema]
        );
        assert_eq!(columns[selected], SortColumn::Schema);

        // Changing the sort key moves it to the front; the old key returns to
        // the sticky group in COLUMN_ORDER order.
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Char('d')));
        let (columns, selected) = popup_columns(&fx.app);
        assert_eq!(columns[0], SortColumn::MeanTime);
        assert_eq!(
            &columns[1..4],
            &[SortColumn::Calls, SortColumn::TotalTime, SortColumn::Schema]
        );
        assert_eq!(columns[selected], SortColumn::MeanTime);
    }

    #[test]
    fn sort_popup_d_previews_and_enter_keeps_the_direction() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                sort: SortSpec {
                    column: SortColumn::MeanTime,
                    desc: true,
                },
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('s')));
        fx.app.handle_key(key(KeyCode::Char('d')));
        assert!(
            !fx.app.queries.sort.desc,
            "d must reorder the table immediately as a preview"
        );
        assert!(
            fx.app
                .queries
                .visible
                .windows(2)
                .all(|pair| pair[0].mean_time_ms <= pair[1].mean_time_ms),
            "the preview should sort the rows ascending"
        );
        assert!(matches!(
            fx.app.modal.active,
            Some(Popup::Sort {
                direction: Some(false),
                ..
            })
        ));

        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.queries.sort.column, SortColumn::MeanTime);
        assert!(
            !fx.app.queries.sort.desc,
            "Enter must not toggle the direction again"
        );
        assert!(fx.app.modal.active.is_none());
    }

    #[test]
    fn sort_popup_esc_reverts_the_live_preview() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                sort: SortSpec {
                    column: SortColumn::MeanTime,
                    desc: true,
                },
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('s')));
        fx.app.handle_key(key(KeyCode::Char('d')));
        assert!(!fx.app.queries.sort.desc);

        fx.app.handle_key(key(KeyCode::Esc));
        assert!(
            fx.app.queries.sort.desc,
            "Esc should restore the original direction"
        );
        assert!(fx.app.modal.active.is_none());
        assert!(
            fx.app
                .queries
                .visible
                .windows(2)
                .all(|pair| pair[0].mean_time_ms >= pair[1].mean_time_ms),
            "the original ordering should be restored"
        );
    }

    #[test]
    fn l_toggles_compact_and_full_column_labels_and_w_saves() {
        let mut fx = fixture();

        let full = render(&mut fx, 95, 30);
        assert!(full.contains("Rows examined"));
        assert!(full.contains("cols 1-2/13 ▶"));

        fx.app.handle_key(key(KeyCode::Char('L')));
        assert_eq!(fx.app.queries.columns.labels, ColumnLabels::Compact);
        assert!(fx.app.banner.text.contains("Column labels: compact"));

        let compact = render(&mut fx, 95, 30);
        assert!(compact.contains("Schema/DB"));
        assert!(compact.contains("Rows exam"));
        assert!(!compact.contains("Rows examined"));
        // Compact names are narrower, so one more column fits.
        assert!(compact.contains("cols 1-3/13 ▶"));

        fx.app.handle_key(key(KeyCode::Char('W')));
        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert_eq!(saved.column_labels, ColumnLabels::Compact);

        // The toggle also works while the sort popup is open.
        fx.app.handle_key(key(KeyCode::Char('s')));
        fx.app.handle_key(key(KeyCode::Char('L')));
        assert_eq!(fx.app.queries.columns.labels, ColumnLabels::Full);
        assert!(fx.app.banner.text.contains("Column labels: full"));
    }

    #[test]
    fn sort_popup_w_saves_the_pending_direction_to_toml() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                sort: SortSpec {
                    column: SortColumn::MeanTime,
                    desc: true,
                },
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('s')));
        fx.app.handle_key(key(KeyCode::Char('d')));
        fx.app.handle_key(key(KeyCode::Char('W')));

        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert_eq!(saved.sort.column, SortColumn::MeanTime);
        assert!(!saved.sort.desc, "pending direction must be saved to TOML");
    }

    #[test]
    fn sort_popup_w_does_not_flip_the_current_direction_without_d() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                sort: SortSpec {
                    column: SortColumn::MeanTime,
                    desc: true,
                },
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('s')));
        fx.app.handle_key(key(KeyCode::Char('W')));

        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert!(saved.sort.desc, "W must save the current direction");
    }

    #[test]
    fn filter_save_apply_and_delete_view() {
        let mut fx = fixture();
        // Filter on query text.
        fx.app.handle_key(key(KeyCode::Char('f')));
        type_text(&mut fx.app, "orders");
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Filters"));
        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.queries.filter.query_contains, "orders");
        assert!(!fx.app.queries.visible.is_empty());
        assert!(fx.app.queries.visible.iter().all(|r| r.query.contains("orders")));

        // Save it under a name.
        fx.app.handle_key(ctrl('s'));
        type_text(&mut fx.app, "order drilldown");
        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.views.items.len(), 1);
        assert_eq!(fx.app.views.items[0].name, "order drilldown");
        assert!(fx.app.banner.text.contains("Saved view"));

        // The saved view is listed, then applied from the Saved views tab.
        fx.app.handle_key(key(KeyCode::Char('3')));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("order drilldown"));
        assert!(screen.contains("order drilldown") && screen.contains("query ~"));
        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.tab, Tab::Queries);
        assert_eq!(fx.app.queries.filter.query_contains, "orders");

        // Delete it.
        fx.app.handle_key(key(KeyCode::Char('3')));
        fx.app.handle_key(key(KeyCode::Char('d')));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Delete the saved view"));
        fx.app.handle_key(key(KeyCode::Char('y')));
        assert!(fx.app.views.items.is_empty());
    }

    #[test]
    fn help_and_detail_popups_render() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('?')));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Help"));
        assert!(screen.contains("save the current filters"));
        fx.app.handle_key(key(KeyCode::Esc));

        fx.app.handle_key(key(KeyCode::Enter));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Query detail"));
        assert!(screen.contains("Digest:"));
        assert!(screen.contains("Rows examined (MySQL):"));
        match &fx.app.modal.active {
            Some(Popup::Detail { doc, .. }) => {
                let lines = &doc.plain_lines();
                assert!(lines.iter().any(|l| l.contains("Schema objects:")));
                assert!(
                    lines
                        .iter()
                        .any(|l| l.contains("Table schema and indexes:"))
                );
                assert!(lines.iter().any(|l| l.contains("customer_id")));
                assert!(lines.iter().any(|l| l.contains("PRIMARY")));
            }
            _ => panic!("expected query detail popup"),
        }
        // Scroll to the end and make sure the metadata section is reachable.
        fx.app.handle_key(key(KeyCode::End));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("uq_customers_email"));
        fx.app.handle_key(key(KeyCode::Esc));
    }

    #[test]
    fn explain_query_can_be_positioned_first() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: false,
                explain_query_position: crate::config::ExplainQueryPosition::First,
                ..Default::default()
            },
        );
        fx.app.handle_key(key(KeyCode::Enter));
        fx.app.handle_key(key(KeyCode::Char('x')));
        match &fx.app.modal.active {
            Some(Popup::Detail { doc, .. }) => {
                let lines = &doc.plain_lines();
                let query_at = lines
                    .iter()
                    .position(|line| line.starts_with("Query text (normalized)"))
                    .expect("query section");
                let breakdown_at = lines
                    .iter()
                    .position(|line| line.starts_with("Estimated cost breakdown"))
                    .expect("breakdown");
                let plan_at = lines
                    .iter()
                    .position(|line| line == "Execution plan:")
                    .expect("execution plan");
                assert!(query_at < breakdown_at);
                assert!(query_at < plan_at);
            }
            _ => panic!("expected EXPLAIN popup"),
        }
    }

    #[test]
    fn diagnosis_and_explain_popup_work() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Enter));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Diagnosis"));
        assert!(screen.contains("Press x to run EXPLAIN"));
        match &fx.app.modal.active {
            Some(Popup::Detail { doc, .. }) => {
                let lines = &doc.plain_lines();
                assert!(lines.iter().any(|l| l.contains("Diagnosis")));
                assert!(lines.iter().any(|l| l.contains("x to run EXPLAIN")));
            }
            _ => panic!("expected query detail"),
        }

        fx.app.handle_key(key(KeyCode::Char('x')));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("EXPLAIN"));
        assert!(screen.contains("Execution plan"));
        assert!(screen.contains("Estimated cost breakdown"));
        assert!(screen.contains("NOT measured time"));
        assert!(
            screen.contains("Seq Scan") || screen.contains("Index Scan"),
            "demo plan should contain a scan node"
        );
        assert!(screen.contains("not executed"));
        assert!(
            screen.contains("% est. cost"),
            "plan lines should carry estimated-cost annotations"
        );
        match &fx.app.modal.active {
            Some(Popup::Detail { doc, .. }) => {
                let lines = &doc.plain_lines();
                // The colors as the renderer draws them.
                let styled = &crate::palette::styled_lines(&doc.lines);
                assert!(
                    lines
                        .iter()
                        .any(|line| line.contains("Estimated cost breakdown"))
                );
                assert!(lines.iter().any(|line| line.contains("Top contributors")));
                assert!(lines.iter().any(|line| line.contains("Execution plan:")),);
                let plan_at = lines
                    .iter()
                    .position(|line| line == "Execution plan:")
                    .unwrap();
                let query_at = lines
                    .iter()
                    .position(|line| line.starts_with("Query text (normalized)"))
                    .expect("query attribution section");
                assert!(
                    plan_at < query_at,
                    "default query position is below the plan"
                );
                assert!(lines.iter().any(|line| line.contains("Step colors")));
                assert!(lines.iter().any(|line| line.contains("shop.orders")));
                assert_eq!(styled.len(), lines.len());
                let styled_text = styled
                    .iter()
                    .map(|line| {
                        line.spans
                            .iter()
                            .map(|span| span.content.as_ref())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                assert_eq!(styled_text, lines.join("\n"));
                assert!(
                    styled
                        .iter()
                        .any(|line| line.spans.iter().any(|span| span.style.bg.is_some())),
                    "query table/clause spans should have a step color"
                );
                let legend_at = styled
                    .iter()
                    .position(|line| {
                        line.spans
                            .iter()
                            .any(|span| span.content.contains("Step colors"))
                    })
                    .expect("step legend line");
                assert!(
                    styled[legend_at + 1]
                        .spans
                        .iter()
                        .any(|span| span.content.contains('▌') && span.style.bg.is_some()),
                    "legend step swatches must be colored"
                );
                assert!(
                    styled.iter().any(|line| {
                        line.spans
                            .iter()
                            .any(|span| span.content.contains("▌") && span.style.bg.is_some())
                            && line
                                .spans
                                .iter()
                                .any(|span| span.content.contains("est. cost"))
                    }),
                    "plan lines should carry colored step markers"
                );
                let query_at = styled
                    .iter()
                    .position(|line| {
                        line.spans
                            .iter()
                            .any(|span| span.content.contains("Query text (normalized)"))
                    })
                    .expect("query attribution header");
                let entry = styled[query_at..]
                    .iter()
                    .find(|line| {
                        line.spans
                            .iter()
                            .any(|span| span.content.trim_start().starts_with('~'))
                    })
                    .expect("attribution entry line");
                let percent = entry
                    .spans
                    .iter()
                    .find(|span| span.content.trim_start().starts_with('~'))
                    .expect("entry percent");
                assert!(
                    percent.style.bg.is_none(),
                    "entry percentages must not use cost-band colors"
                );
                assert!(
                    entry
                        .spans
                        .iter()
                        .any(|span| span.content.starts_with('[') && span.style.bg.is_some()),
                    "entry step tags must carry their step color"
                );
            }
            _ => panic!("expected EXPLAIN popup"),
        }

        // Esc from the plan goes back to the query detail.
        fx.app.handle_key(key(KeyCode::Esc));
        assert!(!fx.app.is_plan_popup());
        match &fx.app.modal.active {
            Some(Popup::Detail {
                kind: DetailKind::Query(_),
                ..
            }) => {}
            _ => panic!("Esc from EXPLAIN should return to the query detail"),
        }

        // Esc from the detail closes it.
        fx.app.handle_key(key(KeyCode::Esc));
        assert!(fx.app.modal.active.is_none());

        // EXPLAIN is deliberately scoped to an open query detail: x must do
        // nothing on the query list.
        fx.app.handle_key(key(KeyCode::Char('x')));
        assert!(
            fx.app.modal.active.is_none(),
            "x on the query list must not open an EXPLAIN popup"
        );
    }

    #[test]
    fn mouse_wheel_scrolls_detail_and_help() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Enter));
        let scroll_before = match &fx.app.modal.active {
            Some(Popup::Detail { scroll, .. }) => *scroll,
            _ => panic!("expected query detail"),
        };
        assert!(fx.app.handle_mouse(wheel(MouseEventKind::ScrollDown)));
        let screen = render(&mut fx, 140, 40);
        let scroll_after = match &fx.app.modal.active {
            Some(Popup::Detail { scroll, .. }) => *scroll,
            _ => panic!("expected query detail"),
        };
        assert!(
            scroll_after > scroll_before,
            "wheel down should advance the detail ({scroll_before} -> {scroll_after})"
        );
        assert!(!screen.is_empty());

        // Motion events must not force a redraw (crossterm is configured for
        // button/wheel tracking only, but keep the handler defensive).
        assert!(!fx.app.handle_mouse(wheel(MouseEventKind::Moved)));

        assert!(fx.app.handle_mouse(wheel(MouseEventKind::ScrollUp)));
        render(&mut fx, 140, 40);
        match &fx.app.modal.active {
            Some(Popup::Detail { scroll, .. }) => assert_eq!(*scroll, 0),
            _ => panic!("expected query detail"),
        }

        fx.app.handle_key(key(KeyCode::Esc));
        fx.app.handle_key(key(KeyCode::Char('?')));
        assert!(fx.app.handle_mouse(wheel(MouseEventKind::ScrollDown)));
        render(&mut fx, 140, 40);
        match &fx.app.modal.active {
            Some(Popup::Help { scroll }) => assert!(*scroll > 0),
            _ => panic!("expected help popup"),
        }
        assert!(!fx.app.handle_mouse(wheel(MouseEventKind::Moved)));
    }

    #[test]
    fn copy_payload_tracks_the_active_context() {
        let mut fx = fixture();

        let (text, label) = fx.app.copy_payload_for_test().unwrap();
        assert_eq!(label, "query");
        assert!(text.contains("SELECT"));

        fx.app.handle_key(key(KeyCode::Char('2')));
        let (text, label) = fx.app.copy_payload_for_test().unwrap();
        assert_eq!(label, "session statement");
        assert!(!text.trim().is_empty());

        fx.app.handle_key(key(KeyCode::Char('3')));
        assert!(fx.app.copy_payload_for_test().is_none());
        fx.app.handle_key(key(KeyCode::Char('y')));
        assert!(fx.app.banner.text.contains("No query text to copy"));

        fx.app.handle_key(key(KeyCode::Char('1')));
        fx.app.handle_key(key(KeyCode::Enter));
        let (text, label) = fx.app.copy_payload_for_test().unwrap();
        assert_eq!(label, "query");
        assert!(text.contains("SELECT"));

        let (full, full_label) = fx.app.copy_full_payload_for_test().unwrap();
        assert_eq!(full_label, "detail text");
        assert!(full.contains("Digest:"));
        assert!(full.contains("Query:"));
        assert!(full.len() > text.len());

        fx.app.handle_key(key(KeyCode::Char('x')));
        let (text, label) = fx.app.copy_payload_for_test().unwrap();
        assert_eq!(label, "plan text");
        assert!(text.contains("Execution plan:"));

        fx.app.handle_key(key(KeyCode::Esc));
        fx.app.handle_key(key(KeyCode::Esc));
        fx.app.handle_key(key(KeyCode::Char('2')));
        fx.app.handle_key(key(KeyCode::Enter));
        let (text, label) = fx.app.copy_payload_for_test().unwrap();
        assert_eq!(label, "detail text");
        assert!(!text.trim().is_empty());
    }

    #[test]
    fn mouse_wheel_moves_the_list_selection() {
        let mut fx = fixture();
        assert_eq!(fx.app.queries.selected, 0);
        assert!(fx.app.handle_mouse(wheel(MouseEventKind::ScrollDown)));
        assert_eq!(fx.app.queries.selected, 3);
        assert!(fx.app.handle_mouse(wheel(MouseEventKind::ScrollUp)));
        assert_eq!(fx.app.queries.selected, 0);
        // At the top, scrolling up changes nothing and should not redraw.
        assert!(!fx.app.handle_mouse(wheel(MouseEventKind::ScrollUp)));

        fx.app.handle_key(key(KeyCode::Char('2')));
        assert!(fx.app.sessions.loaded);
        assert!(fx.app.handle_mouse(wheel(MouseEventKind::ScrollDown)));
        assert_eq!(fx.app.sessions.selected, 3);
        assert!(fx.app.handle_mouse(wheel(MouseEventKind::ScrollUp)));
        assert_eq!(fx.app.sessions.selected, 0);

        // Empty saved-views list: nothing to select.
        fx.app.handle_key(key(KeyCode::Char('3')));
        assert!(fx.app.views.items.is_empty());
        assert!(!fx.app.handle_mouse(wheel(MouseEventKind::ScrollDown)));
    }

    #[test]
    fn explain_back_and_cache_preserve_the_plan() {
        let mut fx = fixture();
        // The long query has a long plan, so plan scroll is testable.
        fx.app.handle_key(key(KeyCode::Down));
        fx.app.handle_key(key(KeyCode::Enter));
        fx.app.handle_key(key(KeyCode::Char('x')));
        assert!(fx.app.is_plan_popup());
        assert!(fx.app.has_cached_explain());
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Esc back"));
        let first_doc = match &fx.app.modal.active {
            Some(Popup::Detail { doc, .. }) => doc.clone(),
            _ => panic!("expected EXPLAIN popup"),
        };
        assert!(
            first_doc
                .lines
                .iter()
                .flatten()
                .any(|seg| seg.step.is_some()),
            "the plan carries step tags"
        );

        // Move inside the plan, leave it, and reopen it.
        fx.app.handle_key(key(KeyCode::Down));
        fx.app.handle_key(key(KeyCode::Down));
        render(&mut fx, 140, 40);
        let plan_scroll = match &fx.app.modal.active {
            Some(Popup::Detail { scroll, .. }) => *scroll,
            _ => panic!("expected EXPLAIN popup"),
        };
        assert!(plan_scroll > 0);

        fx.app.handle_key(key(KeyCode::Esc));
        assert!(!fx.app.is_plan_popup());
        assert!(fx.app.has_cached_explain());
        match &fx.app.modal.active {
            Some(Popup::Detail {
                doc,
                kind: DetailKind::Query(_),
                ..
            }) => assert!(doc.title.starts_with("Query detail")),
            _ => panic!("expected the query detail to be restored"),
        }

        fx.app.handle_key(key(KeyCode::Char('x')));
        assert!(fx.app.is_plan_popup());
        assert!(
            fx.app.banner.text.contains("restored from cache"),
            "the second x should reuse the cached plan, status was {:?}",
            fx.app.banner.text
        );
        match &fx.app.modal.active {
            Some(Popup::Detail { doc, scroll, .. }) => {
                assert_eq!(
                    doc, &first_doc,
                    "the plan content, including step tags, must be unchanged"
                );
                assert_eq!(*scroll, plan_scroll, "plan scroll must be preserved");
            }
            _ => panic!("expected cached EXPLAIN popup"),
        }

        // Closing the detail discards the cache.
        fx.app.handle_key(key(KeyCode::Esc)); // plan -> detail
        fx.app.handle_key(key(KeyCode::Esc)); // detail -> list
        assert!(fx.app.modal.active.is_none());
        assert!(!fx.app.has_cached_explain());
    }

    #[test]
    fn startup_settings_apply_tab_sort_and_refresh() {
        let fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                tab: Tab::Sessions,
                sort: SortSpec {
                    column: SortColumn::MeanTime,
                    desc: false,
                },
                auto_refresh: true,
                refresh_secs: 7,
                ..Default::default()
            },
        );
        assert_eq!(fx.app.tab, Tab::Sessions);
        assert!(fx.app.sessions.loaded);
        assert_eq!(fx.app.queries.sort.column, SortColumn::MeanTime);
        assert!(!fx.app.queries.sort.desc);
        assert!(fx.app.refresh.enabled);
        assert_eq!(fx.app.refresh.interval_secs, 7);
    }

    #[test]
    fn tui_can_save_and_reset_settings() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                tab: Tab::Sessions,
                sort: SortSpec {
                    column: SortColumn::MeanTime,
                    desc: false,
                },
                auto_refresh: false,
                refresh_secs: 5,
                max_rows: 123,
                explain_query_position: crate::config::ExplainQueryPosition::First,
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('W')));
        assert!(fx.app.banner.text.contains("Settings saved"));
        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert!(!saved.refresh_enabled);
        assert_eq!(saved.refresh_secs, 5);
        assert_eq!(saved.sort.column, SortColumn::MeanTime);
        assert!(!saved.sort.desc);
        assert_eq!(saved.max_rows, 123);
        assert_eq!(saved.store_path, fx.store_path);
        assert_eq!(saved.startup_tab, Tab::Sessions);
        assert_eq!(
            saved.explain_query_position,
            crate::config::ExplainQueryPosition::First
        );

        fx.app.handle_key(ctrl('w'));
        match &fx.app.modal.active {
            Some(Popup::Confirm(crate::app::ConfirmAction::ResetSettings { .. })) => {}
            _ => panic!("expected reset-settings confirmation"),
        }
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Reset settings?"));
        fx.app.handle_key(key(KeyCode::Char('y')));
        assert!(fx.app.banner.text.contains("reset to defaults"));
        assert!(fx.app.modal.active.is_none());

        let defaults = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert!(defaults.refresh_enabled);
        assert_eq!(defaults.refresh_secs, 10);
        assert_eq!(defaults.max_rows, 5000);
        assert_eq!(defaults.sort.column, SortColumn::TotalTime);
        assert_eq!(defaults.startup_tab, Tab::Queries);
        assert_eq!(
            defaults.explain_query_position,
            crate::config::ExplainQueryPosition::After
        );
        assert_eq!(defaults.store_path, config::xdg_store_path());
    }

    #[test]
    fn saving_after_several_changes_keeps_all_of_them() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: false,
                refresh_secs: 5,
                ..Default::default()
            },
        );

        // Change two settings in the running TUI: auto-refresh and sort.
        fx.app.handle_key(key(KeyCode::Char('A')));
        assert!(fx.app.refresh.enabled);
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.queries.sort.column, SortColumn::MeanTime);

        fx.app.handle_key(key(KeyCode::Char('W')));
        assert!(fx.app.banner.text.contains("Settings saved"));

        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert!(saved.refresh_enabled, "auto-refresh change was not saved");
        assert_eq!(saved.refresh_secs, 5);
        assert_eq!(
            saved.sort.column,
            SortColumn::MeanTime,
            "sort change was not saved"
        );
    }

    #[test]
    fn sort_popup_keeps_global_settings_shortcuts() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: false,
                refresh_secs: 5,
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);

        // A used to be swallowed by the sort popup, which made a later W save
        // only the sort change.
        fx.app.handle_key(key(KeyCode::Char('A')));
        assert!(fx.app.refresh.enabled);
        assert!(matches!(fx.app.modal.active, Some(Popup::Sort { .. })));

        // W applies the highlighted column and saves both settings at once.
        fx.app.handle_key(key(KeyCode::Char('W')));
        assert!(fx.app.modal.active.is_none());

        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert!(saved.refresh_enabled);
        assert_eq!(saved.sort.column, SortColumn::MeanTime);
    }

    #[test]
    fn settings_shortcuts_work_in_read_only_popups() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: false,
                refresh_secs: 5,
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Enter)); // query detail
        fx.app.handle_key(key(KeyCode::Char('A')));
        assert!(fx.app.refresh.enabled);
        assert!(matches!(fx.app.modal.active, Some(Popup::Detail { .. })));

        fx.app.handle_key(key(KeyCode::Char('W')));
        assert!(matches!(fx.app.modal.active, Some(Popup::Detail { .. })));
        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert!(saved.refresh_enabled);
        assert_eq!(saved.refresh_secs, 5);
    }

    #[test]
    fn refresh_interval_can_be_changed_and_saved() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: true,
                refresh_secs: 10,
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('I')));
        match &fx.app.modal.active {
            Some(Popup::RefreshInterval { value, error }) => {
                assert_eq!(value, "10");
                assert!(error.is_none());
            }
            _ => panic!("expected refresh interval popup"),
        }
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Refresh interval"));
        assert!(screen.contains("currently on"));

        fx.app.handle_key(ctrl('u'));
        type_text(&mut fx.app, "4");
        fx.app.handle_key(key(KeyCode::Enter));
        assert!(fx.app.modal.active.is_none());
        assert_eq!(fx.app.refresh.interval_secs, 4);
        assert!(fx.app.banner.text.contains("every 4s"));

        fx.app.handle_key(key(KeyCode::Char('W')));
        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert_eq!(saved.refresh_secs, 4);
        assert!(saved.refresh_enabled);
    }

    #[test]
    fn refresh_interval_rejects_zero_and_empty_values() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: false,
                refresh_secs: 9,
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('I')));
        fx.app.handle_key(ctrl('u'));
        type_text(&mut fx.app, "0");
        fx.app.handle_key(key(KeyCode::Enter));

        assert_eq!(fx.app.refresh.interval_secs, 9);
        match &fx.app.modal.active {
            Some(Popup::RefreshInterval {
                error: Some(error), ..
            }) => assert!(error.contains("at least 1")),
            _ => panic!("zero should keep the popup open with an error"),
        }
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("at least 1 second"));

        fx.app.handle_key(key(KeyCode::Backspace));
        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.refresh.interval_secs, 9);
        match &fx.app.modal.active {
            Some(Popup::RefreshInterval {
                error: Some(error), ..
            }) => assert!(error.contains("whole number")),
            _ => panic!("empty input should keep the popup open with an error"),
        }

        fx.app.handle_key(key(KeyCode::Esc));
        assert!(fx.app.modal.active.is_none());
        assert_eq!(fx.app.refresh.interval_secs, 9);
    }

    #[test]
    fn refresh_interval_w_applies_and_saves() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: true,
                refresh_secs: 10,
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('I')));
        fx.app.handle_key(ctrl('u'));
        type_text(&mut fx.app, "7");
        fx.app.handle_key(key(KeyCode::Char('W')));

        assert!(fx.app.modal.active.is_none());
        assert_eq!(fx.app.refresh.interval_secs, 7);
        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert_eq!(saved.refresh_secs, 7);
    }

    #[test]
    fn refresh_interval_does_not_enable_auto_refresh() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: false,
                refresh_secs: 5,
                ..Default::default()
            },
        );

        fx.app.handle_key(key(KeyCode::Char('I')));
        fx.app.handle_key(ctrl('u'));
        type_text(&mut fx.app, "3");
        fx.app.handle_key(key(KeyCode::Enter));

        assert!(!fx.app.refresh.enabled);
        assert_eq!(fx.app.refresh.interval_secs, 3);
        assert!(fx.app.banner.text.contains("press A"));
    }

    #[test]
    fn footer_global_shortcuts_are_the_same_on_every_tab() {
        let mut fx = fixture();
        let global =
            "1-4/Tab · j/k · Enter · r refresh · A auto · I delay · W save · ? help · q quit";

        fx.app.handle_key(key(KeyCode::Char('1')));
        let queries = render(&mut fx, 140, 40);
        assert!(queries.contains(global));
        assert!(queries.contains("Queries: s sort"));

        // The global line still fits an 80-column terminal (79 chars).
        let narrow = render(&mut fx, 80, 40);
        assert!(
            narrow.contains("q quit"),
            "global hints must fit 80 columns"
        );

        fx.app.handle_key(key(KeyCode::Char('2')));
        let sessions = render(&mut fx, 140, 40);
        assert!(sessions.contains(global));
        assert!(sessions.contains("Sessions: Enter full statement"));

        fx.app.handle_key(key(KeyCode::Char('3')));
        let views = render(&mut fx, 140, 40);
        assert!(views.contains(global));
        assert!(views.contains("Views: Enter apply"));

        fx.app.handle_key(key(KeyCode::Char('4')));
        let history = render(&mut fx, 140, 40);
        assert!(history.contains(global));
        assert!(history.contains("History: Enter timeline"));

        // The footer describes whatever a popup actually accepts.
        fx.app.handle_key(key(KeyCode::Char('1')));
        fx.app.handle_key(key(KeyCode::Char('s')));
        let sort = render(&mut fx, 140, 40);
        assert!(sort.contains("Sort:"));
        assert!(sort.contains("W save"));
    }

    #[test]
    fn zero_interval_cannot_cause_a_busy_refresh_loop() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: true,
                refresh_secs: 0,
                ..Default::default()
            },
        );
        assert!(!fx.app.refresh.enabled);
        assert_eq!(fx.app.refresh.interval_secs, 1);
        assert!(!fx.app.tick());

        fx.app.refresh.interval_secs = 0;
        fx.app.refresh.enabled = false;
        fx.app.handle_key(key(KeyCode::Char('A')));
        assert!(!fx.app.refresh.enabled);
        assert!(fx.app.banner.text.contains("unavailable"));
    }

    #[test]
    fn detail_hides_foreign_engine_metrics() {
        let mut mysql = fixture_engine(SourceProfile::server(Engine::MySql));
        mysql.app.handle_key(key(KeyCode::Enter));
        let screen = render(&mut mysql, 140, 40);
        assert!(screen.contains("Rows examined (MySQL):"));
        assert!(screen.contains("No index used (MySQL):"));
        assert!(!screen.contains("Cache hit (PG):"));
        assert!(!screen.contains("Max time (PG):"));
        assert!(!screen.contains("User:"));

        let mut pg = fixture_engine(SourceProfile::server(Engine::Postgres));
        pg.app.handle_key(key(KeyCode::Enter));
        let screen = render(&mut pg, 140, 40);
        assert!(screen.contains("Database:"));
        assert!(screen.contains("User:"));
        assert!(screen.contains("Cache hit (PG):"));
        assert!(screen.contains("Max time (PG):"));
        assert!(!screen.contains("Rows examined (MySQL):"));
        assert!(!screen.contains("No index used (MySQL):"));
        assert!(!screen.contains("Disk temp (MySQL):"));
    }

    #[test]
    fn long_demo_modal_scrolls_to_the_end() {
        let mut fx = fixture();
        // The intentionally long query is second when sorted by total time.
        fx.app.handle_key(key(KeyCode::Down));
        fx.app.handle_key(key(KeyCode::Enter));
        let detail_len = match &fx.app.modal.active {
            Some(Popup::Detail { doc, .. }) => doc.lines.len(),
            _ => panic!("expected long query detail"),
        };
        assert!(
            detail_len > 200,
            "expected a long detail popup, got {detail_len} lines"
        );
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("fact_sales"));
        assert!(
            screen.contains("0% ·"),
            "detail should show its scroll position"
        );
        assert!(
            screen.contains('║') || screen.contains('█'),
            "detail should render a vertical scrollbar"
        );
        // Popup at 140x40 is 119x34 centered at (10,3); inner is 117x32 at
        // (11,4), so the scrollbar column is x=127 and the last track cell is
        // y=34 (the bottom row is the "▼" arrow).
        let cell = |screen: &str, row: usize, col: usize| {
            screen
                .lines()
                .nth(row)
                .and_then(|line| line.chars().nth(col))
        };
        assert_eq!(
            cell(&screen, 34, 127),
            Some('║'),
            "at the top, the last track cell should not be the thumb"
        );

        fx.app.handle_key(key(KeyCode::End));
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Indexes ("));
        assert!(
            screen.contains("100% ·"),
            "End should bring the scroll indicator to 100%"
        );
        assert_eq!(
            cell(&screen, 34, 127),
            Some('█'),
            "at the bottom, the thumb must reach the last track cell"
        );

        fx.app.handle_key(key(KeyCode::Char('x')));
        let plan_len = match &fx.app.modal.active {
            Some(Popup::Detail { doc, .. }) => doc.lines.len(),
            _ => panic!("expected long EXPLAIN popup"),
        };
        assert!(
            plan_len > 80,
            "expected a long synthetic plan, got {plan_len} lines"
        );
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Execution plan"));

        fx.app.handle_key(key(KeyCode::End));
        let screen = render(&mut fx, 140, 40);
        assert!(
            screen.contains("Approximate attribution"),
            "the colored query section should be reachable at the bottom"
        );
    }

    #[test]
    fn narrow_view_keeps_schema_and_table() {
        let mut fx = fixture();
        let screen = render(&mut fx, 120, 30);
        assert!(screen.contains("Schema / database"));
        assert!(screen.contains("Table"));
        assert!(screen.contains("shop"));
    }

    #[test]
    fn sessions_tab_renders_live_rows() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('2')));
        assert!(fx.app.sessions.loaded);
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("Sessions ·"));
        assert!(screen.contains("queue_worker"));
        assert!(screen.contains("48211"));
    }

    #[test]
    fn column_specs_match_model_order() {
        assert_eq!(spec_for(SortColumn::Query).column, SortColumn::Query);
        for column in COLUMN_ORDER {
            assert_eq!(spec_for(*column).column, *column);
        }
    }

    #[test]
    fn window_contents_and_title_follow_the_terminal_width() {
        let mut fx = fixture();

        let narrow = render(&mut fx, 95, 30);
        for header in ["Mean time", "Rows examined"] {
            assert!(narrow.contains(header), "95 cols must show {header}");
        }
        for hidden in [
            "Schema / database",
            "Table",
            "Rows returned",
            "User",
            "Max time",
            "No index used",
            "Blocks touched",
            "Cache hit %",
            "Last seen",
        ] {
            assert!(!narrow.contains(hidden), "95 cols must not show {hidden}");
        }
        assert!(narrow.contains("cols 1-2/13 ▶"));

        let wide = render(&mut fx, 115, 30);
        for header in ["Schema / database", "Rows examined"] {
            assert!(wide.contains(header), "115 cols must show {header}");
        }
        assert!(wide.contains("cols 1-3/13 ▶"));
        assert!(!wide.contains("Table"), "Table is still off-screen at 115");
        assert!(
            !wide.contains("Rows returned"),
            "Rows returned is still off-screen at 115"
        );

        let wider = render(&mut fx, 160, 30);
        for header in ["Table", "Calls/s", "Time/s"] {
            assert!(wider.contains(header), "160 cols must show {header}");
        }
        for hidden in [
            "No index used",
            "Blocks touched",
            "Cache hit %",
            "Last seen",
        ] {
            assert!(!wider.contains(hidden), "160 cols must not show {hidden}");
        }
        assert!(wider.contains("cols 1-7/13 ▶"));
    }

    #[test]
    fn left_right_slide_and_clamp_the_column_window() {
        let mut fx = fixture();
        let _ = render(&mut fx, 95, 30);

        for _ in 0..10 {
            fx.app.handle_key(key(KeyCode::Right));
        }
        let end = render(&mut fx, 95, 30);
        assert_eq!(
            fx.app.queries.columns.offset, 10,
            "offset clamps to the last window"
        );
        assert!(end.contains("cols 11-13/13 ◀"));
        assert!(end.contains("←→ cols"));
        for shown in ["Blocks touched", "Cache hit %", "Last seen"] {
            assert!(end.contains(shown), "the right edge must show {shown}");
        }
        // Pinned and sticky columns never move.
        assert!(end.contains("Calls"));
        assert!(end.contains("Total time"));
        assert!(end.contains("Calls"));

        for _ in 0..10 {
            fx.app.handle_key(key(KeyCode::Left));
        }
        let start = render(&mut fx, 95, 30);
        assert_eq!(fx.app.queries.columns.offset, 0);
        assert!(start.contains("cols 1-2/13 ▶"));

        // Widening the terminal makes everything fit, so the offset snaps back.
        for _ in 0..10 {
            fx.app.handle_key(key(KeyCode::Right));
        }
        let _ = render(&mut fx, 95, 30);
        let resized = render(&mut fx, 260, 30);
        assert_eq!(fx.app.queries.columns.offset, 0);
        assert!(!resized.contains('◀'));
        assert!(!resized.contains('▶'));
        // With everything visible, neither the title nor the footer advertises
        // column navigation.
        assert!(!resized.contains("cols "));
        assert!(!resized.contains("←→ cols"));

        // Pure geometry checks.
        let sticky = fx.app.queries.columns.sticky.clone();
        let scroll = scroll_columns_for(
            Metrics::ALL,
            fx.app.queries.sort.column,
            &sticky,
            &[],
            &fx.app.queries.columns.weights,
        );
        assert_eq!(scroll.len(), 13);
        let labels = fx.app.queries.columns.labels;
        let sort = fx.app.queries.sort.column;
        let offset_at = |width: u16| {
            let inner = width.saturating_sub(TABLE_CHROME);
            max_scroll_offset(
                &scroll,
                scroll_budget(inner, &sticky, labels, sort),
                labels,
                sort,
            )
        };
        assert_eq!(
            [95, 140, 160, 200, 230, 260].map(offset_at),
            [10, 7, 6, 3, 1, 0]
        );
    }

    #[test]
    fn query_column_width_is_stable_while_sliding() {
        let mut fx = fixture();
        let start = render(&mut fx, 95, 30);
        let calls_at_start = header_x(&start, "Calls");
        let total_at_start = header_x(&start, "Total");
        assert!(calls_at_start > 0);

        for _ in 0..10 {
            fx.app.handle_key(key(KeyCode::Right));
        }
        let end = render(&mut fx, 95, 30);
        assert_eq!(header_x(&end, "Calls"), calls_at_start);
        assert_eq!(header_x(&end, "Total"), total_at_start);
    }

    #[test]
    fn column_separators_are_padded_and_track_the_visible_columns() {
        let mut fx = fixture();
        let screen = render(&mut fx, 160, 30);
        let header = screen
            .lines()
            .find(|line| {
                line.contains("Query") && line.contains("Total time") && !line.contains("Queries ·")
            })
            .expect("header row");
        let row = screen
            .lines()
            .find(|line| line.contains("SELECT o.id"))
            .expect("first data row");

        // The block draws the two outer │ characters; count only the inner
        // ones. At 160 columns the window shows 10 columns, hence 9 dividers.
        assert_eq!(header.trim_matches('│').matches('│').count(), 9);
        assert_eq!(row.trim_matches('│').matches('│').count(), 9);
        assert!(header.contains(" │ "), "dividers keep a space on each side");
        assert!(row.contains(" │ "));

        // The header's bottom-margin row carries a horizontal rule with a
        // junction at each vertical divider.
        let lines: Vec<&str> = screen.lines().collect();
        let header_index = lines
            .iter()
            .position(|line| {
                line.contains("Query") && line.contains("Total time") && !line.contains("Queries ·")
            })
            .expect("header position");
        let rule = lines[header_index + 1];
        assert!(rule.starts_with('│') && rule.ends_with('│'));
        assert!(rule.contains('─'), "the header rule must span the table");
        assert_eq!(rule.matches('┼').count(), 9);
        assert_eq!(lines[header_index + 2], row);
    }

    #[test]
    fn header_alignment_matches_column_values() {
        let mut fx = fixture();
        let screen = render(&mut fx, 200, 30);
        let header = screen
            .lines()
            .find(|line| {
                line.contains("Query") && line.contains("Total time") && !line.contains("Queries ·")
            })
            .expect("header row");
        let row = screen
            .lines()
            .find(|line| line.contains("SELECT o.id"))
            .expect("first data row");

        // Screen columns, not byte offsets: cells such as `—` are multi-byte.
        let col = |line: &str, needle: &str| line[..line.find(needle).unwrap()].chars().count();

        // Numeric columns right-align the header with the value underneath.
        let header_end = col(header, "Calls") + "Calls".len();
        let value_end = col(row, "18.4K") + "18.4K".len();
        assert_eq!(header_end, value_end, "Calls header must hug its value");

        // Text columns left-align the header with the value underneath.
        assert_eq!(
            col(header, "User"),
            col(row, "app_rw"),
            "User header must start where its value starts"
        );
    }

    #[test]
    fn hidden_columns_render_their_real_values() {
        let mut fx = fixture();
        let fixed = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        let row = &mut fx.app.queries.visible[0];
        row.max_time_ms = Some(2_312.7);
        row.no_index_used = Some(12_004);
        row.blocks_touched = Some(5_154_249);
        row.cache_hit_pct = Some(88.0);
        row.last_seen = Some(fixed);
        let expected_last_seen = fixed
            .with_timezone(&Local)
            .format("%m-%d %H:%M")
            .to_string();

        for _ in 0..10 {
            fx.app.handle_key(key(KeyCode::Right));
        }
        let screen = render(&mut fx, 160, 30);
        for (header, value) in [
            ("Max time", "2.31 s"),
            ("No index used", "12.0K"),
            ("Blocks touched", "5.15M"),
            ("Cache hit %", "88.0%"),
            ("Last seen", expected_last_seen.as_str()),
        ] {
            assert!(screen.contains(header), "missing header {header}");
            assert!(screen.contains(value), "missing value {value} for {header}");
        }
    }

    #[test]
    fn sort_popup_space_pins_without_applying_the_sort() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Char(' ')));

        assert_eq!(fx.app.queries.sort.column, SortColumn::TotalTime);
        assert!(fx.app.queries.columns.sticky.contains(&SortColumn::MeanTime));
        assert!(matches!(fx.app.modal.active, Some(Popup::Sort { .. })));
        assert!(fx.app.banner.text.contains("Pinned Mean time"));

        fx.app.handle_key(key(KeyCode::Char(' ')));
        assert!(!fx.app.queries.columns.sticky.contains(&SortColumn::MeanTime));
        assert!(fx.app.banner.text.contains("Unpinned Mean time"));

        // Query cannot be pinned: it is always visible.
        highlight_sort_column(&mut fx.app, SortColumn::Query);
        let before = fx.app.queries.columns.sticky.clone();
        fx.app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(fx.app.queries.columns.sticky, before);
        assert!(fx.app.banner.text.contains("always pinned"));
    }

    #[test]
    fn sort_popup_w_saves_sticky_columns() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Char(' ')));
        fx.app.handle_key(key(KeyCode::Char('W')));

        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert_eq!(
            saved.sticky_columns,
            vec![
                SortColumn::Calls,
                SortColumn::TotalTime,
                SortColumn::MeanTime
            ]
        );
    }

    #[test]
    fn engine_specific_columns_are_hidden() {
        let mut mysql = fixture_engine(SourceProfile::server(Engine::MySql));
        let table = render(&mut mysql, 240, 30);
        for header in ["Rows examined", "No index used", "Last seen"] {
            assert!(table.contains(header), "MySQL table must show {header}");
        }
        for header in ["Blocks touched", "Cache hit %"] {
            assert!(!table.contains(header), "MySQL table must hide {header}");
        }
        mysql.app.handle_key(key(KeyCode::Char('s')));
        let popup = render(&mut mysql, 200, 30);
        assert!(popup.contains("Rows examined"));
        assert!(popup.contains("No index used"));
        assert!(popup.contains("Last seen"));
        assert!(!popup.contains("Blocks touched"));
        assert!(!popup.contains("Cache hit %"));

        let mut postgres = fixture_engine(SourceProfile::server(Engine::Postgres));
        let table = render(&mut postgres, 200, 30);
        for header in ["Blocks touched", "Cache hit %"] {
            assert!(
                table.contains(header),
                "PostgreSQL table must show {header}"
            );
        }
        for header in ["Rows examined", "No index used", "Last seen"] {
            assert!(
                !table.contains(header),
                "PostgreSQL table must hide {header}"
            );
        }
        postgres.app.handle_key(key(KeyCode::Char('s')));
        let popup = render(&mut postgres, 200, 30);
        assert!(popup.contains("Blocks touched"));
        assert!(popup.contains("Cache hit %"));
        assert!(!popup.contains("Rows examined"));
        assert!(!popup.contains("No index used"));
        assert!(!popup.contains("Last seen"));
    }

    #[test]
    fn unavailable_configured_sort_falls_back() {
        let fx = fixture_startup(
            SourceProfile::server(Engine::MySql),
            StartupSettings {
                sort: SortSpec {
                    column: SortColumn::BlocksTouched,
                    desc: true,
                },
                ..Default::default()
            },
        );
        assert_eq!(fx.app.queries.sort.column, SortColumn::TotalTime);
        assert!(fx.app.queries.sort.desc);
        assert!(
            fx.app.banner.text.contains("not available"),
            "status should explain the fallback: {}",
            fx.app.banner.text
        );
    }

    #[test]
    fn sort_column_is_the_first_sticky_column() {
        let mut fx = fixture();
        // Default sort is Total time, so it precedes Calls in the pinned area.
        let screen = render(&mut fx, 140, 30);
        let total = header_x(&screen, "Total");
        let calls = header_x(&screen, "Calls");
        assert!(
            total < calls,
            "the sort column must be the first sticky column"
        );

        // Sorting by an unpinned column pins it first and removes it from the
        // sliding window (so it appears exactly once).
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.queries.sort.column, SortColumn::MeanTime);

        let screen = render(&mut fx, 95, 30);
        let mean = header_x(&screen, "Mean");
        let calls = header_x(&screen, "Calls");
        let total = header_x(&screen, "Total");
        assert!(
            mean < calls && calls < total,
            "Mean must lead the sticky columns"
        );
        let header = screen
            .lines()
            .find(|line| {
                line.contains("Query") && line.contains("Mean") && !line.contains("Queries ·")
            })
            .expect("header row");
        assert_eq!(
            header.matches("Mean").count(),
            1,
            "the sort column must not also appear in the sliding window"
        );
    }

    #[test]
    fn sort_column_cannot_be_hidden() {
        let mut fx = fixture();
        // The popup starts on the active sort column (Total time).
        fx.app.handle_key(key(KeyCode::Char('s')));
        fx.app.handle_key(key(KeyCode::Char('h')));
        assert!(fx.app.queries.columns.hidden.is_empty());
        assert!(fx.app.banner.text.contains("sort column"));

        // Mass hide also leaves the sort column visible.
        fx.app.handle_key(key(KeyCode::Char('H')));
        assert!(!fx.app.queries.columns.hidden.contains(&SortColumn::TotalTime));
        assert_eq!(fx.app.queries.columns.hidden.len(), 13);
        fx.app.handle_key(key(KeyCode::Esc));

        let screen = render(&mut fx, 140, 30);
        assert!(header_has(&screen, "Total"));
        assert!(screen.contains("⚠ 13 hidden"));
    }

    #[test]
    fn d_selects_the_column_and_navigation_does_not() {
        let mut fx = fixture();

        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(
            fx.app.queries.sort.column,
            SortColumn::MeanTime,
            "d selects the highlighted column"
        );
        assert!(!fx.app.queries.sort.desc, "d flips its direction");

        // Tall enough that the popup does not cover the table header row.
        let selected = render(&mut fx, 95, 60);
        assert!(
            header_x(&selected, "Mean") < header_x(&selected, "Total"),
            "the d-selected column becomes the first sticky column"
        );

        // Moving to another row to pin or hide it must not change the sort.
        highlight_sort_column(&mut fx.app, SortColumn::MaxTime);
        assert_eq!(
            fx.app.queries.sort.column,
            SortColumn::MeanTime,
            "navigation must not select a new sort column"
        );
        let navigated = render(&mut fx, 95, 60);
        assert!(
            header_x(&navigated, "Mean") < header_x(&navigated, "Total"),
            "the sort column stays pinned after navigating"
        );
        // Max is far down the sliding window, so it is not rendered at all; if
        // navigation had promoted it, it would be pinned and visible.
        assert!(
            !header_has(&navigated, "Max"),
            "the highlighted row must not move into the sticky area"
        );

        // Pinning or hiding the highlighted row must not change the sort.
        fx.app.handle_key(key(KeyCode::Char(' ')));
        assert!(fx.app.queries.columns.sticky.contains(&SortColumn::MaxTime));
        assert_eq!(fx.app.queries.sort.column, SortColumn::MeanTime);

        fx.app.handle_key(key(KeyCode::Char(' '))); // unpin it again
        fx.app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(fx.app.queries.sort.column, SortColumn::MeanTime);
        assert!(fx.app.queries.columns.hidden.contains(&SortColumn::MaxTime));

        // Esc still reverts the sort made with d.
        fx.app.handle_key(key(KeyCode::Esc));
        assert_eq!(fx.app.queries.sort.column, SortColumn::TotalTime);
    }

    #[test]
    fn sorting_by_a_hidden_column_shows_it_again() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MaxTime);
        fx.app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(fx.app.queries.columns.hidden, vec![SortColumn::MaxTime]);

        // `d` selects the column immediately, so it is shown again.
        fx.app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(fx.app.queries.sort.column, SortColumn::MaxTime);
        assert!(
            fx.app.queries.columns.hidden.is_empty(),
            "selecting a hidden column with d shows it"
        );

        fx.app.handle_key(key(KeyCode::Enter));
        assert_eq!(fx.app.queries.sort.column, SortColumn::MaxTime);
        assert!(
            fx.app.queries.columns.hidden.is_empty(),
            "the sort column cannot stay hidden"
        );

        let screen = render(&mut fx, 95, 30);
        let max = header_x(&screen, "Max");
        let calls = header_x(&screen, "Calls");
        assert!(max < calls, "the new sort column becomes the first sticky");
        assert!(!screen.contains('⚠'));
    }

    #[test]
    fn no_hidden_columns_means_no_warning() {
        let mut fx = fixture();
        let screen = render(&mut fx, 140, 30);
        assert!(!screen.contains('⚠'));
        assert!(!screen.contains("hidden (s, h/H)"));
    }

    #[test]
    fn hidden_columns_warn_in_red_and_disappear_from_the_table() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(fx.app.queries.columns.hidden, vec![SortColumn::MeanTime]);
        assert!(fx.app.banner.text.contains("Hid Mean time"));
        fx.app.handle_key(key(KeyCode::Esc));

        let buffer = render_buffer(&mut fx, 140, 30);
        let screen = screen_of(&buffer, 140);
        assert!(
            !header_has(&screen, "Mean"),
            "the hidden column must disappear"
        );
        assert!(screen.contains("⚠ 1 hidden"));
        let warning = buffer
            .content()
            .iter()
            .find(|cell| cell.symbol() == "⚠")
            .expect("hidden warning");
        assert_eq!(
            warning.style().fg,
            Some(ERROR),
            "the hidden-column warning must be red"
        );

        // Showing it again clears the warning.
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Char('h')));
        fx.app.handle_key(key(KeyCode::Esc));
        let screen = render(&mut fx, 140, 30);
        assert!(header_has(&screen, "Mean"));
        assert!(!screen.contains('⚠'));
        assert!(!screen.contains("hidden (s, h/H)"));
    }

    #[test]
    fn hidden_columns_load_from_startup_settings() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                hidden_columns: vec![SortColumn::MaxTime, SortColumn::LastSeen],
                ..Default::default()
            },
        );
        let screen = render(&mut fx, 200, 30);
        assert!(!header_has(&screen, "Max"));
        assert!(!header_has(&screen, "Last seen"));
        assert!(screen.contains("⚠ 2 hidden"));
    }

    #[test]
    fn query_cannot_be_hidden() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::Query);
        fx.app.handle_key(key(KeyCode::Char('h')));
        assert!(fx.app.queries.columns.hidden.is_empty());
        assert!(fx.app.banner.text.contains("cannot be hidden"));
    }

    #[test]
    fn pinned_columns_cannot_be_hidden() {
        let mut fx = fixture();
        // Calls is pinned by default.
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::Calls);
        fx.app.handle_key(key(KeyCode::Char('h')));
        assert!(fx.app.queries.columns.hidden.is_empty());
        assert!(fx.app.banner.text.contains("pinned"));
        fx.app.handle_key(key(KeyCode::Esc));

        let screen = render(&mut fx, 140, 30);
        assert!(header_has(&screen, "Calls"));
        assert!(!screen.contains('⚠'));
    }

    #[test]
    fn pinned_columns_ignore_hidden_entries_from_settings() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                hidden_columns: vec![SortColumn::Calls, SortColumn::MaxTime],
                ..Default::default()
            },
        );
        assert_eq!(fx.app.queries.columns.hidden, vec![SortColumn::MaxTime]);
        let screen = render(&mut fx, 200, 30);
        assert!(header_has(&screen, "Calls"), "pinned wins over hidden");
        assert!(!header_has(&screen, "Max"));
        assert!(screen.contains("⚠ 1 hidden"));
    }

    #[test]
    fn hidden_columns_are_saved_to_toml() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Char('h')));
        // Close the popup before saving so `W` does not apply (and un-hide) the
        // highlighted column; Esc keeps the hidden set.
        fx.app.handle_key(key(KeyCode::Esc));
        fx.app.handle_key(key(KeyCode::Char('W')));

        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert_eq!(saved.hidden_columns, vec![SortColumn::MeanTime]);
    }

    #[test]
    fn capital_h_hides_all_and_shows_all() {
        let mut fx = fixture();
        let hideable = hideable_columns(
            Metrics::ALL,
            fx.app.queries.sort.column,
            &fx.app.queries.columns.sticky,
            &fx.app.queries.columns.weights,
        );
        assert_eq!(hideable.len(), 13);
        assert!(!hideable.contains(&SortColumn::Calls));
        assert!(!hideable.contains(&SortColumn::TotalTime));

        fx.app.handle_key(key(KeyCode::Char('s')));

        // Nothing hidden: H hides every hideable column.
        fx.app.handle_key(key(KeyCode::Char('H')));
        assert_eq!(fx.app.queries.columns.hidden, hideable);
        assert!(fx.app.banner.text.contains("Hid all 13"));

        // Everything hideable is hidden: H shows them all again.
        fx.app.handle_key(key(KeyCode::Char('H')));
        assert!(fx.app.queries.columns.hidden.is_empty());
        assert!(fx.app.banner.text.contains("Unhid all"));

        // A single hidden column is enough for H to hide all the rest.
        highlight_sort_column(&mut fx.app, SortColumn::MeanTime);
        fx.app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(fx.app.queries.columns.hidden.len(), 1);
        fx.app.handle_key(key(KeyCode::Char('H')));
        assert_eq!(fx.app.queries.columns.hidden, hideable);

        fx.app.handle_key(key(KeyCode::Char('H')));
        assert!(fx.app.queries.columns.hidden.is_empty());

        fx.app.handle_key(key(KeyCode::Esc));
        let screen = render(&mut fx, 140, 30);
        assert!(header_has(&screen, "Mean"));
        assert!(!screen.contains('⚠'));
    }

    #[test]
    fn sort_popup_plus_minus_adjust_weight_and_reorder() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::Schema);

        // Tall enough that the popup does not cover the table header row.
        let before = render(&mut fx, 160, 60);
        assert!(header_x(&before, "Mean") < header_x(&before, "Schema"));

        fx.app.handle_key(key(KeyCode::Char('+')));
        assert_eq!(fx.app.queries.columns.weights.get(&SortColumn::Schema), Some(&1));
        assert!(fx.app.banner.text.contains("weight +1"));
        let after = render(&mut fx, 160, 60);
        assert!(
            header_x(&after, "Schema") < header_x(&after, "Mean"),
            "a positive weight must move the column left"
        );

        fx.app.handle_key(key(KeyCode::Char('=')));
        assert_eq!(fx.app.queries.columns.weights.get(&SortColumn::Schema), Some(&2));

        fx.app.handle_key(key(KeyCode::Char('-')));
        fx.app.handle_key(key(KeyCode::Char('_')));
        assert!(!fx.app.queries.columns.weights.contains_key(&SortColumn::Schema));
        assert!(fx.app.banner.text.contains("reset to 0"));
    }

    #[test]
    fn digits_set_column_weight_directly() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::Schema);

        let before = render(&mut fx, 160, 60);
        assert!(header_x(&before, "Mean") < header_x(&before, "Schema"));

        fx.app.handle_key(key(KeyCode::Char('5')));
        assert_eq!(fx.app.queries.columns.weights.get(&SortColumn::Schema), Some(&5));
        assert!(
            fx.app.banner.text.contains("Schema / database weight set to 5"),
            "status: {}",
            fx.app.banner.text
        );
        let Some(Popup::Sort {
            selected, columns, ..
        }) = &fx.app.modal.active
        else {
            panic!("sort popup closed");
        };
        assert_eq!(columns[*selected], SortColumn::Schema);
        let after = render(&mut fx, 160, 60);
        assert!(
            header_x(&after, "Schema") < header_x(&after, "Mean"),
            "a direct weight must move the column left"
        );

        // 0 clears the weight and restores the default position.
        fx.app.handle_key(key(KeyCode::Char('0')));
        assert!(!fx.app.queries.columns.weights.contains_key(&SortColumn::Schema));
        assert!(
            fx.app
                .banner
                .text
                .contains("Schema / database weight reset to 0")
        );

        // Query stays unweighted.
        highlight_sort_column(&mut fx.app, SortColumn::Query);
        fx.app.handle_key(key(KeyCode::Char('9')));
        assert!(!fx.app.queries.columns.weights.contains_key(&SortColumn::Query));
        assert!(fx.app.banner.text.contains("Query is always first"));
        assert!(matches!(fx.app.modal.active, Some(Popup::Sort { .. })));
    }

    #[test]
    fn weight_edit_keeps_highlight_on_the_edited_column() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::Schema);

        for key_code in [KeyCode::Char('+'), KeyCode::Char('-')] {
            fx.app.handle_key(key(key_code));
            let Some(Popup::Sort {
                selected, columns, ..
            }) = &fx.app.modal.active
            else {
                panic!("sort popup closed");
            };
            assert_eq!(columns[*selected], SortColumn::Schema);
        }
    }

    #[test]
    fn query_cannot_be_weighted_and_is_listed_last() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));

        let last = match &fx.app.modal.active {
            Some(Popup::Sort { columns, .. }) => columns.last().copied(),
            _ => panic!("sort popup is not open"),
        };
        assert_eq!(last, Some(SortColumn::Query));

        highlight_sort_column(&mut fx.app, SortColumn::Query);
        fx.app.handle_key(key(KeyCode::Char('+')));
        assert!(!fx.app.queries.columns.weights.contains_key(&SortColumn::Query));
        assert!(fx.app.banner.text.contains("always first"));

        let screen = render(&mut fx, 160, 60);
        assert!(screen.contains("w=—"));
    }

    #[test]
    fn startup_weights_order_the_table_and_sort_key_wins() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                sort: SortSpec {
                    column: SortColumn::TotalTime,
                    desc: true,
                },
                column_weights: ColumnWeights::from([
                    (SortColumn::Calls, 10),
                    (SortColumn::Schema, 20),
                ]),
                ..Default::default()
            },
        );
        let screen = render(&mut fx, 160, 30);
        // The sort key leads; a pinned column still precedes the sliding window,
        // and the window itself follows the weights.
        assert!(header_x(&screen, "Total") < header_x(&screen, "Calls"));
        assert!(header_x(&screen, "Calls") < header_x(&screen, "Schema"));
        assert!(header_x(&screen, "Schema") < header_x(&screen, "Mean"));
    }

    #[test]
    fn pinned_columns_follow_weights() {
        let mut fx = fixture_startup(
            SourceProfile::DEMO,
            StartupSettings {
                sort: SortSpec {
                    column: SortColumn::Query,
                    desc: false,
                },
                sticky_columns: vec![SortColumn::Calls, SortColumn::TotalTime],
                column_weights: ColumnWeights::from([
                    (SortColumn::Calls, 5),
                    (SortColumn::TotalTime, 10),
                ]),
                ..Default::default()
            },
        );
        let screen = render(&mut fx, 140, 30);
        assert!(header_x(&screen, "Total") < header_x(&screen, "Calls"));
    }

    #[test]
    fn weights_are_saved_by_w_even_when_unavailable() {
        let mut fx = fixture_engine(SourceProfile::server(Engine::MySql));
        // Blocks touched is not available on MySQL, but its weight must survive.
        fx.app.queries.columns.weights.insert(SortColumn::BlocksTouched, 7);
        fx.app.handle_key(key(KeyCode::Char('s')));
        highlight_sort_column(&mut fx.app, SortColumn::Schema);
        fx.app.handle_key(key(KeyCode::Char('+')));
        fx.app.handle_key(key(KeyCode::Char('W')));

        let saved = config::load(Some(&fx.config_path))
            .unwrap()
            .resolve(&config::Overrides::default())
            .unwrap();
        assert_eq!(saved.column_weights.get(&SortColumn::Schema), Some(&1));
        assert_eq!(
            saved.column_weights.get(&SortColumn::BlocksTouched),
            Some(&7)
        );
    }

    #[test]
    fn sort_popup_title_and_footer_fit_80_columns() {
        assert!(SORT_POPUP_TITLE.chars().count() <= 80);
        assert!(SORT_POPUP_HINTS.chars().count() <= 80);

        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('s')));
        let screen = render(&mut fx, 80, 40);
        assert!(screen.contains("weight"));
        assert!(screen.contains("Esc"));
    }

    // ------------------------------------------------- background DB worker

    /// Demo data behind a real worker thread, with slow aggregate and EXPLAIN
    /// calls, to check that the UI never waits for the database.
    struct SlowDemo {
        delay: std::time::Duration,
        inner: DemoSource,
    }

    impl qprof_db::QuerySource for SlowDemo {
        fn fetch_queries(&mut self) -> anyhow::Result<qprof_db::QueryBatch> {
            std::thread::sleep(self.delay);
            self.inner.fetch_queries()
        }
        fn fetch_sessions(&mut self) -> anyhow::Result<Vec<qprof_core::model::SessionRow>> {
            self.inner.fetch_sessions()
        }
        fn fetch_table_schemas(
            &mut self,
            tables: &[String],
            default_schema: Option<&str>,
        ) -> anyhow::Result<Vec<qprof_core::model::TableSchema>> {
            self.inner.fetch_table_schemas(tables, default_schema)
        }
        fn explain_query(
            &mut self,
            row: &QueryRow,
        ) -> anyhow::Result<qprof_core::model::PlanReport> {
            std::thread::sleep(self.delay);
            self.inner.explain_query(row)
        }
    }

    fn slow_fixture(delay_ms: u64) -> Fixture {
        let source = SlowDemo {
            delay: std::time::Duration::from_millis(delay_ms),
            inner: DemoSource::new(),
        };
        fixture_with(
            DbHandle::spawn(Box::new(source)).unwrap(),
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: false,
                ..Default::default()
            },
        )
    }

    /// Poll the worker until nothing is in flight.
    fn settle(app: &mut App) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.has_pending() {
            app.poll_db();
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn startup_fetch_runs_in_the_background() {
        let started = std::time::Instant::now();
        let mut fx = slow_fixture(300);
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
        assert!(fx.app.queries.visible.is_empty());
        assert!(fx.app.has_pending());
        assert!(fx.app.banner.text.contains("Loading query digests"));
        // The screen can be drawn while loading.
        render(&mut fx, 120, 30);

        settle(&mut fx.app);
        assert!(!fx.app.queries.visible.is_empty());
        assert!(
            fx.app.banner.text.contains("query digests loaded"),
            "{}",
            fx.app.banner.text
        );
    }

    #[test]
    fn keys_are_handled_while_a_fetch_is_in_flight() {
        let mut fx = slow_fixture(1_000);
        let started = std::time::Instant::now();
        fx.app.handle_key(key(KeyCode::Char('?')));
        assert!(matches!(fx.app.modal.active, Some(Popup::Help { .. })));
        fx.app.handle_key(key(KeyCode::Esc));
        // A second refresh while one is pending is coalesced, not queued.
        fx.app.handle_key(key(KeyCode::Char('r')));
        fx.app.handle_key(key(KeyCode::Char('q')));
        assert!(fx.app.quit);
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn explain_result_opens_the_plan_when_it_arrives() {
        let mut fx = slow_fixture(150);
        settle(&mut fx.app);
        fx.app.handle_key(key(KeyCode::Enter));
        settle(&mut fx.app);
        let Some(Popup::Detail { doc, .. }) = &fx.app.modal.active else {
            panic!("query detail expected");
        };
        let lines = doc.plain_lines();
        assert!(!lines.iter().any(|l| l.contains("Loading table metadata")));
        assert!(lines.iter().any(|l| l.contains("Indexes")), "{lines:#?}");
        fx.app.handle_key(key(KeyCode::Char('x')));
        assert!(
            !fx.app.is_plan_popup(),
            "plan must not block the key handler"
        );
        assert!(fx.app.banner.text.contains("Running EXPLAIN"));
        // Pressing x again does not queue a second EXPLAIN.
        fx.app.handle_key(key(KeyCode::Char('x')));
        assert!(fx.app.banner.text.contains("already running"));

        settle(&mut fx.app);
        assert!(fx.app.is_plan_popup());
        assert!(fx.app.has_cached_explain());
        // Esc goes back to the detail; x restores the cached plan instantly.
        fx.app.handle_key(key(KeyCode::Esc));
        assert!(!fx.app.is_plan_popup());
        fx.app.handle_key(key(KeyCode::Char('x')));
        assert!(fx.app.is_plan_popup());
        assert!(!fx.app.has_pending());
    }

    #[test]
    fn closing_the_detail_discards_a_running_explain() {
        let mut fx = slow_fixture(150);
        settle(&mut fx.app);
        fx.app.handle_key(key(KeyCode::Enter));
        settle(&mut fx.app);
        fx.app.handle_key(key(KeyCode::Char('x')));
        fx.app.handle_key(key(KeyCode::Esc));
        assert!(fx.app.modal.active.is_none());
        assert!(!fx.app.has_pending());

        // The late plan must not pop up over the main screen.
        std::thread::sleep(std::time::Duration::from_millis(300));
        fx.app.poll_db();
        assert!(fx.app.modal.active.is_none());
        assert!(!fx.app.has_cached_explain());
    }

    // ------------------------------------------- render feedback (Clamped)

    fn detail_scroll(app: &App) -> u16 {
        match &app.modal.active {
            Some(Popup::Detail { scroll, .. }) => *scroll,
            _ => panic!("detail expected"),
        }
    }

    #[test]
    fn over_scrolling_a_detail_is_clamped_so_up_moves_immediately() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Down));
        fx.app.handle_key(key(KeyCode::Enter));
        // Key handling does not know the wrapped height and over-scrolls.
        for _ in 0..2_000 {
            fx.app.handle_key(key(KeyCode::Down));
        }
        let unclamped = detail_scroll(&fx.app);
        render(&mut fx, 140, 40);
        let bottom = detail_scroll(&fx.app);
        assert!(
            bottom < unclamped,
            "render must clamp ({bottom} vs {unclamped})"
        );

        fx.app.handle_key(key(KeyCode::Up));
        render(&mut fx, 140, 40);
        assert_eq!(detail_scroll(&fx.app), bottom - 1);
    }

    #[test]
    fn table_scroll_offset_lives_in_view_state_between_frames() {
        let mut fx = fixture();
        let n = fx.app.queries.visible.len();
        // A short screen so the list must scroll: go to the end, then one up.
        fx.app.handle_key(key(KeyCode::End));
        render(&mut fx, 140, 16);
        let offset_at_end = fx.view.q_table.offset();
        assert!(offset_at_end > 0, "{n} rows should not fit");
        fx.app.handle_key(key(KeyCode::Up));
        render(&mut fx, 140, 16);
        // Moving within the visible window keeps the window where it is.
        assert_eq!(fx.view.q_table.offset(), offset_at_end);
        // A fresh view state recomputes the window from the selection alone.
        fx.view = ViewState::default();
        render(&mut fx, 140, 16);
        assert!(fx.view.q_table.offset() <= offset_at_end);
    }

    // ------------------------------------------------------------ rates

    #[test]
    fn rates_appear_after_the_second_refresh() {
        let mut fx = fixture();
        assert!(fx.app.queries.visible.iter().all(|row| row.interval.is_none()));
        assert_eq!(fx.app.queries.rate_window, None);

        // Demo counters grow with wall time; leave a measurable window.
        std::thread::sleep(std::time::Duration::from_millis(300));
        fx.app.handle_key(key(KeyCode::Char('r')));
        let window = fx.app.queries.rate_window.expect("second snapshot sets the window");
        assert!(window >= std::time::Duration::from_millis(300));
        assert!(fx.app.queries.visible.iter().all(|row| row.interval.is_some()));
        assert!(
            fx.app
                .queries
                .visible
                .iter()
                .any(|row| row.interval.unwrap().calls_per_sec() > 0.0)
        );

        let screen = render(&mut fx, 200, 30);
        assert!(
            screen.contains("rates over last"),
            "header shows the window"
        );

        // Sorting by Time/s puts the busiest statement first.
        fx.app.queries.sort = SortSpec {
            column: SortColumn::TimePerSec,
            desc: true,
        };
        fx.app.recompute();
        let busiest = |row: &QueryRow| row.interval.unwrap().time_per_sec();
        assert!(
            fx.app
                .queries
                .visible
                .windows(2)
                .all(|w| busiest(&w[0]) >= busiest(&w[1]))
        );

        fx.app.handle_key(key(KeyCode::Enter));
        let Some(Popup::Detail { doc, .. }) = &fx.app.modal.active else {
            panic!("query detail expected");
        };
        assert!(
            doc.plain_lines()
                .iter()
                .any(|line| line.starts_with("Recent rate:") && line.contains("calls/s"))
        );
    }

    #[test]
    fn watch_history_tab_timeline_chart_and_plan_diff_flow() {
        let mut fx = fixture();
        // Seed demo history into the fixture's in-memory history store.
        let now_ts = chrono::Utc::now().timestamp();
        let seeds = qprof_db::demo::demo_seed_history(now_ts);
        fx.app
            .store
            .seed_demo(fx.app.history.target_id.unwrap(), &seeds, now_ts)
            .unwrap();
        fx.app.reload_history_summaries();

        // Queries tab marks watched queries with a star.
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("4 History"));
        assert!(screen.contains('★'));

        // Switch to History tab (4): shows tracked queries, sparklines and trends.
        fx.app.handle_key(key(KeyCode::Char('4')));
        let history_tab = render(&mut fx, 140, 40);
        assert!(history_tab.contains("History · 2 tracked"));
        assert!(history_tab.contains("▼"));

        // Enter opens the interactive Query Timeline & Graph popup.
        fx.app.handle_key(key(KeyCode::Enter));
        let timeline = render(&mut fx, 140, 40);
        assert!(timeline.contains("Query timeline"));
        assert!(timeline.contains("Mean latency"));
        assert!(timeline.contains("Plan changes (2)"));
        assert!(timeline.contains("▸P2"));

        // Moving up to P1 shifts the pinned badge on the chart from ▸P2 to ▸P1.
        fx.app.handle_key(key(KeyCode::Char('k')));
        let timeline_p1 = render(&mut fx, 140, 40);
        assert!(timeline_p1.contains("▸P1"));
        fx.app.handle_key(key(KeyCode::Char('j')));

        // Switch metric with `m` -> Rows exam / call, and window with `[`.
        fx.app.handle_key(key(KeyCode::Char('m')));
        let timeline_exam = render(&mut fx, 140, 40);
        assert!(timeline_exam.contains("Rows exam / call"));

        // Press Enter on the highlighted P2 plan version to inspect its diff.
        fx.app.handle_key(key(KeyCode::Enter));
        assert!(!fx.app.is_plan_popup());
        assert!(matches!(
            fx.app.modal.active,
            Some(Popup::Detail {
                kind: DetailKind::HistoryPlan,
                ..
            })
        ));
        let plan_diff = render(&mut fx, 140, 40);
        assert!(plan_diff.contains("Changes from P1 → P2"));
        assert!(plan_diff.contains("idx_orders_created_at"));
        assert!(plan_diff.contains("Stored plan:"));
        // Pressing x inside a historical plan must not confuse it with live EXPLAIN.
        fx.app.handle_key(key(KeyCode::Char('x')));
        assert!(fx.app.banner.text.contains("stored plan version"));

        // Esc returns to the Timeline popup, and Tab switches to Segments.
        fx.app.handle_key(key(KeyCode::Esc));
        assert!(matches!(fx.app.modal.active, Some(Popup::History(_))));
        fx.app.handle_key(key(KeyCode::Tab));
        let segs_screen = render(&mut fx, 140, 40);
        assert!(segs_screen.contains("Counter reset"));
        assert!(segs_screen.contains("S5: 14"));

        // Stepping up onto the reset row highlights it with ▸R on the chart.
        fx.app.handle_key(key(KeyCode::Char('k')));
        fx.app.handle_key(key(KeyCode::Char('k')));
        fx.app.handle_key(key(KeyCode::Char('k')));
        let reset_screen = render(&mut fx, 140, 40);
        assert!(reset_screen.contains("▸R"));

        // Esc closes the Timeline popup back to the History tab.
        fx.app.handle_key(key(KeyCode::Esc));
        assert!(fx.app.modal.active.is_none());

        // From Queries -> Query Detail -> `t` opens Timeline -> Esc returns to Detail.
        fx.app.handle_key(key(KeyCode::Char('1')));
        fx.app.handle_key(key(KeyCode::Enter));
        assert!(matches!(fx.app.modal.active, Some(Popup::Detail { .. })));
        fx.app.handle_key(key(KeyCode::Char('t')));
        assert!(matches!(fx.app.modal.active, Some(Popup::History(_))));
        fx.app.handle_key(key(KeyCode::Esc));
        assert!(matches!(fx.app.modal.active, Some(Popup::Detail { .. })));
    }

    #[test]
    fn header_shows_persistent_stale_badge_until_refresh_succeeds() {
        struct FlakySource {
            fail: bool,
            inner: DemoSource,
        }
        impl qprof_db::QuerySource for FlakySource {
            fn fetch_queries(&mut self) -> anyhow::Result<qprof_db::QueryBatch> {
                if self.fail {
                    anyhow::bail!("connection timed out");
                }
                self.inner.fetch_queries()
            }
            fn fetch_sessions(
                &mut self,
            ) -> anyhow::Result<Vec<qprof_core::model::SessionRow>> {
                self.inner.fetch_sessions()
            }
            fn fetch_table_schemas(
                &mut self,
                tables: &[String],
                default_schema: Option<&str>,
            ) -> anyhow::Result<Vec<qprof_core::model::TableSchema>> {
                self.inner.fetch_table_schemas(tables, default_schema)
            }
            fn explain_query(
                &mut self,
                row: &QueryRow,
            ) -> anyhow::Result<qprof_core::model::PlanReport> {
                self.inner.explain_query(row)
            }
        }

        let mut fx = fixture_with(
            DbHandle::inline(Box::new(FlakySource {
                fail: true,
                inner: DemoSource::new(),
            })),
            SourceProfile::DEMO,
            StartupSettings {
                auto_refresh: false,
                ..Default::default()
            },
        );
        assert!(fx.app.refresh.stale_since.is_some());
        // Even after another UI action replaces the footer status line,
        // the header continues to show the STALE badge.
        fx.app.handle_key(key(KeyCode::Char('A')));
        assert!(!fx.app.banner.is_error);
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("STALE (refresh failed)"));
    }

    #[test]
    fn queries_title_shows_warning_when_snapshot_is_truncated() {
        struct TruncatedSource(DemoSource);
        impl qprof_db::QuerySource for TruncatedSource {
            fn fetch_queries(&mut self) -> anyhow::Result<qprof_db::QueryBatch> {
                let mut batch = self.0.fetch_queries()?;
                batch.truncated = true;
                Ok(batch)
            }
            fn fetch_sessions(
                &mut self,
            ) -> anyhow::Result<Vec<qprof_core::model::SessionRow>> {
                self.0.fetch_sessions()
            }
            fn fetch_table_schemas(
                &mut self,
                tables: &[String],
                default_schema: Option<&str>,
            ) -> anyhow::Result<Vec<qprof_core::model::TableSchema>> {
                self.0.fetch_table_schemas(tables, default_schema)
            }
            fn explain_query(
                &mut self,
                row: &QueryRow,
            ) -> anyhow::Result<qprof_core::model::PlanReport> {
                self.0.explain_query(row)
            }
        }

        let mut fx = fixture_with(
            DbHandle::inline(Box::new(TruncatedSource(DemoSource::new()))),
            SourceProfile::DEMO,
            StartupSettings {
                max_rows: 500,
                auto_refresh: false,
                ..Default::default()
            },
        );
        assert!(fx.app.queries.truncated);
        let screen = render(&mut fx, 140, 40);
        assert!(screen.contains("capped at 500 (--max-rows)"), "{screen}");
    }

    #[test]
    fn help_popup_clamps_scroll_and_save_view_supports_ctrl_u() {
        let mut fx = fixture();
        fx.app.handle_key(key(KeyCode::Char('?')));
        for _ in 0..40 {
            fx.app.handle_key(key(KeyCode::PageDown));
        }
        let _ = render(&mut fx, 100, 24);
        let clamped = match fx.app.modal.active {
            Some(Popup::Help { scroll }) => scroll,
            _ => panic!("expected help popup"),
        };
        assert!(clamped < 40 * 15, "help scroll should clamp to content");
        fx.app.handle_key(key(KeyCode::Esc));

        fx.app.handle_key(ctrl('s'));
        for ch in "temp_name".chars() {
            fx.app.handle_key(key(KeyCode::Char(ch)));
        }
        fx.app.handle_key(ctrl('u'));
        match &fx.app.modal.active {
            Some(Popup::SaveView { name }) => assert!(name.is_empty()),
            other => panic!("expected empty SaveView popup, got {other:?}"),
        }
    }
}
