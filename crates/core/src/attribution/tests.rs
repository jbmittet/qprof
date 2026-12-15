use super::*;
use crate::model::{PlanCostBasis, PlanCostSource};

fn node(
    id: usize,
    kind: PlanNodeKind,
    relation: Option<&str>,
    alias: Option<&str>,
    percent: f64,
    conditions: &[&str],
) -> PlanNode {
    PlanNode {
        id,
        label: format!("{kind:?} {relation:?}"),
        kind,
        relation: relation.map(str::to_string),
        alias: alias.map(str::to_string),
        conditions: conditions.iter().map(|value| value.to_string()).collect(),
        percent: Some(percent),
        self_cost: Some(percent),
        inclusive_cost: Some(percent),
        ..Default::default()
    }
}

fn typed_node(
    id: usize,
    depth: usize,
    node_type: &str,
    relation: Option<&str>,
    percent: f64,
    conditions: &[&str],
) -> PlanNode {
    let label = match relation {
        Some(relation) => format!("{node_type} on {relation}"),
        None => node_type.to_string(),
    };
    PlanNode {
        id,
        depth,
        label,
        kind: PlanNodeKind::from_type(node_type),
        relation: relation.map(str::to_string),
        node_type: Some(node_type.to_string()),
        conditions: conditions.iter().map(|value| value.to_string()).collect(),
        percent: Some(percent),
        self_cost: Some(percent),
        inclusive_cost: Some(percent),
        ..Default::default()
    }
}

fn report(nodes: Vec<PlanNode>) -> PlanReport {
    PlanReport {
        cost_basis: Some(PlanCostBasis {
            source: PlanCostSource::PostgresJson,
            total_cost: 100.0,
        }),
        nodes,
        ..Default::default()
    }
}

const QUERY: &str = "SELECT o.id, c.name FROM shop.orders o JOIN shop.customers c \
                     ON c.id = o.customer_id WHERE o.created_at > ? \
                     ORDER BY o.created_at DESC LIMIT 10";

#[test]
fn scans_tables_and_top_level_clauses() {
    let scan = scan_query(QUERY);
    assert_eq!(scan.tables.len(), 2);
    assert_eq!(scan.tables[0].qualified, "shop.orders");
    assert_eq!(scan.tables[0].alias.as_deref(), Some("o"));
    assert_eq!(scan.tables[1].alias.as_deref(), Some("c"));
    assert!(scan.clauses.iter().any(|c| c.kind == ClauseKind::JoinOn));
    assert!(scan.clauses.iter().any(|c| c.kind == ClauseKind::Where));
    assert!(scan.clauses.iter().any(|c| c.kind == ClauseKind::OrderBy));
    assert!(scan.clauses.iter().any(|c| c.kind == ClauseKind::Limit));
}

#[test]
fn attributes_tables_and_clauses_to_nodes() {
    let report = report(vec![
        node(
            0,
            PlanNodeKind::Scan,
            Some("shop.orders"),
            Some("o"),
            55.0,
            &["o.created_at > 1"],
        ),
        node(
            1,
            PlanNodeKind::Scan,
            Some("shop.customers"),
            Some("c"),
            20.0,
            &[],
        ),
        node(
            2,
            PlanNodeKind::Join,
            None,
            None,
            12.0,
            &["o.customer_id = c.id"],
        ),
        node(3, PlanNodeKind::Sort, None, None, 8.0, &[]),
        node(4, PlanNodeKind::Limit, None, None, 5.0, &[]),
    ]);
    let attr = attribute_query(QUERY, &report).unwrap();
    assert!(!attr.regions.is_empty());
    assert!(
        attr.entries
            .iter()
            .any(|entry| entry.label.contains("shop.orders"))
    );
    assert!(
        attr.entries
            .iter()
            .any(|entry| entry.label.starts_with("JOIN"))
    );
    assert!(
        attr.entries
            .iter()
            .any(|entry| entry.label.starts_with("WHERE"))
    );
    assert!(
        attr.entries
            .iter()
            .any(|entry| entry.label.starts_with("ORDER BY"))
    );
    assert!(
        attr.entries
            .iter()
            .any(|entry| entry.label.starts_with("LIMIT"))
    );
    assert!(attr.regions.iter().any(|region| {
        &QUERY[region.span.start..region.span.end] == "o"
            && region.priority == RegionPriority::Table
    }));
    let plain = plain_query_lines(QUERY);
    let segments = query_segments(QUERY, &attr);
    assert_eq!(plain.len(), segments.len());
    let text: String = segments
        .iter()
        .flatten()
        .map(|segment| segment.text.as_str())
        .collect();
    assert_eq!(text, QUERY);
}

#[test]
fn bitmap_table_uses_index_step_and_where_uses_heap_step() {
    const DELETE: &str = "DELETE FROM sessions.session_store WHERE expires_at < ?";
    let report = report(vec![
        typed_node(0, 0, "Delete", None, 13.0, &[]),
        typed_node(
            1,
            1,
            "Bitmap Heap Scan",
            Some("sessions.session_store"),
            65.2,
            &["expires_at < 1"],
        ),
        typed_node(
            2,
            2,
            "Bitmap Index Scan",
            Some("sessions.session_store"),
            21.7,
            &[],
        ),
    ]);
    let attr = attribute_query(DELETE, &report).unwrap();

    let steps: Vec<(usize, &str)> = attr
        .steps
        .iter()
        .map(|step| (step.number, step.short_label.as_str()))
        .collect();
    assert_eq!(steps, vec![(1, "Delete"), (2, "Heap"), (3, "Index")]);

    let table = attr
        .entries
        .iter()
        .find(|entry| entry.label.starts_with("sessions.session_store"))
        .expect("table entry");
    assert_eq!(table.primary_step, Some(3));
    assert!(table.total_percent);
    assert!((table.percent - 86.9).abs() < 0.01);
    assert_eq!(
        table
            .steps
            .iter()
            .map(|step| step.number)
            .collect::<Vec<_>>(),
        vec![2, 3]
    );

    let where_entry = attr
        .entries
        .iter()
        .find(|entry| entry.label.starts_with("WHERE"))
        .expect("WHERE entry");
    assert_eq!(where_entry.primary_step, Some(2));
    assert!(!where_entry.total_percent);
    assert_eq!(
        where_entry
            .steps
            .iter()
            .map(|step| step.number)
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert!(where_entry.associated);

    let table_region = attr
        .regions
        .iter()
        .find(|region| &DELETE[region.span.start..region.span.end] == "sessions.session_store")
        .expect("table region");
    assert_eq!(table_region.primary_step, Some(3));
    let where_region = attr
        .regions
        .iter()
        .find(|region| DELETE[region.span.start..region.span.end].starts_with("WHERE"))
        .expect("WHERE region");
    assert_eq!(where_region.primary_step, Some(2));

    let lines = query_segments(DELETE, &attr);
    let spans: Vec<&Segment> = lines.iter().flatten().collect();
    let table_span = spans
        .iter()
        .find(|span| span.text == "sessions.session_store")
        .expect("tagged table segment");
    let where_span = spans
        .iter()
        .find(|span| span.text.contains("expires_at"))
        .expect("tagged WHERE segment");
    assert_eq!(table_span.step, Some(3));
    assert_eq!(where_span.step, Some(2));

    let text: String = spans.iter().map(|span| span.text.as_str()).collect();
    assert_eq!(text, DELETE);
}

#[test]
fn handles_quoted_identifiers_and_cte_tables() {
    let query = "WITH recent AS (SELECT * FROM sales.orders WHERE created_at > ?) \
                 SELECT * FROM recent JOIN sales.lines ON lines.order_id = recent.id";
    let scan = scan_query(query);
    assert!(
        scan.tables
            .iter()
            .any(|table| table.name == "orders" && !table.is_cte)
    );
    assert!(
        scan.tables
            .iter()
            .any(|table| table.name == "recent" && table.is_cte)
    );
    assert!(scan.tables.iter().any(|table| table.name == "lines"));
    assert_eq!(
        scan.clauses
            .iter()
            .filter(|clause| clause.kind == ClauseKind::Where)
            .count(),
        0,
        "CTE WHERE is below top level"
    );

    let quoted = scan_query("SELECT * FROM \"shop\".\"orders\" AS o");
    assert_eq!(quoted.tables[0].qualified, "shop.orders");
    assert_eq!(quoted.tables[0].alias.as_deref(), Some("o"));

    let unicode = scan_query("SELECT * FROM café WHERE nom = 'é'");
    assert_eq!(unicode.tables[0].qualified, "café");
    assert!(
        unicode
            .clauses
            .iter()
            .any(|clause| clause.kind == ClauseKind::Where)
    );
}

#[test]
fn no_cost_basis_has_no_attribution() {
    let report = PlanReport::default();
    assert!(attribute_query(QUERY, &report).is_none());
}
