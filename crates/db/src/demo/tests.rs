use super::*;
use super::schemas::GB;

#[test]
fn demo_schemas_are_positionally_aligned() {
    let mut source = DemoSource::new();
    let schemas = source
        .fetch_table_schemas(
            &["shop.orders".into(), "shop.customers".into()],
            Some("shop"),
        )
        .unwrap();
    assert_eq!(schemas.len(), 2);
    assert_eq!(schemas[0].qualified_name(), "shop.orders");
    assert_eq!(schemas[1].qualified_name(), "shop.customers");
    assert!(schemas[0].columns.iter().any(|c| c.name == "customer_id"));
    assert!(schemas[0].indexes.iter().any(|i| i.name == "PRIMARY"));
    assert!(schemas[1].indexes.iter().any(|i| i.unique));
}

#[test]
fn demo_explain_accepts_select_and_rejects_ddl() {
    let mut source = DemoSource::new();
    let rows = source.fetch_queries().unwrap().rows;
    let select = rows
        .iter()
        .find(|r| r.query.starts_with("SELECT"))
        .cloned()
        .unwrap();
    let report = source.explain_query(&select).unwrap();
    assert!(!report.lines.is_empty());
    assert!(report.note.as_deref().unwrap().contains("Demo plan"));
    assert!(report.cost_basis.is_some());
    assert!(
        report.nodes.len() >= 4,
        "short demo plans should have several cost nodes: {:?}",
        report.lines
    );
    assert!(report.hotspots(4).len() >= 4);

    let alter = rows
        .iter()
        .find(|r| r.query.starts_with("ALTER"))
        .cloned()
        .unwrap();
    assert!(source.explain_query(&alter).is_err());
}

#[test]
fn long_demo_plan_has_estimated_cost_breakdown() {
    let mut source = DemoSource::new();
    let rows = source.fetch_queries().unwrap().rows;
    let long = rows
        .iter()
        .find(|row| row.query.contains("warehouse.fact_sales"))
        .cloned()
        .unwrap();
    let report = source.explain_query(&long).unwrap();
    assert!(report.lines.len() > 80);
    assert!(report.cost_basis.is_some());
    assert!(report.hotspots(5).len() >= 2);
    assert!(
        report
            .nodes
            .iter()
            .filter(|node| node.percent.is_some())
            .count()
            > 10
    );
    assert!(
        report
            .hotspots(3)
            .iter()
            .all(|node| node.label.contains("Scan on")),
        "table scans should be the demo's top cost contributors"
    );
    assert!(report.note.as_deref().unwrap().contains("Demo plan"));
}

#[test]
fn demo_has_large_tables_and_large_indexes() {
    let mut source = DemoSource::new();
    let schemas = source
        .fetch_table_schemas(
            &[
                "analytics.events".into(),
                "logs.http_requests".into(),
                "search.documents".into(),
            ],
            None,
        )
        .unwrap();
    let events = &schemas[0];
    assert!(events.row_estimate.unwrap() > 1_000_000_000);
    assert!(events.size_bytes.unwrap() > 500 * GB);
    assert!(events.columns.len() >= 6);
    assert!(
        events
            .indexes
            .iter()
            .any(|i| i.size_bytes.unwrap_or(0) > 100 * GB && i.columns.len() >= 3),
        "expected a large composite index: {:?}",
        events.indexes
    );
    assert!(schemas[1].row_estimate.unwrap() > 2_000_000_000);
    assert!(
        schemas[1]
            .indexes
            .iter()
            .any(|i| i.size_bytes.unwrap_or(0) > 200 * GB)
    );
    assert!(
        schemas[2]
            .indexes
            .iter()
            .any(|i| i.kind.as_deref() == Some("FULLTEXT"))
    );
}

#[test]
fn demo_plan_filter_reflects_the_query() {
    let mut source = DemoSource::new();
    let rows = source.fetch_queries().unwrap().rows;
    let payments = rows
        .iter()
        .find(|r| r.query.contains("payments.charges"))
        .cloned()
        .unwrap();
    let report = source.explain_query(&payments).unwrap();
    assert!(
        report.lines.iter().any(|l| l.contains("customer_id = 1")),
        "synthetic Filter should be derived from the real WHERE clause: {:?}",
        report.lines
    );
    assert!(
        !report.warnings.iter().any(|w| w.contains("function call")),
        "plain equality predicates must not produce a function warning: {:?}",
        report.warnings
    );
}

#[test]
fn demo_counters_never_decrease_and_some_grow() {
    let mut source = DemoSource::new();
    let first = source.fetch_queries().unwrap().rows;
    std::thread::sleep(std::time::Duration::from_millis(400));
    let second = source.fetch_queries().unwrap().rows;
    assert_eq!(first.len(), second.len());
    for (a, b) in first.iter().zip(&second) {
        assert_eq!(a.digest, b.digest);
        assert!(b.calls >= a.calls && b.total_time_ms >= a.total_time_ms);
    }
    assert!(second.iter().zip(&first).any(|(b, a)| b.calls > a.calls));
}

#[test]
fn demo_explain_for_history_rejects_dml_and_sets_demo_source() {
    let mut source = DemoSource::new();
    let dml = QueryRow {
        digest: "dml".into(),
        query: "DELETE FROM orders WHERE id = ?".into(),
        ..Default::default()
    };
    assert!(source.explain_for_history(&dml).is_err());

    let select = QueryRow {
        digest: "sel".into(),
        query: "SELECT id FROM orders WHERE id = ?".into(),
        ..Default::default()
    };
    let report = source.explain_for_history(&select).unwrap();
    assert_eq!(report.plan_source, PlanSource::Demo);
}

#[test]
fn demo_plan_uses_lexer_aware_clause_scanning() {
    let mut source = DemoSource::new();
    let row = QueryRow {
        digest: "lit".into(),
        query: "SELECT 'WHERE fake = 1' AS note, status, COUNT(*) FROM shop.orders WHERE customer_id = $1 GROUP BY status ORDER BY status LIMIT 10".into(),
        tables: vec!["shop.orders".into()],
        rows_examined: Some(500),
        ..Default::default()
    };
    let report = source.explain_query(&row).unwrap();
    assert!(
        report.lines.iter().any(|l| l.contains("customer_id = NULL")),
        "expected real WHERE predicate, not string literal: {:?}",
        report.lines
    );
    assert!(
        !report.lines.iter().any(|l| l.contains("fake = 1")),
        "WHERE inside string literal must be ignored: {:?}",
        report.lines
    );
    assert!(report.lines.iter().any(|l| l.contains("Aggregate")));
    assert!(report.lines.iter().any(|l| l.contains("Sort")));
    assert!(report.lines.iter().any(|l| l.contains("Limit")));
}

#[test]
fn demo_source_respects_max_rows_and_sets_truncated() {
    let mut full = DemoSource::with_max_rows(100);
    let all = full.fetch_queries().unwrap();
    assert!(!all.truncated);
    assert!(all.rows.len() > 2);

    let mut capped = DemoSource::with_max_rows(2);
    let batch = capped.fetch_queries().unwrap();
    assert!(batch.truncated);
    assert_eq!(batch.rows.len(), 2);
    assert!(batch.rows[0].total_time_ms >= batch.rows[1].total_time_ms);
}
