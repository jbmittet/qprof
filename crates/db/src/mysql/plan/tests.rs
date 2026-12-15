use super::*;
use crate::plan_common::MAX_PLAN_LINES;

#[test]
fn mysql_plan_report_warns_on_full_scan() {
    let columns = vec![
        "id".to_string(),
        "table".to_string(),
        "type".to_string(),
        "possible_keys".to_string(),
        "key".to_string(),
        "rows".to_string(),
        "Extra".to_string(),
    ];
    let rows = vec![vec![
        Some("1".into()),
        Some("orders".into()),
        Some("ALL".into()),
        Some("idx_created".into()),
        None,
        Some("120000".into()),
        Some("Using where; Using filesort".into()),
    ]];
    let report = mysql_plan_report(&columns, &rows);
    assert!(report.cost_basis.is_none());
    assert!(report.nodes.is_empty());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("Full table scan"))
    );
    assert!(report.warnings.iter().any(|w| w.contains("No index")));
    assert!(report.warnings.iter().any(|w| w.contains("filesort")));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("Large estimated"))
    );
}

#[test]
fn mysql_tree_reports_self_cost_and_handles_transparent_nodes() {
    let output = "\
-> Nested loop inner join  (cost=1.15 rows=2)
    -> Index scan on t2 using PRIMARY  (cost=0.45 rows=2)
    -> Single-row index lookup on t1 using PRIMARY (i=t2.i)  (cost=0.30 rows=1)
";
    let report = mysql_tree_plan_report(output).unwrap();
    let basis = report.cost_basis.as_ref().unwrap();
    assert_eq!(basis.source, PlanCostSource::MySqlTree);
    assert!((basis.total_cost - 1.15).abs() < 0.001);
    let hotspots = report.hotspots(3);
    assert_eq!(hotspots.len(), 3);
    assert!(
        hotspots
            .iter()
            .any(|node| node.label.contains("Index scan on t2"))
    );
    let root = report
        .nodes
        .iter()
        .find(|node| node.label.starts_with("Nested loop"))
        .unwrap();
    assert!((root.self_cost.unwrap() - 0.40).abs() < 0.001);

    let transparent = "\
-> Root  (cost=10)
    -> Wrapper
        -> Child  (cost=6)
";
    let report = mysql_tree_plan_report(transparent).unwrap();
    let root = &report.nodes[0];
    assert_eq!(root.self_cost, Some(4.0));
    assert!(
        report
            .nodes
            .iter()
            .all(|node| node.percent.is_some() || node.self_cost.is_none())
    );
}

#[test]
fn mysql_tree_warns_about_scans_and_large_rows() {
    let report = mysql_tree_plan_report(
        "-> Table scan on `orders`  (cost=10.0 rows=200000)\n\
         -> Table scan on <derived2>  (cost=1.0 rows=20)\n",
    )
    .unwrap();
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("Full table scan on orders"))
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("Large estimated row count"))
    );
    assert!(
        !report
            .warnings
            .iter()
            .any(|warning| warning.contains("<derived2>"))
    );
}

#[test]
fn mysql_json_reads_cost_info_and_derived_overhead() {
    let json = r#"{
      "query_block": {
        "select_id": 1,
        "cost_info": {"query_cost": "100.00"},
        "nested_loop": [
          {"table": {
            "table_name": "orders",
            "access_type": "ALL",
            "rows_examined_per_scan": 200000,
            "possible_keys": ["idx_status"],
            "cost_info": {"read_cost": "70.00", "eval_cost": "10.00"}
          }},
          {"table": {
            "table_name": "customers",
            "access_type": "eq_ref",
            "key": "PRIMARY",
            "rows_examined_per_scan": 1,
            "cost_info": {"read_cost": "10.00", "eval_cost": "2.00"}
          }}
        ]
      }
    }"#;
    let report = mysql_json_plan_report(json).unwrap();
    let basis = report.cost_basis.as_ref().unwrap();
    assert_eq!(basis.source, PlanCostSource::MySqlJson);
    assert!((basis.total_cost - 100.0).abs() < 0.01);
    let orders = report
        .nodes
        .iter()
        .find(|node| node.label.contains("orders"))
        .unwrap();
    assert!((orders.percent.unwrap() - 80.0).abs() < 0.01);
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("Full table scan on orders"))
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("No index chosen for orders"))
    );
    assert!(
        report
            .nodes
            .iter()
            .any(|node| node.label.contains("Unattributed"))
    );
}

#[test]
fn mysql_json_reads_mariadb_cost_and_rejects_bad_json() {
    let report = mysql_json_plan_report(
        r#"{"query_block":{"select_id":1,"cost":50.0,"table":{"table_name":"t","access_type":"ALL","rows":10,"cost":50.0}}}"#,
    )
    .unwrap();
    let basis = report.cost_basis.as_ref().unwrap();
    assert!((basis.total_cost - 50.0).abs() < 0.01);
    assert_eq!(report.hotspots(1)[0].percent, Some(100.0));
    assert!(mysql_json_plan_report("not json").is_err());
    assert!(mysql_json_plan_report(r#"{"unexpected":true}"#).is_err());
}

#[test]
fn mysql_json_traverses_block_nested_loop_and_union() {
    let json = r#"{
      "query_block": {
        "select_id": 1,
        "cost": 100.0,
        "block-nl-join": {
          "table": {"table_name": "outer_t", "access_type": "ALL", "cost": 60.0}
        },
        "union_result": {
          "query_specifications": [{
            "query_block": {
              "select_id": 2,
              "cost": 40.0,
              "table": {"table_name": "inner_t", "access_type": "index", "cost": 40.0}
            }
          }]
        }
      }
    }"#;
    let report = mysql_json_plan_report(json).unwrap();
    assert!(
        report
            .nodes
            .iter()
            .any(|node| node.label.contains("outer_t"))
    );
    assert!(
        report
            .nodes
            .iter()
            .any(|node| node.label.contains("inner_t"))
    );
    assert!(report.cost_basis.is_some());
}

#[test]
fn plan_line_cap_keeps_hotspots_and_clears_late_indexes() {
    let mut output = String::new();
    for index in 0..500 {
        output.push_str(&format!("-> Node {index}  (cost=1 rows=1)\n"));
    }
    let report = mysql_tree_plan_report(&output).unwrap();
    assert_eq!(report.lines.len(), MAX_PLAN_LINES + 1);
    assert!(
        report
            .lines
            .last()
            .unwrap()
            .contains("plan line(s) omitted")
    );
    assert!(report.nodes[450].line_index.is_none());
    assert!(!report.hotspots(1).is_empty());
}

#[test]
fn mysql_json_signature_ignores_costs_rows_and_literals_but_tracks_structure() {
    let base = r#"{
      "query_block": {
        "select_id": 1,
        "cost_info": {"query_cost": "100.00"},
        "nested_loop": [
          {"table": {
            "table_name": "orders",
            "access_type": "ALL",
            "rows_examined_per_scan": 50000,
            "filtered": "10.00",
            "attached_condition": "(`orders`.`status` = 'pending')",
            "cost_info": {"read_cost": "70.00", "eval_cost": "10.00"}
          }},
          {"table": {
            "table_name": "customers",
            "access_type": "eq_ref",
            "key": "PRIMARY",
            "used_key_parts": ["id"],
            "rows_examined_per_scan": 1,
            "cost_info": {"read_cost": "10.00", "eval_cost": "2.00"}
          }}
        ]
      }
    }"#;
    let same_structure_different_estimates = r#"{
      "query_block": {
        "select_id": 1,
        "cost_info": {"query_cost": "987654.32"},
        "nested_loop": [
          {"table": {
            "table_name": "orders",
            "access_type": "ALL",
            "rows_examined_per_scan": 999999,
            "filtered": "42.50",
            "attached_condition": "(`orders`.`status` = 'shipped')",
            "cost_info": {"read_cost": "999.00", "eval_cost": "888.00"}
          }},
          {"table": {
            "table_name": "customers",
            "access_type": "eq_ref",
            "key": "PRIMARY",
            "used_key_parts": ["id"],
            "rows_examined_per_scan": 5,
            "cost_info": {"read_cost": "55.00", "eval_cost": "9.00"}
          }}
        ]
      }
    }"#;
    let indexed = r#"{
      "query_block": {
        "select_id": 1,
        "nested_loop": [
          {"table": {
            "table_name": "orders",
            "access_type": "ref",
            "key": "idx_orders_status",
            "used_key_parts": ["status"]
          }},
          {"table": {
            "table_name": "customers",
            "access_type": "eq_ref",
            "key": "PRIMARY",
            "used_key_parts": ["id"]
          }}
        ]
      }
    }"#;

    let s1 = mysql_json_plan_signature(base).unwrap();
    let s2 = mysql_json_plan_signature(same_structure_different_estimates).unwrap();
    let s3 = mysql_json_plan_signature(indexed).unwrap();
    assert_eq!(s1.hash(), s2.hash());
    assert_ne!(s1.hash(), s3.hash());
    let diffs = qprof_core::history::diff_signatures(&s1, &s3);
    assert!(diffs.iter().any(|d| d.contains("orders: ALL → ref (idx_orders_status")));
}
