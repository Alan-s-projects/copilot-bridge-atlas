//! Atlas 6 database schema.
use super::{lock_conn, Database, APPLICATION_ID, SCHEMA_VERSION};
use crate::error::AppError;
use rusqlite::Connection;

impl Database {
    pub(crate) fn create_tables_on_conn(conn: &Connection) -> Result<(), AppError> {
        conn.execute_batch(r#"
CREATE TABLE IF NOT EXISTS providers (
    id TEXT NOT NULL, app_type TEXT NOT NULL, name TEXT NOT NULL,
    settings_config TEXT NOT NULL, meta TEXT NOT NULL DEFAULT '{}',
    is_current BOOLEAN NOT NULL DEFAULT 0, PRIMARY KEY (id, app_type)
);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS proxy_config (
    app_type TEXT PRIMARY KEY,
    proxy_enabled INTEGER NOT NULL DEFAULT 0,
    listen_address TEXT NOT NULL DEFAULT '127.0.0.1',
    listen_port INTEGER NOT NULL DEFAULT 15722,
    default_cost_multiplier TEXT NOT NULL DEFAULT '1',
    pricing_model_source TEXT NOT NULL DEFAULT 'response',
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);
INSERT OR IGNORE INTO proxy_config (app_type, listen_port) VALUES ('codex', 15722);
CREATE TABLE IF NOT EXISTS proxy_request_logs (
    request_id TEXT PRIMARY KEY, provider_id TEXT NOT NULL, app_type TEXT NOT NULL, model TEXT NOT NULL,
    request_model TEXT, pricing_model TEXT, pricing_tier TEXT,
    requested_reasoning_effort TEXT, applied_reasoning_effort TEXT,
    input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0, cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    input_token_semantics INTEGER NOT NULL DEFAULT 1,
    input_cost_usd TEXT NOT NULL DEFAULT '0', output_cost_usd TEXT NOT NULL DEFAULT '0',
    cache_read_cost_usd TEXT NOT NULL DEFAULT '0', cache_creation_cost_usd TEXT NOT NULL DEFAULT '0',
    total_cost_usd TEXT NOT NULL DEFAULT '0', latency_ms INTEGER NOT NULL, first_token_ms INTEGER,
    duration_ms INTEGER, status_code INTEGER NOT NULL, error_message TEXT, session_id TEXT,
    provider_type TEXT, is_streaming INTEGER NOT NULL DEFAULT 0,
    cost_multiplier TEXT NOT NULL DEFAULT '1.0', created_at INTEGER NOT NULL,
    data_source TEXT NOT NULL DEFAULT 'proxy'
);
CREATE INDEX IF NOT EXISTS idx_request_logs_provider ON proxy_request_logs(provider_id, app_type);
CREATE INDEX IF NOT EXISTS idx_request_logs_created_at ON proxy_request_logs(created_at);
CREATE INDEX IF NOT EXISTS idx_request_logs_model ON proxy_request_logs(model);
CREATE INDEX IF NOT EXISTS idx_request_logs_session ON proxy_request_logs(session_id);
CREATE INDEX IF NOT EXISTS idx_request_logs_status ON proxy_request_logs(status_code);
CREATE INDEX IF NOT EXISTS idx_request_logs_app_created_at ON proxy_request_logs(app_type, created_at DESC);
CREATE TABLE IF NOT EXISTS proxy_request_diagnostics (
    request_id TEXT PRIMARY KEY REFERENCES proxy_request_logs(request_id) ON DELETE CASCADE,
    upstream_status INTEGER, failure_stage TEXT,
    request_headers TEXT, request_body TEXT,
    response_headers TEXT, response_body TEXT
);
CREATE TABLE IF NOT EXISTS model_pricing (
    model_id TEXT PRIMARY KEY, display_name TEXT NOT NULL,
    input_cost_per_million TEXT NOT NULL, output_cost_per_million TEXT NOT NULL,
    cache_read_cost_per_million TEXT NOT NULL DEFAULT '0',
    cache_creation_cost_per_million TEXT NOT NULL DEFAULT '0',
    long_context TEXT, metadata TEXT
);
CREATE TABLE IF NOT EXISTS usage_daily_rollups (
    date TEXT NOT NULL, app_type TEXT NOT NULL, provider_id TEXT NOT NULL, model TEXT NOT NULL,
    request_model TEXT NOT NULL DEFAULT '', pricing_model TEXT NOT NULL DEFAULT '',
    request_count INTEGER NOT NULL DEFAULT 0, success_count INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0, cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
    input_token_semantics INTEGER NOT NULL DEFAULT 2,
    total_cost_usd TEXT NOT NULL DEFAULT '0', avg_latency_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (date, app_type, provider_id, model, request_model, pricing_model)
);
"#).map_err(|error| AppError::Database(error.to_string()))
    }

    pub(crate) fn initialize_schema(&self) -> Result<(), AppError> {
        let conn = lock_conn!(self.conn);
        Self::initialize_schema_on_conn(&conn)
    }

    pub(crate) fn initialize_schema_on_conn(conn: &Connection) -> Result<(), AppError> {
        let version = Self::get_user_version(conn)?;
        let application_id = Self::get_application_id(conn)?;
        if (version, application_id) != (SCHEMA_VERSION, APPLICATION_ID)
            && (version != 0 || application_id != 0 || Self::has_user_tables(conn)?)
        {
            return Err(AppError::Database(format!(
                "Unsupported database format (schema {version}, application {application_id}); expected Atlas 6 format."
            )));
        }
        conn.execute_batch("SAVEPOINT atlas_schema;")
            .map_err(|error| AppError::Database(error.to_string()))?;
        let result = Self::create_tables_on_conn(conn)
            .and_then(|_| Self::ensure_pricing_metadata_column(conn))
            .and_then(|_| Self::ensure_client_columns(conn))
            .and_then(|_| Self::ensure_rollup_client_costs(conn))
            .and_then(|_| Self::ensure_rollup_client_usage(conn))
            .and_then(|_| Self::set_user_version(conn, SCHEMA_VERSION))
            .and_then(|_| Self::set_application_id(conn, APPLICATION_ID));
        match result {
            Ok(()) => conn
                .execute_batch("RELEASE atlas_schema;")
                .map_err(|error| AppError::Database(error.to_string())),
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK TO atlas_schema; RELEASE atlas_schema;");
                Err(error)
            }
        }
    }

    fn ensure_pricing_metadata_column(conn: &Connection) -> Result<(), AppError> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('model_pricing') WHERE name='metadata')",
            [],
            |r| r.get(0),
        )?;
        if !exists {
            conn.execute("ALTER TABLE model_pricing ADD COLUMN metadata TEXT", [])?;
        }
        Ok(())
    }

    pub(crate) fn bundled_pricing_metadata() -> Result<
        std::collections::BTreeMap<String, crate::services::model_pricing::PricingMetadata>,
        AppError,
    > {
        #[derive(serde::Deserialize)]
        struct Bundle {
            #[serde(default)]
            metadata:
                std::collections::BTreeMap<String, crate::services::model_pricing::PricingMetadata>,
        }
        serde_json::from_str::<Bundle>(include_str!("../resources/model-pricing.json"))
            .map(|bundle| bundle.metadata)
            .map_err(|e| AppError::Config(e.to_string()))
    }

    fn ensure_rollup_client_costs(conn: &Connection) -> Result<(), AppError> {
        let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('usage_daily_rollups') WHERE name='client_costs')", [], |r| r.get(0))?;
        if !exists {
            conn.execute("ALTER TABLE usage_daily_rollups ADD COLUMN client_costs TEXT NOT NULL DEFAULT '{}'", [])?;
        }
        Ok(())
    }

    fn ensure_rollup_client_usage(conn: &Connection) -> Result<(), AppError> {
        let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('usage_daily_rollups') WHERE name='client_usage')", [], |r| r.get(0))?;
        if !exists {
            // Cost-only history cannot recover per-client request/token totals.
            // Leave it unattributed instead of silently calling it Unknown.
            conn.execute("ALTER TABLE usage_daily_rollups ADD COLUMN client_usage TEXT NOT NULL DEFAULT '{}'", [])?;
        }
        Ok(())
    }

    pub(crate) fn ensure_client_columns(conn: &Connection) -> Result<(), AppError> {
        let mut stmt = conn
            .prepare("PRAGMA table_info(proxy_request_logs)")
            .map_err(|e| AppError::Database(e.to_string()))?;
        let columns = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(|e| AppError::Database(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| AppError::Database(e.to_string()))?;
        drop(stmt);
        for (name, definition) in [
            ("client_name", "TEXT NOT NULL DEFAULT 'Unknown'"),
            ("client_source", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("client_version", "TEXT"),
        ] {
            if !columns.iter().any(|c| c == name) {
                conn.execute(
                    &format!("ALTER TABLE proxy_request_logs ADD COLUMN {name} {definition}"),
                    [],
                )
                .map_err(|e| AppError::Database(e.to_string()))?;
            }
        }
        if !columns.iter().any(|c| c == "client_name") {
            use rusqlite::OptionalExtension;
            let saved: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = 'usage_table_columns'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| AppError::Database(e.to_string()))?;
            if let Some(mut value) =
                saved.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            {
                if let Some(list) = value.get_mut("requestLogs").and_then(|v| v.as_array_mut()) {
                    if !list.is_empty() && !list.iter().any(|v| v.as_str() == Some("client")) {
                        let at = list
                            .iter()
                            .position(|v| v.as_str() == Some("time"))
                            .map_or(0, |i| i + 1);
                        list.insert(at, serde_json::json!("client"));
                        conn.execute(
                            "UPDATE settings SET value = ?1 WHERE key = 'usage_table_columns'",
                            [value.to_string()],
                        )
                        .map_err(|e| AppError::Database(e.to_string()))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Insert missing bundled prices and return their IDs for cost backfill.
    pub fn ensure_model_pricing_seeded(&self) -> Result<Vec<String>, AppError> {
        let conn = lock_conn!(self.conn);
        Self::ensure_model_pricing_seeded_on_conn(&conn)
    }

    pub(crate) fn ensure_model_pricing_seeded_on_conn(
        conn: &Connection,
    ) -> Result<Vec<String>, AppError> {
        let tiers = Self::bundled_long_context_prices()?;
        let metadata = Self::bundled_pricing_metadata()?;
        let mut seeded = Vec::new();
        // Fill missing estimates without overwriting custom prices.
        for [id, name, input, output, cache_read, cache_creation] in Self::bundled_model_prices()? {
            let inserted = conn
                .execute(
                    "INSERT OR IGNORE INTO model_pricing (model_id, display_name,
                 input_cost_per_million, output_cost_per_million,
                 cache_read_cost_per_million, cache_creation_cost_per_million, long_context, metadata)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![
                        id,
                        name,
                        input,
                        output,
                        cache_read,
                        cache_creation,
                        tiers
                            .get(&id)
                            .map(serde_json::to_string)
                            .transpose()
                            .map_err(|e| AppError::Config(e.to_string()))?,
                        metadata.get(&id).map(serde_json::to_string).transpose()
                            .map_err(|e| AppError::Config(e.to_string()))?
                    ],
                )
                .map_err(|error| AppError::Database(error.to_string()))?;
            if inserted > 0 {
                seeded.push(id);
            }
        }
        Ok(seeded)
    }

    pub(crate) fn bundled_model_prices() -> Result<Vec<[String; 6]>, AppError> {
        #[derive(serde::Deserialize)]
        struct BundledPricing {
            prices: Vec<[String; 6]>,
        }
        let bundled: BundledPricing = serde_json::from_str(include_str!(
            "../resources/model-pricing.json"
        ))
        .map_err(|error| AppError::Config(format!("Invalid bundled model pricing: {error}")))?;
        Ok(bundled.prices)
    }

    pub(crate) fn bundled_long_context_prices() -> Result<
        std::collections::BTreeMap<String, crate::services::model_pricing::LongContextPricing>,
        AppError,
    > {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct BundledPricing {
            long_context: std::collections::BTreeMap<
                String,
                crate::services::model_pricing::LongContextPricing,
            >,
        }
        serde_json::from_str::<BundledPricing>(include_str!("../resources/model-pricing.json"))
            .map(|bundled| bundled.long_context)
            .map_err(|e| AppError::Config(e.to_string()))
    }

    pub(crate) fn get_user_version(conn: &Connection) -> Result<i32, AppError> {
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| AppError::Database(error.to_string()))
    }

    pub(crate) fn get_application_id(conn: &Connection) -> Result<i32, AppError> {
        conn.query_row("PRAGMA application_id", [], |row| row.get(0))
            .map_err(|error| AppError::Database(error.to_string()))
    }

    pub(crate) fn set_user_version(conn: &Connection, version: i32) -> Result<(), AppError> {
        conn.pragma_update(None, "user_version", version)
            .map_err(|error| AppError::Database(error.to_string()))
    }

    pub(crate) fn set_application_id(conn: &Connection, id: i32) -> Result<(), AppError> {
        conn.pragma_update(None, "application_id", id)
            .map_err(|error| AppError::Database(error.to_string()))
    }

    #[cfg(test)]
    pub(crate) fn table_exists(conn: &Connection, table: &str) -> Result<bool, AppError> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |row| row.get(0),
        )
        .map_err(|error| AppError::Database(error.to_string()))
    }
}
