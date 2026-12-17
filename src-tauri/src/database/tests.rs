use super::*;
use crate::Provider;
use serde_json::json;

#[test]
fn malformed_provider_json_is_reported_without_replacing_saved_configuration() {
    let db = Database::memory().unwrap();
    db.save_provider(
        "codex",
        &Provider::with_id("copilot".into(), "GitHub Copilot".into(), json!({})),
    )
    .unwrap();

    for (settings, meta) in [
        ("{broken", "{}"),
        ("{}", "{broken"),
        ("{}", r#"{"authBinding":false}"#),
    ] {
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE providers SET settings_config = ?1, meta = ?2 WHERE id = 'copilot'",
                [settings, meta],
            )
            .unwrap();
        }
        assert!(db.get_provider_by_id("copilot", "codex").is_err());
        assert!(db.get_all_providers("codex").is_err());
        let saved: (String, String) = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT settings_config, meta FROM providers WHERE id = 'copilot'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved, (settings.to_string(), meta.to_string()));
    }
}

#[test]
fn fresh_database_creates_only_bridge_tables() {
    let db = Database::memory().unwrap();
    let conn = db.conn.lock().unwrap();
    let mut statement = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name"
    ).unwrap();
    let tables = statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        tables,
        [
            "model_pricing",
            "providers",
            "proxy_config",
            "proxy_request_diagnostics",
            "proxy_request_logs",
            "settings",
            "usage_daily_rollups"
        ]
    );
    assert_eq!(Database::get_user_version(&conn).unwrap(), SCHEMA_VERSION);
    assert_eq!(
        conn.query_row(
            "SELECT listen_port FROM proxy_config WHERE app_type = 'codex'",
            [],
            |row| row.get::<_, u16>(0)
        )
        .unwrap(),
        15722
    );
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM proxy_config", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn failed_request_snapshots_follow_request_detail_retention() -> Result<(), AppError> {
    let db = Database::memory()?;
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO proxy_request_logs
                (request_id, provider_id, app_type, model, latency_ms, status_code, created_at)
             VALUES ('atlas_failure', 'copilot', 'codex', 'gpt-6-sol', 100, 502, 1)",
            [],
        )?;
    }
    let detail = RequestDiagnosticDetail {
        upstream_status: Some(200),
        failure_stage: Some("stream".into()),
        request_headers: Some("authorization: [redacted]".into()),
        request_body: Some("{\"model\":\"gpt-6-sol\"}".into()),
        response_headers: Some("content-type: text/event-stream".into()),
        response_body: Some("event: response.failed".into()),
    };
    db.save_request_diagnostics("atlas_failure", &detail)?;
    let saved = db.get_request_diagnostics("atlas_failure")?.unwrap();
    assert_eq!(saved.upstream_status, Some(200));
    assert_eq!(
        saved.response_body.as_deref(),
        Some("event: response.failed")
    );

    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM proxy_request_logs WHERE request_id = 'atlas_failure'",
            [],
        )?;
        let remaining: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_request_diagnostics",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(remaining, 0);
    }
    assert!(db.get_request_diagnostics("atlas_failure")?.is_none());
    Ok(())
}

#[test]
fn invalid_column_settings_can_be_replaced_without_changing_other_preferences() {
    let db = Database::memory().unwrap();
    for invalid in ["not json", r#"{"requestLogs":false}"#, "null"] {
        db.set_setting("usage_table_columns", invalid).unwrap();
        db.set_setting("unrelated", "keep").unwrap();
        assert_eq!(db.get_usage_table_columns().unwrap(), Default::default());
        let saved = db
            .set_usage_table_columns("requestLogs", vec!["time".into()])
            .unwrap();
        assert_eq!(saved.request_logs, Some(vec!["time".into()]));
        assert_eq!(db.get_usage_table_columns().unwrap(), saved);
        assert_eq!(
            db.get_setting("unrelated").unwrap().as_deref(),
            Some("keep")
        );
        assert!(db.set_usage_table_columns("unknown", vec![]).is_err());
        assert_eq!(db.get_usage_table_columns().unwrap(), saved);
    }
}

#[test]
fn unsupported_schema_does_not_modify_tables_or_version() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep');")
        .unwrap();
    Database::set_user_version(&conn, SCHEMA_VERSION + 1).unwrap();
    assert!(Database::initialize_schema_on_conn(&conn).is_err());
    assert_eq!(
        Database::get_user_version(&conn).unwrap(),
        SCHEMA_VERSION + 1
    );
    assert!(!Database::table_exists(&conn, "providers").unwrap());
    assert_eq!(
        conn.query_row("SELECT value FROM sentinel", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "keep"
    );
}

#[test]
fn pricing_metadata_column_is_additively_repaired_without_repricing() {
    let db = Database::memory().unwrap();
    let conn = db.conn.lock().unwrap();
    conn.execute(
        "UPDATE model_pricing SET input_cost_per_million='99' WHERE model_id='gpt-6-astra'",
        [],
    )
    .unwrap();
    conn.execute("ALTER TABLE model_pricing DROP COLUMN metadata", [])
        .unwrap();
    Database::initialize_schema_on_conn(&conn).unwrap();
    Database::initialize_schema_on_conn(&conn).unwrap();
    assert_eq!(Database::get_user_version(&conn).unwrap(), SCHEMA_VERSION);
    assert_eq!(
        conn.query_row(
            "SELECT input_cost_per_million FROM model_pricing WHERE model_id='gpt-6-astra'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "99"
    );
    let metadata: Option<String> = conn
        .query_row(
            "SELECT metadata FROM model_pricing WHERE model_id='gpt-6-astra'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(metadata.is_none());
}

#[test]
fn pricing_seeds_all_bundled_models_and_preserves_custom_prices() {
    let db = Database::memory().unwrap();
    {
        let conn = db.conn.lock().unwrap();
        assert!(
            conn.query_row(
                "SELECT COUNT(*) FROM model_pricing WHERE model_id NOT LIKE 'gpt-%'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap()
                > 0
        );
        conn.execute("UPDATE model_pricing SET input_cost_per_million = '123.456' WHERE model_id = 'gpt-6-astra'", []).unwrap();
    }
    db.ensure_model_pricing_seeded().unwrap();
    assert_eq!(
        db.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT input_cost_per_million FROM model_pricing WHERE model_id = 'gpt-6-astra'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        "123.456"
    );
}

#[test]
fn bundled_prices_are_unique_documented_copilot_rates_and_foundry_reference() {
    use rust_decimal::Decimal;
    use std::str::FromStr;
    let prices = Database::bundled_model_prices().unwrap();
    assert_eq!(prices.len(), 48);
    let mut ids = std::collections::HashSet::new();
    for [id, name, input, output, cache_read, cache_creation] in &prices {
        assert!(ids.insert(id));
        assert!(crate::proxy::providers::copilot_model_map::is_valid_model_id(id));
        assert!(!name.trim().is_empty());
        for value in [input, output, cache_read, cache_creation] {
            assert!(Decimal::from_str(value).unwrap() >= Decimal::ZERO);
        }
    }
    for (id, input, output, cache) in [
        ("microsoft-decision-1", "0.042", "0", "0"),
        ("claude-haiku-5.5", "0.10", "0.50", "0.01"),
        ("claude-sonnet-5.5", "2", "10", "0.10"),
        ("claude-fable-5.2", "8", "40", "0.20"),
        ("gemini-4-carbon", "4", "20", "0.20"),
        ("gemini-4-hydrogen", "1.50", "7.50", "0.075"),
        ("mai-code-2", "0.50", "2.50", "0.025"),
        ("mai-code-2-flash", "0.05", "0.25", "0.005"),
        ("kimi-k3.1-pro", "2", "10", "0.20"),
        ("gemini-4-neon", "3.00", "15.00", "0.15"),
        ("gemini-3.8-flash", "0.75", "3.75", "0.075"),
        ("gemini-3.5-flash", "1.50", "9.00", "0.15"),
        ("grok-4.7", "2", "6", "0.50"),
        ("grok-4.5", "2", "6", "0.50"),
        ("gpt-6.1-sol", "2", "10", "0.10"),
        ("gpt-6.1-terra", "1", "5", "0.05"),
        ("gpt-6.2-astra", "8", "40", "0.40"),
        ("gpt-6.2-sol", "2", "10", "0.10"),
        ("gpt-6.3-astra", "8", "40", "0.40"),
    ] {
        let row = prices.iter().find(|row| row[0] == id).unwrap();
        assert_eq!((&*row[2], &*row[3], &*row[4]), (input, output, cache));
    }
    assert!(ids.contains(&"mai-code-1.1-flash".to_string()));
    let neon = prices.iter().find(|row| row[0] == "gemini-4-neon").unwrap();
    use crate::proxy::usage::{
        calculator::{CostCalculator, ModelPricing},
        parser::TokenUsage,
    };
    let rate = ModelPricing::from_strings(&neon[2], &neon[3], &neon[4], &neon[5]).unwrap();
    let usage = TokenUsage {
        input_tokens: 2_000_000, // Includes one million cached tokens.
        cache_read_tokens: 1_000_000,
        output_tokens: 1_000_000,
        ..Default::default()
    };
    assert_eq!(
        CostCalculator::calculate_for_app("codex", &usage, &rate, Decimal::ONE).total_cost,
        Decimal::from_str("18.15").unwrap()
    );
    let sol_6_1 = prices.iter().find(|row| row[0] == "gpt-6.1-sol").unwrap();
    assert_eq!(sol_6_1[5], "2.50");
    let terra_6_1 = prices.iter().find(|row| row[0] == "gpt-6.1-terra").unwrap();
    assert_eq!(terra_6_1[5], "1.25");
    for retired in [
        "gpt-5",
        "gpt-5.6-cyber",
        "gpt-5.5-pro",
        "deepseek-v3",
        "claude-mythos-5",
    ] {
        assert!(!ids.contains(&retired.to_string()));
    }
    assert!(!ids.contains(&"gpt-5.6-sol-fast".to_string()));
}

#[test]
fn selecting_a_missing_provider_keeps_the_current_entry() {
    let db = Database::memory().unwrap();
    let provider = Provider::with_id("copilot".into(), "Copilot".into(), json!({}));
    db.save_provider("codex", &provider).unwrap();
    db.set_current_provider("codex", &provider.id).unwrap();
    assert!(db.set_current_provider("codex", "missing").is_err());
    assert_eq!(
        db.get_current_provider("codex").unwrap().as_deref(),
        Some("copilot")
    );
}

#[test]
fn incremental_vacuum_rebuild_preserves_rows() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE sentinel (value TEXT); INSERT INTO sentinel VALUES ('keep');")
        .unwrap();
    assert!(Database::ensure_incremental_auto_vacuum_on_conn(&conn).unwrap());
    assert_eq!(Database::get_auto_vacuum_mode(&conn).unwrap(), 2);
    assert_eq!(
        conn.query_row("SELECT value FROM sentinel", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "keep"
    );
}

#[test]
fn client_columns_migrate_legacy_rows_and_preferences_once() -> Result<(), AppError> {
    let db = Database::memory()?;
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("ALTER TABLE proxy_request_logs DROP COLUMN client_name; ALTER TABLE proxy_request_logs DROP COLUMN client_source; ALTER TABLE proxy_request_logs DROP COLUMN client_version;
        INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model, latency_ms, status_code, created_at) VALUES ('old', 'p', 'codex', 'm', 1, 200, 1);")?;
    conn.execute(
        "INSERT INTO settings (key,value) VALUES ('usage_table_columns', ?1)",
        [r#"{"requestLogs":["time","model"],"modelStats":["model"]}"#],
    )?;
    Database::initialize_schema_on_conn(&conn)?;
    let client: (String, String, Option<String>) = conn.query_row("SELECT client_name, client_source, client_version FROM proxy_request_logs WHERE request_id='old'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    assert_eq!(client, ("Unknown".into(), "unknown".into(), None));
    let saved: String = conn.query_row(
        "SELECT value FROM settings WHERE key='usage_table_columns'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&saved).unwrap(),
        json!({"requestLogs":["time","client","model"],"modelStats":["model"]})
    );
    conn.execute(
        "UPDATE settings SET value=?1 WHERE key='usage_table_columns'",
        [r#"{"requestLogs":["time","model"]}"#],
    )?;
    Database::initialize_schema_on_conn(&conn)?;
    let saved: String = conn.query_row(
        "SELECT value FROM settings WHERE key='usage_table_columns'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&saved).unwrap(),
        json!({"requestLogs":["time","model"]})
    );
    Ok(())
}

#[test]
fn archive_client_cost_migration_is_idempotent() -> Result<(), AppError> {
    let db = Database::memory()?;
    let conn = db.conn.lock().unwrap();
    conn.execute_batch("ALTER TABLE usage_daily_rollups DROP COLUMN client_costs; INSERT INTO usage_daily_rollups (date,app_type,provider_id,model,total_cost_usd) VALUES ('2020-01-02','codex','p','m','3');")?;
    Database::initialize_schema_on_conn(&conn)?;
    Database::initialize_schema_on_conn(&conn)?;
    let pair: (String, String) = conn.query_row(
        "SELECT total_cost_usd,client_costs FROM usage_daily_rollups",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(pair, ("3".into(), "{}".into()));
    Ok(())
}

#[test]
fn archive_client_usage_migration_preserves_unattributed_history() -> Result<(), AppError> {
    let db = Database::memory()?;
    {
        let conn = db.conn.lock().unwrap();
        conn.execute_batch("ALTER TABLE usage_daily_rollups DROP COLUMN client_usage;
            INSERT INTO usage_daily_rollups (date,app_type,provider_id,model,request_count,total_cost_usd,client_costs)
            VALUES ('2020-01-02','codex','p','m',3,'7','{\"Claude Code\":4,\"Claude Desktop\":3}');")?;
        Database::initialize_schema_on_conn(&conn)?;
        Database::initialize_schema_on_conn(&conn)?;
        let saved: (u64, String, String, String) = conn.query_row(
            "SELECT request_count,total_cost_usd,client_costs,client_usage FROM usage_daily_rollups",
            [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))?;
        assert_eq!(
            saved,
            (
                3,
                "7".into(),
                r#"{"Claude Code":4,"Claude Desktop":3}"#.into(),
                "{}".into()
            )
        );
    }
    assert_eq!(
        db.get_usage_clients()?,
        vec!["Claude Code", "Claude Desktop"]
    );
    let all = db.get_usage_summary(None, None, None, None, None)?;
    assert_eq!(all.total_requests, 3);
    assert_eq!(all.total_cost, "7.000000");
    assert!(!all.client_filter_incomplete);
    for client in ["Claude Code", "Unknown"] {
        let filtered = db.get_usage_summary_filtered(None, None, None, None, None, Some(client))?;
        assert_eq!(filtered.total_requests, 0);
        assert!(filtered.client_filter_incomplete);
    }
    Ok(())
}

#[test]
fn run_maintenance_rolls_up_and_prunes_old_request_logs() -> Result<(), AppError> {
    let db = Database::memory()?;
    let old_ts = chrono::Utc::now().timestamp() - 40 * 86_400;
    {
        let conn = db.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO proxy_request_logs (
                request_id, provider_id, app_type, model, input_tokens, output_tokens,
                total_cost_usd, latency_ms, status_code, created_at
            ) VALUES (
                'old-maint-1', 'copilot', 'codex', 'gpt-6-sol', 100, 50,
                '0.01', 120, 200, ?1
            )",
            [old_ts],
        )?;
    }

    db.run_maintenance()?;

    let conn = db.conn.lock().unwrap();
    let remaining: i64 = conn.query_row(
        "SELECT COUNT(*) FROM proxy_request_logs WHERE request_id = 'old-maint-1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        remaining, 0,
        "maintenance should prune request logs older than 30 days"
    );
    let rollup_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM usage_daily_rollups", [], |row| {
            row.get(0)
        })?;
    assert!(
        rollup_count > 0,
        "maintenance should preserve aggregated daily rollups"
    );
    Ok(())
}

#[test]
fn run_maintenance_reclaims_existing_freelist_pages_without_new_pruning() -> Result<(), AppError> {
    let db = Database::memory()?;
    let recent_ts = chrono::Utc::now().timestamp();
    {
        let conn = db.conn.lock().unwrap();
        let payload = "x".repeat(4096);
        for i in 0..40 {
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, input_tokens, output_tokens,
                    total_cost_usd, latency_ms, status_code, error_message, created_at
                ) VALUES (
                    ?1, 'copilot', 'codex', 'gpt-6-sol', 100, 50,
                    '0.01', 120, 200, ?2, ?3
                )",
                rusqlite::params![format!("freelist-{i}"), payload, recent_ts],
            )?;
        }
        conn.execute(
            "DELETE FROM proxy_request_logs WHERE request_id LIKE 'freelist-%'",
            [],
        )?;
        let before: i64 = conn.query_row("PRAGMA freelist_count;", [], |row| row.get(0))?;
        assert!(
            before > 0,
            "deleting rows should create freelist pages before maintenance"
        );
    }

    db.run_maintenance()?;

    let conn = db.conn.lock().unwrap();
    let after: i64 = conn.query_row("PRAGMA freelist_count;", [], |row| row.get(0))?;
    assert_eq!(
        after, 0,
        "maintenance should reclaim pre-existing freelist pages"
    );
    Ok(())
}
