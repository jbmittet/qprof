use super::*;
use crate::model::Metrics;
use std::collections::BTreeSet;

fn mysql_raw(at: i64, calls: u64, time_ms: f64, exam: u64, sent: u64, no_idx: u64) -> RawCounters {
    RawCounters {
        captured_at: at,
        calls,
        total_time_ms: time_ms,
        rows_examined: Some(exam),
        rows_sent: Some(sent),
        no_index_used: Some(no_idx),
        tmp_disk_tables: Some(0),
        sort_merge_passes: Some(0),
        ..Default::default()
    }
}

#[test]
fn sha256_matches_standard_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn diff_counters_distinguishes_active_idle_and_reset() {
    let a = mysql_raw(100, 10, 100.0, 50_000, 500, 10);
    let b = mysql_raw(130, 20, 220.0, 100_000, 1_000, 20);
    let DeltaOutcome::Active(delta) = diff_counters(&a, &b) else {
        panic!("expected active delta");
    };
    assert_eq!(delta.calls, 10);
    assert!((delta.mean_latency_ms() - 12.0).abs() < 1e-6);
    assert_eq!(delta.rows_examined, Some(50_000));
    assert_eq!(delta.elapsed_secs, 30.0);

    assert_eq!(diff_counters(&b, &b), DeltaOutcome::Idle);

    let restarted = mysql_raw(160, 2, 10.0, 24, 2, 0);
    assert_eq!(diff_counters(&b, &restarted), DeltaOutcome::Reset);
}

#[test]
fn steady_state_deltas_coalesce_and_real_changes_split() {
    let d1 = CounterDelta {
        elapsed_secs: 30.0,
        calls: 100,
        time_ms: 12_000.0, // 120 ms/call
        rows_examined: Some(5_000_000), // 50k/call
        rows_sent: Some(1_000),
        no_index_used: Some(100),
        tmp_disk_tables: Some(0),
        sort_merge_passes: Some(0),
        ..Default::default()
    };
    let mut seg = MetricSegment::from_delta(1_000, 1_030, &d1);

    // Similar interval (+5% latency, +4% rows): should merge into exact weighted mean.
    let d2 = CounterDelta {
        elapsed_secs: 30.0,
        calls: 100,
        time_ms: 12_600.0, // 126 ms/call
        rows_examined: Some(5_200_000), // 52k/call
        rows_sent: Some(1_000),
        no_index_used: Some(100),
        tmp_disk_tables: Some(0),
        sort_merge_passes: Some(0),
        ..Default::default()
    };
    assert!(should_merge_segment(&seg, &d2, 1_060, false));
    seg.merge_delta(&d2, 1_060);
    let active = seg.active().expect("active segment");
    assert_eq!(active.sample_count, 2);
    assert_eq!(active.calls, 200);
    assert!((seg.mean_latency_ms().unwrap() - 123.0).abs() < 1e-6);
    assert!((seg.rows_examined_per_call().unwrap() - 51_000.0).abs() < 1e-6);

    // After adding an index: latency drops to 2 ms, rows/call drops to 12.
    let improved = CounterDelta {
        elapsed_secs: 30.0,
        calls: 100,
        time_ms: 200.0,
        rows_examined: Some(1_200),
        rows_sent: Some(1_000),
        no_index_used: Some(0),
        tmp_disk_tables: Some(0),
        sort_merge_passes: Some(0),
        ..Default::default()
    };
    assert!(!should_merge_segment(&seg, &improved, 1_090, false));

    // Plan change forces a split even if metrics haven't shifted yet.
    assert!(!should_merge_segment(&seg, &d2, 1_090, true));

    // Long gap (> 30 min) also forces a split.
    assert!(!should_merge_segment(
        &seg,
        &d2,
        1_060 + MAX_COALESCE_GAP_SECS + 1,
        false
    ));
}

#[test]
fn anchor_prevents_gradual_drift_from_merging_forever() {
    let base = CounterDelta {
        elapsed_secs: 30.0,
        calls: 100,
        time_ms: 10_000.0, // 100 ms
        ..Default::default()
    };
    let mut seg = MetricSegment::from_delta(1_000, 1_030, &base);
    // Step up +15% (115 ms): still within 20% of running mean and 25% of anchor (100 ms).
    let step1 = CounterDelta {
        elapsed_secs: 30.0,
        calls: 100,
        time_ms: 11_500.0,
        ..Default::default()
    };
    assert!(should_merge_segment(&seg, &step1, 1_060, false));
    seg.merge_delta(&step1, 1_060);

    // Step up again to 132 ms: within ~23% of running mean 107.5, >25% of anchor 100 -> splits!
    let step2 = CounterDelta {
        elapsed_secs: 30.0,
        calls: 100,
        time_ms: 13_200.0,
        ..Default::default()
    };
    assert!(!should_merge_segment(&seg, &step2, 1_090, false));
}

#[test]
fn plan_signature_hashes_structure_and_diffs_meaningfully() {
    let old = PlanSignature {
        steps: vec![
            PlanStep {
                depth: 0,
                op: "nested_loop".into(),
                table: None,
                access: None,
                index: None,
                key_parts: vec![],
                flags: BTreeSet::from(["filesort".into()]),
            },
            PlanStep {
                depth: 1,
                op: "table".into(),
                table: Some("orders".into()),
                access: Some("ALL".into()),
                index: None,
                key_parts: vec![],
                flags: BTreeSet::new(),
            },
            PlanStep {
                depth: 1,
                op: "table".into(),
                table: Some("customers".into()),
                access: Some("eq_ref".into()),
                index: Some("PRIMARY".into()),
                key_parts: vec!["id".into()],
                flags: BTreeSet::new(),
            },
        ],
    };
    let new = PlanSignature {
        steps: vec![
            PlanStep {
                depth: 0,
                op: "nested_loop".into(),
                table: None,
                access: None,
                index: None,
                key_parts: vec![],
                flags: BTreeSet::new(),
            },
            PlanStep {
                depth: 1,
                op: "table".into(),
                table: Some("orders".into()),
                access: Some("range".into()),
                index: Some("idx_orders_created".into()),
                key_parts: vec!["created_at".into()],
                flags: BTreeSet::new(),
            },
            PlanStep {
                depth: 1,
                op: "table".into(),
                table: Some("customers".into()),
                access: Some("eq_ref".into()),
                index: Some("PRIMARY".into()),
                key_parts: vec!["id".into()],
                flags: BTreeSet::new(),
            },
        ],
    };

    assert_ne!(old.hash(), new.hash());
    let diffs = diff_signatures(&old, &new);
    assert!(diffs.iter().any(|d| d.contains("orders: ALL → range (idx_orders_created")));
    assert!(diffs.iter().any(|d| d == "- filesort"));
}

#[test]
fn before_after_summary_highlights_improvement() {
    let before = MetricSegment::from_delta(
        1_000,
        2_000,
        &CounterDelta {
            elapsed_secs: 1_000.0,
            calls: 100,
            time_ms: 14_500.0,
            rows_examined: Some(5_000_000),
            rows_sent: Some(1_000),
            ..Default::default()
        },
    );
    let after = MetricSegment::from_delta(
        2_100,
        3_100,
        &CounterDelta {
            elapsed_secs: 1_000.0,
            calls: 100,
            time_ms: 180.0,
            rows_examined: Some(1_200),
            rows_sent: Some(1_000),
            ..Default::default()
        },
    );
    let summary = before_after_summary(&[before, after], 2_050, Metrics::MYSQL).unwrap();
    assert!(summary.contains("145.0 ms → 1.80 ms"), "{summary}");
    assert!(summary.contains("50.0K → 12"), "{summary}");
}

#[test]
fn segment_does_not_merge_when_optional_counter_presence_differs() {
    let open = MetricSegment::from_delta(
        1_000,
        1_030,
        &CounterDelta {
            elapsed_secs: 30.0,
            calls: 10,
            time_ms: 100.0,
            rows_examined: Some(1_000),
            ..Default::default()
        },
    );
    let missing_counter = CounterDelta {
        elapsed_secs: 30.0,
        calls: 100,
        time_ms: 1_000.0,
        rows_examined: None,
        ..Default::default()
    };
    assert!(!should_merge_segment(&open, &missing_counter, 1_060, false));
}

#[test]
fn plan_signature_avoids_delimiter_collisions() {
    let sig_a = PlanSignature {
        steps: vec![PlanStep {
            depth: 0,
            op: "Seq Scan".into(),
            table: Some("a|b".into()),
            access: Some("c".into()),
            index: None,
            key_parts: Vec::new(),
            flags: BTreeSet::new(),
        }],
    };
    let sig_b = PlanSignature {
        steps: vec![PlanStep {
            depth: 0,
            op: "Seq Scan".into(),
            table: Some("a".into()),
            access: Some("b|c".into()),
            index: None,
            key_parts: Vec::new(),
            flags: BTreeSet::new(),
        }],
    };
    assert_ne!(sig_a.canonical_text(), sig_b.canonical_text());
    assert_ne!(sig_a.hash(), sig_b.hash());

    // Reordered flags produce equal PlanSignatures and identical hashes.
    let flags_a: PlanStep = serde_json::from_str(
        r#"{"depth":0,"op":"table","flags":["temporary_table","filesort","filesort"]}"#,
    )
    .unwrap();
    let flags_b: PlanStep = serde_json::from_str(
        r#"{"depth":0,"op":"table","flags":["filesort","temporary_table"]}"#,
    )
    .unwrap();
    assert_eq!(flags_a, flags_b);
    assert_eq!(
        PlanSignature {
            steps: vec![flags_a]
        }
        .hash(),
        PlanSignature {
            steps: vec![flags_b]
        }
        .hash()
    );
}

#[test]
fn diff_counters_treats_non_finite_time_as_reset() {
    let prev = RawCounters {
        captured_at: 100,
        calls: 10,
        total_time_ms: 50.0,
        ..Default::default()
    };
    let curr = RawCounters {
        captured_at: 110,
        calls: 15,
        total_time_ms: f64::NAN,
        ..Default::default()
    };
    assert!(matches!(diff_counters(&prev, &curr), DeltaOutcome::Reset));
}

#[test]
fn before_after_summary_shows_pg_blocks_under_metrics_all() {
    let before = MetricSegment::from_delta(
        1_000,
        2_000,
        &CounterDelta {
            elapsed_secs: 1_000.0,
            calls: 100,
            time_ms: 5_000.0,
            shared_blks_hit: Some(9_000),
            shared_blks_read: Some(1_000),
            ..Default::default()
        },
    );
    let after = MetricSegment::from_delta(
        2_100,
        3_100,
        &CounterDelta {
            elapsed_secs: 1_000.0,
            calls: 100,
            time_ms: 500.0,
            shared_blks_hit: Some(900),
            shared_blks_read: Some(100),
            ..Default::default()
        },
    );
    let summary = before_after_summary(&[before, after], 2_050, Metrics::ALL).unwrap();
    assert!(summary.contains("blks/call"), "{summary}");
}
