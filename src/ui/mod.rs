mod history;
mod popups;
mod tables;
#[cfg(test)]
mod tests;

use crate::app::{App, DetailKind, Popup, StatusBanner};
use crate::tab::Tab;
use chrono::{DateTime, Local};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, TableState};

pub(crate) const ACCENT: Color = Color::Cyan;
pub(crate) const MUTED: Color = Color::DarkGray;
pub(crate) const ERROR: Color = Color::Red;
pub(crate) const OK: Color = Color::Green;
pub(crate) const SELECTED_BG: Color = Color::Rgb(30, 60, 90);
/// Blank cells between columns. The middle cell is painted with a divider.
pub(super) const COLUMN_SPACING: u16 = 3;
pub(super) const HIGHLIGHT_SYMBOL: &str = "▸ ";
pub(super) const SORT_POPUP_TITLE: &str =
    " Sort by — Enter apply · d asc/desc · +/- or 0-9 weight · W save · Esc ";
pub(super) const SORT_POPUP_HINTS: &str =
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
            let (offset, overflow) = tables::draw_queries(
                f,
                &app.queries,
                &app.history,
                app.profile.metrics,
                app.config.max_rows,
                &mut view.q_table,
                chunks[1],
            );
            clamped.q_col_offset = Some(offset);
            cols_overflow = overflow;
        }
        Tab::Sessions => tables::draw_sessions(f, &app.sessions, &mut view.s_table, chunks[1]),
        Tab::Views => {
            tables::draw_views(f, &app.views, app.store_path(), &mut view.v_table, chunks[1])
        }
        Tab::History => history::draw_history_tab(
            f,
            &app.history,
            app.profile.metrics,
            app.history_path(),
            &mut view.h_table,
            chunks[1],
        ),
    }
    draw_footer(
        f,
        &app.banner,
        app.refresh.last_completed,
        app.tab,
        app.modal.active.as_ref(),
        chunks[2],
        cols_overflow,
    );

    if let Some(popup) = &app.modal.active {
        let ctx = popups::PopupContext {
            sort: app.queries.sort,
            columns: &app.queries.columns,
            refresh_enabled: app.refresh.enabled,
            metrics: app.profile.metrics,
        };
        clamped.detail_scroll = popups::draw_popup(f, ctx, popup);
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


fn draw_footer(
    f: &mut Frame,
    banner: &StatusBanner,
    last_completed: Option<DateTime<Local>>,
    tab: Tab,
    active_popup: Option<&Popup>,
    area: Rect,
    cols_overflow: bool,
) {
    let status_style = if banner.is_error {
        Style::default().fg(ERROR).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(OK)
    };
    let status = if banner.text.is_empty() {
        "Ready — press ? for help".to_string()
    } else {
        banner.text.clone()
    };
    let refreshed = last_completed
        .map(|t| {
            format!(
                "  ·  refreshed {}",
                t.with_timezone(&Local).format("%H:%M:%S")
            )
        })
        .unwrap_or_default();
    let (keys, context) = footer_hints(tab, active_popup, cols_overflow);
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
fn footer_hints(
    tab: Tab,
    active_popup: Option<&Popup>,
    cols_overflow: bool,
) -> (&'static str, &'static str) {
    const GLOBAL: &str =
        "1-4/Tab · j/k · Enter · r refresh · A auto · I delay · W save · ? help · q quit";
    match active_popup {
        None => {
            let context = match tab {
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

pub(super) fn na_style(missing: bool) -> Style {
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

pub(super) fn short_time(dt: &Option<DateTime<Local>>) -> String {
    match dt {
        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
        None => "—".to_string(),
    }
}

pub(super) fn parse_time(s: &str) -> Option<DateTime<Local>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Local))
}

