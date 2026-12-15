//! Compact synthetic table schemas for `--demo` mode (including wide/large
//! tables for exercising catalog scrolling and human-readable byte sizes).

use qprof_core::model::{ColumnSchema, IndexSchema, TableSchema};

pub(super) const GB: u64 = 1024 * 1024 * 1024;

fn col(name: &str, data_type: &str) -> ColumnSchema {
    ColumnSchema {
        name: name.into(),
        data_type: data_type.into(),
        nullable: false,
        key: None,
        default: None,
        extra: None,
    }
}

fn col_null(name: &str, data_type: &str) -> ColumnSchema {
    ColumnSchema {
        nullable: true,
        ..col(name, data_type)
    }
}

fn col_key(name: &str, data_type: &str, key: &str) -> ColumnSchema {
    ColumnSchema {
        key: Some(key.into()),
        ..col(name, data_type)
    }
}

fn col_def(name: &str, data_type: &str, default: &str) -> ColumnSchema {
    ColumnSchema {
        default: Some(default.into()),
        ..col(name, data_type)
    }
}

fn pk_id() -> ColumnSchema {
    ColumnSchema {
        key: Some("PRI".into()),
        extra: Some("auto_increment".into()),
        ..col("id", "bigint unsigned")
    }
}

fn idx(name: &str, columns: &[&str], unique: bool, size_gb: Option<u64>) -> IndexSchema {
    IndexSchema {
        name: name.into(),
        columns: columns.iter().map(|c| (*c).into()).collect(),
        unique,
        kind: Some("BTREE".into()),
        definition: None,
        size_bytes: size_gb.map(|g| g * GB),
    }
}

fn fulltext_idx(name: &str, column: &str, size_gb: u64) -> IndexSchema {
    IndexSchema {
        name: name.into(),
        columns: vec![column.into()],
        unique: false,
        kind: Some("FULLTEXT".into()),
        definition: None,
        size_bytes: Some(size_gb * GB),
    }
}

fn wide_fact_schema() -> (Vec<ColumnSchema>, Vec<IndexSchema>) {
    let mut columns = vec![
        pk_id(),
        col_key("date_key", "int", "MUL"),
        col_key("store_id", "bigint unsigned", "MUL"),
        col_key("product_id", "bigint unsigned", "MUL"),
        ColumnSchema {
            key: Some("MUL".into()),
            ..col_null("customer_id", "bigint unsigned")
        },
        col("channel_id", "int"),
        col("region_id", "int"),
        col_null("promotion_id", "int"),
        col_key("order_id", "char(36)", "MUL"),
        col("line_number", "int"),
        col_def("quantity", "int", "0"),
        col("unit_price", "decimal(12,4)"),
        col("gross_amount", "decimal(18,4)"),
        col_def("discount_amount", "decimal(18,4)", "0.0000"),
        col_key("net_amount", "decimal(18,4)", "MUL"),
        col("tax_amount", "decimal(18,4)"),
        col_null("cost_amount", "decimal(18,4)"),
        col_null("margin_amount", "decimal(18,4)"),
        col("currency", "char(3)"),
        col_key("status", "varchar(16)", "MUL"),
        col("created_at", "datetime"),
        col_null("updated_at", "datetime"),
    ];
    for i in 0..28 {
        columns.push(col_null(&format!("metric_{i:02}"), "decimal(18,4)"));
    }
    let indexes = vec![
        idx("PRIMARY", &["id"], true, Some(120)),
        idx("idx_fact_sales_date_store_product", &["date_key", "store_id", "product_id"], false, Some(320)),
        idx("idx_fact_sales_customer_date", &["customer_id", "date_key"], false, Some(280)),
        idx(
            "idx_fact_sales_cover",
            &["date_key", "store_id", "product_id", "channel_id", "region_id", "promotion_id", "net_amount", "currency"],
            false,
            Some(410),
        ),
        idx("idx_fact_sales_status_created", &["status", "created_at"], false, Some(90)),
        idx("uq_fact_sales_order_line", &["order_id", "line_number"], true, Some(260)),
        idx("idx_fact_sales_promotion", &["promotion_id", "date_key"], false, Some(70)),
    ];
    (columns, indexes)
}

fn wide_dim_schema(name: &str) -> (Vec<ColumnSchema>, Vec<IndexSchema>) {
    let mut columns = vec![
        pk_id(),
        col_key("code", "varchar(64)", "UNI"),
        col("name", "varchar(255)"),
        col_null("description", "varchar(1024)"),
        col_key("category", "varchar(64)", "MUL"),
        col_null("subcategory", "varchar(64)"),
        ColumnSchema {
            key: Some("MUL".into()),
            ..col_null("brand", "varchar(64)")
        },
        col_def("status", "varchar(16)", "active"),
        col_def("is_active", "tinyint(1)", "1"),
        col("created_at", "datetime"),
        col_null("updated_at", "datetime"),
    ];
    for i in 0..14 {
        columns.push(col_null(&format!("attribute_{i:02}"), "varchar(255)"));
    }
    let indexes = vec![
        idx("PRIMARY", &["id"], true, Some(2)),
        idx("uq_code", &["code"], true, Some(3)),
        idx(&format!("idx_{name}_category_status"), &["category", "status"], false, Some(1)),
        idx(&format!("idx_{name}_brand"), &["brand"], false, Some(2)),
        idx(
            &format!("idx_{name}_attributes"),
            &["attribute_00", "attribute_01", "attribute_02", "attribute_03", "attribute_04", "attribute_05"],
            false,
            Some(5),
        ),
        idx(&format!("idx_{name}_created"), &["created_at"], false, Some(1)),
    ];
    (columns, indexes)
}

pub(super) fn demo_table_schema(requested: &str, default_schema: Option<&str>) -> TableSchema {
    let (schema, name) = match requested.split_once('.') {
        Some((s, n)) => (s.to_string(), n.to_string()),
        None => (default_schema.unwrap_or("demo").to_string(), requested.to_string()),
    };
    let lower = name.to_ascii_lowercase();
    let (columns, indexes) = match lower.as_str() {
        "orders" => (
            vec![
                pk_id(),
                col_key("customer_id", "bigint unsigned", "MUL"),
                col("total", "decimal(12,2)"),
                col_def("status", "varchar(24)", "new"),
                col_key("created_at", "datetime", "MUL"),
                col_null("paid_at", "datetime"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, Some(12)),
                idx("idx_orders_customer", &["customer_id"], false, Some(18)),
                idx("idx_orders_created", &["created_at"], false, Some(22)),
            ],
        ),
        "customers" => (
            vec![
                pk_id(),
                col("name", "varchar(255)"),
                col_key("email", "varchar(320)", "UNI"),
                col("created_at", "datetime"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, None),
                idx("uq_customers_email", &["email"], true, None),
            ],
        ),
        "products" => (
            vec![
                pk_id(),
                col_key("category", "varchar(64)", "MUL"),
                col("name", "varchar(255)"),
                col("price", "decimal(10,2)"),
                col("created_at", "datetime"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, None),
                idx("idx_products_category", &["category"], false, None),
            ],
        ),
        "stock" => (
            vec![
                col_key("product_id", "bigint unsigned", "PRI"),
                col_def("qty", "int", "0"),
                col("updated_at", "datetime"),
            ],
            vec![idx("PRIMARY", &["product_id"], true, None)],
        ),
        "queue" => (
            vec![
                pk_id(),
                ColumnSchema {
                    default: Some("queued".into()),
                    ..col_key("status", "varchar(16)", "MUL")
                },
                col("run_after", "datetime"),
                col_def("priority", "int", "0"),
                col_null("payload", "json"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, None),
                idx("idx_queue_status_priority", &["status", "priority"], false, None),
            ],
        ),
        "events" => (
            vec![
                pk_id(),
                col_key("tenant_id", "bigint unsigned", "MUL"),
                col_key("event_type", "varchar(48)", "MUL"),
                col("region", "varchar(16)"),
                col("source", "varchar(32)"),
                col_key("occurred_at", "datetime", "MUL"),
                col_null("payload", "json"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, Some(24)),
                idx("idx_events_tenant_type_time", &["tenant_id", "event_type", "occurred_at"], false, Some(180)),
                idx("idx_events_cover", &["tenant_id", "event_type", "region", "occurred_at", "source"], false, Some(240)),
            ],
        ),
        "http_requests" => (
            vec![
                pk_id(),
                col_key("path", "varchar(1024)", "MUL"),
                col("method", "varchar(8)"),
                col_key("status", "smallint", "MUL"),
                col_key("ts", "datetime(6)", "MUL"),
                col("latency_ms", "int"),
                col_key("request_id", "char(36)", "UNI"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, Some(48)),
                idx("idx_http_requests_path_ts", &["path", "ts"], false, Some(260)),
                idx("idx_http_requests_status_ts", &["status", "ts"], false, Some(90)),
                idx("idx_http_requests_ts", &["ts"], false, Some(120)),
            ],
        ),
        "documents" => (
            vec![
                pk_id(),
                col_key("tenant_id", "bigint unsigned", "MUL"),
                col("title", "varchar(512)"),
                col("body", "longtext"),
                col_key("created_at", "datetime", "MUL"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, Some(18)),
                idx("idx_documents_tenant_created", &["tenant_id", "created_at"], false, Some(40)),
                fulltext_idx("idx_documents_body", "body", 260),
            ],
        ),
        "charges" => (
            vec![
                pk_id(),
                col_key("customer_id", "bigint unsigned", "MUL"),
                col("amount", "decimal(12,2)"),
                col("status", "varchar(24)"),
                col_key("created_at", "datetime", "MUL"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, Some(14)),
                idx("idx_charges_customer_created", &["customer_id", "created_at"], false, Some(42)),
            ],
        ),
        "log" => (
            vec![
                pk_id(),
                col_key("actor_id", "bigint unsigned", "MUL"),
                col("action", "varchar(64)"),
                col_null("payload", "json"),
                col_key("created_at", "datetime", "MUL"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, Some(96)),
                idx("idx_log_actor_action_time", &["actor_id", "action", "created_at"], false, Some(240)),
                idx("idx_log_created", &["created_at"], false, Some(180)),
            ],
        ),
        "tickets" => (
            vec![
                pk_id(),
                col_key("status", "varchar(24)", "MUL"),
                col_null("assigned_to", "bigint unsigned"),
                col("created_at", "datetime"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, None),
                idx("idx_tickets_status", &["status"], false, None),
            ],
        ),
        "invoices" => (
            vec![
                pk_id(),
                col_key("status", "varchar(24)", "MUL"),
                col("total", "decimal(12,2)"),
                col("created_at", "datetime"),
                col_null("paid_at", "datetime"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, None),
                idx("idx_invoices_status", &["status"], false, None),
            ],
        ),
        "fact_sales" => wide_fact_schema(),
        "dim_product" | "dim_store" | "dim_customer" | "dim_date" | "dim_promotion"
        | "dim_channel" | "dim_region" => wide_dim_schema(&lower),
        _ => (
            vec![
                pk_id(),
                col("name", "varchar(255)"),
                col("status", "varchar(32)"),
                col_key("created_at", "datetime", "MUL"),
            ],
            vec![
                idx("PRIMARY", &["id"], true, None),
                idx(&format!("idx_{}_created_at", lower.replace(['.', '-'], "_")), &["created_at"], false, None),
            ],
        ),
    };

    let seed = lower
        .bytes()
        .fold(0u64, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64));
    let default_rows = 1_000 + seed % 2_000_000;
    let default_size = default_rows * 128 + 16_384;
    let (row_estimate, size_bytes) = match lower.as_str() {
        "events" => (1_200_000_000, 900 * GB),
        "http_requests" => (2_400_000_000, 1_400 * GB),
        "documents" => (850_000_000, 700 * GB),
        "charges" => (620_000_000, 140 * GB),
        "log" => (5_000_000_000, 2_100 * GB),
        "orders" => (480_000_000, 180 * GB),
        "fact_sales" => (8_400_000_000, 4_800 * GB),
        s if s.starts_with("dim_") => (5_000_000, 12 * GB),
        _ => (default_rows, default_size),
    };

    TableSchema {
        schema,
        name,
        kind: Some("InnoDB".to_string()),
        row_estimate: Some(row_estimate),
        size_bytes: Some(size_bytes),
        columns,
        indexes,
        note: None,
    }
}
