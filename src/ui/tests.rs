use super::*;
use super::tables::{TABLE_CHROME, max_scroll_offset, scroll_budget, spec_for};
use crate::app::ports::{FsConfigWriter, SystemClock};
use crate::app::{AppPorts, Clipboard, Clock, ConfigWriter, DetailKind, Popup, StartupSettings};
use crate::clipboard::CopyOutcome;
use chrono::{DateTime, Duration as ChronoDuration, Local, TimeZone, Utc};
use qprof_core::model::{QueryRow, scroll_columns_for};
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
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn nz(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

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

#[derive(Clone, Default)]
struct RecordingClipboard {
    copied: Arc<Mutex<Vec<String>>>,
    fail_with: Option<String>,
}

impl RecordingClipboard {
    fn last(&self) -> Option<String> {
        self.copied.lock().unwrap().last().cloned()
    }

    fn count(&self) -> usize {
        self.copied.lock().unwrap().len()
    }
}

impl Clipboard for RecordingClipboard {
    fn copy(&mut self, text: &str) -> anyhow::Result<CopyOutcome> {
        if let Some(err) = &self.fail_with {
            anyhow::bail!("{err}");
        }
        self.copied.lock().unwrap().push(text.to_string());
        Ok(CopyOutcome::Native)
    }
}

#[derive(Clone)]
struct FakeClock {
    inner: Arc<Mutex<(Instant, DateTime<Utc>)>>,
}

impl FakeClock {
    fn new(utc: DateTime<Utc>) -> Self {
        Self {
            inner: Arc::new(Mutex::new((Instant::now(), utc))),
        }
    }

    fn advance(&self, delta: Duration) {
        let mut guard = self.inner.lock().unwrap();
        guard.0 += delta;
        guard.1 += ChronoDuration::from_std(delta).unwrap();
    }
}

impl Clock for FakeClock {
    fn monotonic(&self) -> Instant {
        self.inner.lock().unwrap().0
    }

    fn utc(&self) -> DateTime<Utc> {
        self.inner.lock().unwrap().1
    }

    fn local(&self) -> DateTime<Local> {
        self.inner.lock().unwrap().1.with_timezone(&Local)
    }
}

struct FailingConfigWriter {
    message: String,
}

impl ConfigWriter for FailingConfigWriter {
    fn write_settings(&mut self, _path: &Path, _settings: &config::Settings) -> anyhow::Result<PathBuf> {
        anyhow::bail!("{}", self.message)
    }

    fn write_default_settings(&mut self, _path: &Path) -> anyhow::Result<PathBuf> {
        anyhow::bail!("{}", self.message)
    }
}

struct Fixture {
    app: App,
    view: ViewState,
    clipboard: RecordingClipboard,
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
    let clipboard = RecordingClipboard::default();
    let ports = AppPorts {
        clipboard: Box::new(clipboard.clone()),
        config: Box::new(FsConfigWriter),
        clock: Box::new(SystemClock),
    };
    fixture_with_store_and_ports(db, profile, startup, ports, clipboard, |_| {})
}

fn fixture_with_store_and_ports(
    db: DbHandle,
    profile: SourceProfile,
    mut startup: StartupSettings,
    ports: AppPorts,
    clipboard: RecordingClipboard,
    init_store: impl FnOnce(&mut Store),
) -> Fixture {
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
    let mut store = Store::open(&store_path).unwrap();
    init_store(&mut store);
    startup.config_path = config_path.clone();
    let app = App::with_ports(
        Box::new(db),
        Box::new(store),
        profile,
        "synthetic demo dataset".into(),
        startup,
        ports,
    );
    Fixture {
        app,
        view: ViewState::default(),
        clipboard,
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

    // Queries tab: `y` copies SQL through the Clipboard port.
    fx.app.handle_key(key(KeyCode::Char('y')));
    assert!(fx.app.banner.text.contains("Copied query"));
    let sql = fx.clipboard.last().unwrap();
    assert!(sql.contains("SELECT"));

    // Sessions tab: `y` copies the active session statement.
    fx.app.handle_key(key(KeyCode::Char('2')));
    fx.app.handle_key(key(KeyCode::Char('y')));
    assert!(fx.app.banner.text.contains("Copied session statement"));
    assert!(!fx.clipboard.last().unwrap().trim().is_empty());

    // Saved views tab: `y` does not write to the clipboard.
    let count_before_views = fx.clipboard.count();
    fx.app.handle_key(key(KeyCode::Char('3')));
    fx.app.handle_key(key(KeyCode::Char('y')));
    assert_eq!(fx.clipboard.count(), count_before_views);
    assert!(fx.app.banner.text.contains("No query text to copy"));

    // Query detail popup: `y` copies SQL, `Y` copies full rendered panel.
    fx.app.handle_key(key(KeyCode::Char('1')));
    fx.app.handle_key(key(KeyCode::Enter));
    fx.app.handle_key(key(KeyCode::Char('y')));
    assert!(fx.app.banner.text.contains("Copied query"));
    let detail_sql = fx.clipboard.last().unwrap();
    assert!(detail_sql.contains("SELECT"));

    fx.app.handle_key(key(KeyCode::Char('Y')));
    assert!(fx.app.banner.text.contains("Copied detail text"));
    let full = fx.clipboard.last().unwrap();
    assert!(full.contains("Digest:"));
    assert!(full.contains("Query:"));
    assert!(full.len() > detail_sql.len());

    // Live EXPLAIN popup: `y` copies plan text.
    fx.app.handle_key(key(KeyCode::Char('x')));
    fx.app.handle_key(key(KeyCode::Char('y')));
    assert!(fx.app.banner.text.contains("Copied plan text"));
    assert!(fx.clipboard.last().unwrap().contains("Execution plan:"));

    // Session detail popup: `y` copies full session detail text.
    fx.app.handle_key(key(KeyCode::Esc));
    fx.app.handle_key(key(KeyCode::Esc));
    fx.app.handle_key(key(KeyCode::Char('2')));
    fx.app.handle_key(key(KeyCode::Enter));
    fx.app.handle_key(key(KeyCode::Char('y')));
    assert!(fx.app.banner.text.contains("Copied detail text"));
    assert!(!fx.clipboard.last().unwrap().trim().is_empty());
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
            refresh_secs: nz(7),
            ..Default::default()
        },
    );
    assert_eq!(fx.app.tab, Tab::Sessions);
    assert!(fx.app.sessions.loaded);
    assert_eq!(fx.app.queries.sort.column, SortColumn::MeanTime);
    assert!(!fx.app.queries.sort.desc);
    assert!(fx.app.refresh.enabled);
    assert_eq!(fx.app.refresh.interval_secs.get(), 7);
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
            refresh_secs: nz(5),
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
    assert_eq!(saved.refresh_secs.get(), 5);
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
    assert_eq!(defaults.refresh_secs.get(), 10);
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
            refresh_secs: nz(5),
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
    assert_eq!(saved.refresh_secs.get(), 5);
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
            refresh_secs: nz(5),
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
            refresh_secs: nz(5),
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
    assert_eq!(saved.refresh_secs.get(), 5);
}

#[test]
fn refresh_interval_can_be_changed_and_saved() {
    let mut fx = fixture_startup(
        SourceProfile::DEMO,
        StartupSettings {
            auto_refresh: true,
            refresh_secs: nz(10),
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
    assert_eq!(fx.app.refresh.interval_secs.get(), 4);
    assert!(fx.app.banner.text.contains("every 4s"));

    fx.app.handle_key(key(KeyCode::Char('W')));
    let saved = config::load(Some(&fx.config_path))
        .unwrap()
        .resolve(&config::Overrides::default())
        .unwrap();
    assert_eq!(saved.refresh_secs.get(), 4);
    assert!(saved.refresh_enabled);
}

#[test]
fn refresh_interval_rejects_zero_and_empty_values() {
    let mut fx = fixture_startup(
        SourceProfile::DEMO,
        StartupSettings {
            auto_refresh: false,
            refresh_secs: nz(9),
            ..Default::default()
        },
    );

    fx.app.handle_key(key(KeyCode::Char('I')));
    fx.app.handle_key(ctrl('u'));
    type_text(&mut fx.app, "0");
    fx.app.handle_key(key(KeyCode::Enter));

    assert_eq!(fx.app.refresh.interval_secs.get(), 9);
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
    assert_eq!(fx.app.refresh.interval_secs.get(), 9);
    match &fx.app.modal.active {
        Some(Popup::RefreshInterval {
            error: Some(error), ..
        }) => assert!(error.contains("whole number")),
        _ => panic!("empty input should keep the popup open with an error"),
    }

    fx.app.handle_key(key(KeyCode::Esc));
    assert!(fx.app.modal.active.is_none());
    assert_eq!(fx.app.refresh.interval_secs.get(), 9);
}

#[test]
fn refresh_interval_w_applies_and_saves() {
    let mut fx = fixture_startup(
        SourceProfile::DEMO,
        StartupSettings {
            auto_refresh: true,
            refresh_secs: nz(10),
            ..Default::default()
        },
    );

    fx.app.handle_key(key(KeyCode::Char('I')));
    fx.app.handle_key(ctrl('u'));
    type_text(&mut fx.app, "7");
    fx.app.handle_key(key(KeyCode::Char('W')));

    assert!(fx.app.modal.active.is_none());
    assert_eq!(fx.app.refresh.interval_secs.get(), 7);
    let saved = config::load(Some(&fx.config_path))
        .unwrap()
        .resolve(&config::Overrides::default())
        .unwrap();
    assert_eq!(saved.refresh_secs.get(), 7);
}

#[test]
fn refresh_interval_does_not_enable_auto_refresh() {
    let mut fx = fixture_startup(
        SourceProfile::DEMO,
        StartupSettings {
            auto_refresh: false,
            refresh_secs: nz(5),
            ..Default::default()
        },
    );

    fx.app.handle_key(key(KeyCode::Char('I')));
    fx.app.handle_key(ctrl('u'));
    type_text(&mut fx.app, "3");
    fx.app.handle_key(key(KeyCode::Enter));

    assert!(!fx.app.refresh.enabled);
    assert_eq!(fx.app.refresh.interval_secs.get(), 3);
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
fn minimum_nonzero_interval_toggles_cleanly_without_busy_loop() {
    let mut fx = fixture_startup(
        SourceProfile::DEMO,
        StartupSettings {
            auto_refresh: false,
            refresh_secs: nz(1),
            ..Default::default()
        },
    );
    assert!(!fx.app.refresh.enabled);
    assert_eq!(fx.app.refresh.interval_secs.get(), 1);
    assert!(!fx.app.tick());

    fx.app.handle_key(key(KeyCode::Char('A')));
    assert!(fx.app.refresh.enabled);
    assert!(fx.app.banner.text.contains("every 1s"));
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
    row.shared_blks_hit = Some(4_535_739);
    row.shared_blks_read = Some(618_510);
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
    let now_ts = chrono::Utc::now().timestamp();
    let seeds = qprof_db::demo::demo_seed_history(now_ts);
    let clipboard = RecordingClipboard::default();
    let ports = AppPorts {
        clipboard: Box::new(clipboard.clone()),
        config: Box::new(FsConfigWriter),
        clock: Box::new(SystemClock),
    };
    let mut fx = fixture_with_store_and_ports(
        DbHandle::inline(Box::new(DemoSource::new())),
        SourceProfile::DEMO,
        StartupSettings {
            auto_refresh: false,
            ..Default::default()
        },
        ports,
        clipboard,
        |store| {
            let tid = store
                .ensure_target("demo", None, "synthetic demo dataset", now_ts)
                .unwrap();
            store.seed_demo(tid, &seeds, now_ts).unwrap();
        },
    );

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

#[test]
fn fake_clock_drives_tick_and_rate_window_without_sleeping() {
    let clock = FakeClock::new(Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap());
    let clipboard = RecordingClipboard::default();
    let ports = AppPorts {
        clipboard: Box::new(clipboard.clone()),
        config: Box::new(FsConfigWriter),
        clock: Box::new(clock.clone()),
    };
    let mut fx = fixture_with_store_and_ports(
        DbHandle::inline(Box::new(DemoSource::new())),
        SourceProfile::DEMO,
        StartupSettings {
            auto_refresh: true,
            refresh_secs: nz(5),
            ..Default::default()
        },
        ports,
        clipboard,
        |_| {},
    );

    assert!(fx.app.queries.rate_window.is_none());
    clock.advance(Duration::from_secs(4));
    assert!(!fx.app.tick(), "4s < 5s interval must not trigger refresh");

    clock.advance(Duration::from_secs(1));
    assert!(fx.app.tick(), "5s elapsed must trigger deterministic refresh");
    assert_eq!(fx.app.queries.rate_window, Some(Duration::from_secs(5)));
}

#[test]
fn config_writer_and_clipboard_ports_surface_errors_without_os_io() {
    let failing_clip = RecordingClipboard {
        copied: Arc::new(Mutex::new(Vec::new())),
        fail_with: Some("simulated clipboard failure".into()),
    };
    let ports = AppPorts {
        clipboard: Box::new(failing_clip.clone()),
        config: Box::new(FailingConfigWriter {
            message: "read-only filesystem".into(),
        }),
        clock: Box::new(SystemClock),
    };
    let mut fx = fixture_with_store_and_ports(
        DbHandle::inline(Box::new(DemoSource::new())),
        SourceProfile::DEMO,
        StartupSettings {
            auto_refresh: false,
            ..Default::default()
        },
        ports,
        failing_clip,
        |_| {},
    );

    fx.app.handle_key(key(KeyCode::Char('y')));
    assert!(fx.app.banner.is_error);
    assert!(fx.app.banner.text.contains("simulated clipboard failure"));

    fx.app.handle_key(key(KeyCode::Char('W')));
    match &fx.app.modal.active {
        Some(Popup::Error { title, body }) => {
            assert_eq!(title, "Could not save settings");
            assert!(body.contains("read-only filesystem"));
        }
        other => panic!("expected error popup from ConfigWriter failure, got {other:?}"),
    }
}
