use super::*;

#[test]
fn table_filter_is_flexible() {
    let f = FilterSet {
        table: "orders".into(),
        ..Default::default()
    };
    let row = QueryRow {
        digest: "d".into(),
        query: "select * from shop.orders".into(),
        schema: None,
        database: None,
        user: None,
        tables: vec!["shop.orders".into()],
        calls: 1,
        total_time_ms: 1.0,
        mean_time_ms: 1.0,
        max_time_ms: None,
        rows_examined: None,
        rows_sent: None,
        no_index_used: None,
        tmp_disk_tables: None,
        blocks_touched: None,
        cache_hit_pct: None,
        first_seen: None,
        last_seen: None,
        interval: None,
        ..Default::default()
    };
    assert!(f.matches(&row));
}

#[test]
fn table_summary_drops_matching_schema_prefix() {
    let mut row = QueryRow {
        digest: "d".into(),
        query: "q".into(),
        schema: Some("shop".into()),
        database: None,
        user: None,
        tables: vec!["shop.orders".into(), "shop.customers".into()],
        calls: 1,
        total_time_ms: 1.0,
        mean_time_ms: 1.0,
        max_time_ms: None,
        rows_examined: None,
        rows_sent: None,
        no_index_used: None,
        tmp_disk_tables: None,
        blocks_touched: None,
        cache_hit_pct: None,
        first_seen: None,
        last_seen: None,
        interval: None,
        ..Default::default()
    };
    assert_eq!(row.table_summary(), "orders +1");
    row.tables = vec!["shop.orders".into(), "other.audit".into()];
    assert_eq!(row.table_summary(), "orders +1");
    row.tables = vec!["other.audit".into()];
    assert_eq!(row.table_summary(), "other.audit");
}

#[test]
fn sorting_puts_none_last_both_ways() {
    let mk = |v: Option<u64>| QueryRow {
        digest: "d".into(),
        query: "q".into(),
        schema: None,
        database: None,
        user: None,
        tables: vec![],
        calls: 1,
        total_time_ms: 1.0,
        mean_time_ms: 1.0,
        max_time_ms: None,
        rows_examined: v,
        rows_sent: None,
        no_index_used: None,
        tmp_disk_tables: None,
        blocks_touched: None,
        cache_hit_pct: None,
        first_seen: None,
        last_seen: None,
        interval: None,
        ..Default::default()
    };
    for desc in [true, false] {
        let mut rows = vec![mk(None), mk(Some(5)), mk(Some(9))];
        sort_rows(
            &mut rows,
            SortSpec {
                column: SortColumn::RowsExamined,
                desc,
            },
        );
        assert!(rows.last().unwrap().rows_examined.is_none());
    }
}

#[test]
fn availability_is_engine_specific() {
    assert!(SortColumn::RowsExamined.available_for(Metrics::MYSQL));
    assert!(SortColumn::NoIndexUsed.available_for(Metrics::MYSQL));
    assert!(SortColumn::LastSeen.available_for(Metrics::MYSQL));
    assert!(SortColumn::User.available_for(Metrics::MYSQL));
    assert!(SortColumn::MaxTime.available_for(Metrics::MYSQL));
    assert!(!SortColumn::BlocksTouched.available_for(Metrics::MYSQL));
    assert!(!SortColumn::CacheHit.available_for(Metrics::MYSQL));

    assert!(SortColumn::BlocksTouched.available_for(Metrics::POSTGRES));
    assert!(SortColumn::CacheHit.available_for(Metrics::POSTGRES));
    assert!(SortColumn::User.available_for(Metrics::POSTGRES));
    assert!(!SortColumn::RowsExamined.available_for(Metrics::POSTGRES));
    assert!(!SortColumn::NoIndexUsed.available_for(Metrics::POSTGRES));
    assert!(!SortColumn::LastSeen.available_for(Metrics::POSTGRES));

    assert!(COLUMN_ORDER.iter().all(|c| c.available_for(Metrics::ALL)));
    assert!(SortColumn::Query.available_for(Metrics::ALL));
}

#[test]
fn sort_columns_put_the_sort_key_first_and_query_last() {
    let weights = ColumnWeights::new();
    let mysql = sort_columns_for(Metrics::MYSQL, SortColumn::TotalTime, &[], &weights);
    let postgres = sort_columns_for(Metrics::POSTGRES, SortColumn::TotalTime, &[], &weights);
    let demo = sort_columns_for(Metrics::ALL, SortColumn::TotalTime, &[], &weights);
    assert_eq!(mysql.len(), 14);
    assert_eq!(postgres.len(), 13);
    assert_eq!(demo.len(), COLUMN_ORDER.len() + 1);
    assert_eq!(mysql[0], SortColumn::TotalTime);
    assert_eq!(mysql.last(), Some(&SortColumn::Query));
    let mut expected = COLUMN_ORDER.to_vec();
    expected.retain(|column| *column != SortColumn::TotalTime);
    expected.insert(0, SortColumn::TotalTime);
    expected.push(SortColumn::Query);
    assert_eq!(demo, expected);

    // Sorting by Query moves it to the front instead of the back.
    let by_query = sort_columns_for(Metrics::ALL, SortColumn::Query, &[], &weights);
    assert_eq!(by_query.first(), Some(&SortColumn::Query));
    assert_eq!(by_query.len(), COLUMN_ORDER.len() + 1);
}

#[test]
fn sort_columns_group_sticky_columns_before_unpinned_ones() {
    let weights = ColumnWeights::from([
        (SortColumn::Calls, 1),
        (SortColumn::Schema, 5),
        (SortColumn::Tables, 2),
    ]);
    let sticky = [SortColumn::Tables, SortColumn::Calls];
    let columns = sort_columns_for(Metrics::ALL, SortColumn::MeanTime, &sticky, &weights);

    assert_eq!(columns[0], SortColumn::MeanTime);
    // Sticky group keeps weighted order: Tables (2) before Calls (1).
    assert_eq!(&columns[1..3], &[SortColumn::Tables, SortColumn::Calls]);
    // Unpinned group keeps weighted order: Schema (5) leads.
    assert_eq!(columns[3], SortColumn::Schema);
    assert_eq!(columns.last(), Some(&SortColumn::Query));
    assert_eq!(
        columns
            .iter()
            .filter(|column| **column == SortColumn::MeanTime)
            .count(),
        1
    );

    // A sticky sort key is not repeated in the sticky group.
    let by_tables = sort_columns_for(Metrics::ALL, SortColumn::Tables, &sticky, &weights);
    assert_eq!(by_tables[0], SortColumn::Tables);
    assert_eq!(by_tables[1], SortColumn::Calls);
}

#[test]
fn scroll_columns_exclude_sticky_and_preserve_display_order() {
    let sticky = [SortColumn::Calls, SortColumn::TotalTime];
    let sort = SortColumn::TotalTime;
    let weights = ColumnWeights::new();
    let mysql = scroll_columns_for(Metrics::MYSQL, sort, &sticky, &[], &weights);
    let postgres = scroll_columns_for(Metrics::POSTGRES, sort, &sticky, &[], &weights);
    let demo = scroll_columns_for(Metrics::ALL, sort, &sticky, &[], &weights);
    assert_eq!(mysql.len(), COLUMN_ORDER.len() - 4);
    assert_eq!(postgres.len(), COLUMN_ORDER.len() - 5);
    assert_eq!(demo.len(), COLUMN_ORDER.len() - 2);
    assert_eq!(demo[0], SortColumn::MeanTime);
    assert!(!demo.contains(&SortColumn::Calls));
    assert!(!demo.contains(&SortColumn::TotalTime));
    assert!(!demo.contains(&SortColumn::Query));
    assert!(!mysql.contains(&SortColumn::BlocksTouched));
    assert!(!postgres.contains(&SortColumn::RowsExamined));

    // Hidden columns leave the window entirely. Pinned columns stay
    // visible even when a config also lists them as hidden.
    let hidden = [SortColumn::LastSeen, SortColumn::Calls];
    let with_hidden = scroll_columns_for(Metrics::ALL, sort, &sticky, &hidden, &weights);
    assert!(!with_hidden.contains(&SortColumn::LastSeen));
    assert!(!with_hidden.contains(&SortColumn::Calls));
    assert_eq!(with_hidden.len(), COLUMN_ORDER.len() - 3);
    assert_eq!(
        normalize_sticky(Metrics::ALL, &sticky, &weights),
        vec![SortColumn::Calls, SortColumn::TotalTime]
    );
    // Only unpinned columns can be hidden.
    assert_eq!(
        hideable_columns(Metrics::ALL, sort, &sticky, &weights),
        vec![
            SortColumn::MeanTime,
            SortColumn::RowsExamined,
            SortColumn::Schema,
            SortColumn::Tables,
            SortColumn::CallsPerSec,
            SortColumn::TimePerSec,
            SortColumn::RowsReturned,
            SortColumn::User,
            SortColumn::MaxTime,
            SortColumn::NoIndexUsed,
            SortColumn::BlocksTouched,
            SortColumn::CacheHit,
            SortColumn::LastSeen,
        ]
    );
}

#[test]
fn the_sort_column_is_the_first_sticky_column() {
    let sticky = [SortColumn::Calls, SortColumn::TotalTime];
    let weights = ColumnWeights::new();

    // Sorting by a column that is already pinned moves it to the front.
    assert_eq!(
        sticky_columns_for(Metrics::ALL, SortColumn::TotalTime, &sticky, &weights),
        vec![SortColumn::TotalTime, SortColumn::Calls]
    );

    // Sorting by an unpinned column pins it first without touching config.
    assert_eq!(
        sticky_columns_for(Metrics::ALL, SortColumn::MeanTime, &sticky, &weights),
        vec![
            SortColumn::MeanTime,
            SortColumn::Calls,
            SortColumn::TotalTime
        ]
    );

    // Query is already the leading column, so nothing extra is pinned.
    assert_eq!(
        sticky_columns_for(Metrics::ALL, SortColumn::Query, &sticky, &weights),
        vec![SortColumn::Calls, SortColumn::TotalTime]
    );

    // The sort column is never hideable and never duplicated in the window.
    assert!(
        !hideable_columns(Metrics::ALL, SortColumn::MeanTime, &sticky, &weights)
            .contains(&SortColumn::MeanTime)
    );
    let scroll = scroll_columns_for(Metrics::ALL, SortColumn::MeanTime, &sticky, &[], &weights);
    assert!(!scroll.contains(&SortColumn::MeanTime));
    assert_eq!(scroll.len(), COLUMN_ORDER.len() - 3);
}

#[test]
fn normalize_sticky_dedupes_drops_query_and_filters_engine() {
    let sticky = [
        SortColumn::Query,
        SortColumn::Calls,
        SortColumn::Calls,
        SortColumn::BlocksTouched,
    ];
    let weights = ColumnWeights::new();
    assert_eq!(
        normalize_sticky(Metrics::MYSQL, &sticky, &weights),
        vec![SortColumn::Calls]
    );
    assert_eq!(
        normalize_sticky(Metrics::POSTGRES, &sticky, &weights),
        vec![SortColumn::Calls, SortColumn::BlocksTouched]
    );
    // Ordering follows COLUMN_ORDER rather than insertion order.
    assert_eq!(
        sanitize_sticky(&[SortColumn::Tables, SortColumn::Calls], &weights),
        vec![SortColumn::Calls, SortColumn::Tables]
    );
}

#[test]
fn ordered_columns_without_weights_is_column_order() {
    assert_eq!(
        ordered_columns(&ColumnWeights::new()),
        COLUMN_ORDER.to_vec()
    );
}

#[test]
fn weights_promote_demote_and_tie_break_by_default_order() {
    let weights = ColumnWeights::from([
        (SortColumn::Schema, 10),
        (SortColumn::Calls, 5),
        (SortColumn::MeanTime, 5),
        (SortColumn::LastSeen, -3),
    ]);
    assert_eq!(
        ordered_columns(&weights),
        vec![
            SortColumn::Schema,
            SortColumn::Calls, // 5, earlier than Mean in COLUMN_ORDER
            SortColumn::MeanTime,
            SortColumn::TotalTime,
            SortColumn::RowsExamined,
            SortColumn::Tables,
            SortColumn::CallsPerSec,
            SortColumn::TimePerSec,
            SortColumn::RowsReturned,
            SortColumn::User,
            SortColumn::MaxTime,
            SortColumn::NoIndexUsed,
            SortColumn::BlocksTouched,
            SortColumn::CacheHit,
            SortColumn::LastSeen,
        ]
    );
}

#[test]
fn sanitize_weights_drops_query_and_zero_entries() {
    let weights = ColumnWeights::from([
        (SortColumn::Query, 5),
        (SortColumn::Calls, 0),
        (SortColumn::Schema, -2),
        (SortColumn::BlocksTouched, 7),
    ]);
    assert_eq!(
        sanitize_weights(&weights),
        ColumnWeights::from([(SortColumn::Schema, -2), (SortColumn::BlocksTouched, 7),])
    );
}

#[test]
fn weights_order_sticky_and_scroll_but_sort_stays_first() {
    let sticky = [SortColumn::Calls, SortColumn::TotalTime];
    let weights = ColumnWeights::from([
        (SortColumn::TotalTime, 10),
        (SortColumn::Calls, 5),
        (SortColumn::Schema, 20),
    ]);

    // Pinned columns follow weights, but the sort column still leads.
    assert_eq!(
        sticky_columns_for(Metrics::ALL, SortColumn::Query, &sticky, &weights),
        vec![SortColumn::TotalTime, SortColumn::Calls]
    );
    assert_eq!(
        sticky_columns_for(Metrics::ALL, SortColumn::Calls, &sticky, &weights),
        vec![SortColumn::Calls, SortColumn::TotalTime]
    );

    // The sliding window starts with the highest-weight unpinned column;
    // weights cannot lift an unpinned column above a pinned one.
    let scroll = scroll_columns_for(Metrics::ALL, SortColumn::Calls, &sticky, &[], &weights);
    assert_eq!(scroll[0], SortColumn::Schema);
}

#[test]
fn source_profiles_pair_engines_with_their_metrics() {
    assert_eq!(SourceProfile::server(Engine::MySql).metrics, Metrics::MYSQL);
    assert_eq!(
        SourceProfile::server(Engine::Postgres).label(),
        "PostgreSQL"
    );
    assert_eq!(SourceProfile::DEMO.engine, None);
    assert_eq!(SourceProfile::DEMO.label(), "Demo");
    assert!(SortColumn::CacheHit.available_for(SourceProfile::DEMO.metrics));
    assert!(!SortColumn::CacheHit.available_for(Metrics::MYSQL));
    assert!(!SortColumn::RowsExamined.available_for(Metrics::POSTGRES));
    assert_eq!(Engine::from_id("demo"), None);
}

#[test]
fn saved_views_tagged_demo_load_as_any_engine() {
    let view: SavedView = serde_json::from_str(r#"{"name":"v","engine":"demo"}"#).unwrap();
    assert_eq!(view.engine, None);
    let view: SavedView =
        serde_json::from_str(r#"{"name":"v","engine":"postgresql"}"#).unwrap();
    assert_eq!(view.engine, Some(Engine::Postgres));
    assert!(serde_json::from_str::<SavedView>(r#"{"name":"v","engine":"oracle"}"#).is_err());
    let json = serde_json::to_string(&SavedView {
        engine: Some(Engine::MySql),
        ..serde_json::from_str(r#"{"name":"v"}"#).unwrap()
    })
    .unwrap();
    assert!(json.contains(r#""engine":"mysql""#), "{json}");
}

#[test]
fn filter_set_whitespace_only_is_empty() {
    let f = FilterSet {
        query_contains: "   ".into(),
        table: "\t\n".into(),
        schema: " ".into(),
        user: "  ".into(),
        ..Default::default()
    };
    assert_eq!(f.active_count(), 0);
    assert!(f.is_empty());
    assert_eq!(f.summary(), "no filters");
}
