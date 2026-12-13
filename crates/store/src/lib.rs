//! The narrow persistence boundary for Jarvis Core.
//!
//! Core connects to a remote SurrealDB instance over a private websocket.  It
//! deliberately does not expose generic query execution to domain callers:
//! identity, approvals and audit code own their typed repository operations.
//! This module only owns connection setup and the versioned baseline schema.

use crate::serde_bridge::{CheckCause, TakeExt};
use surrealdb::{engine::remote::ws::Ws, opt::auth::Database as DatabaseAuth, Surreal};

#[cfg(test)]
mod migration_tests;
pub mod serde_bridge;

#[derive(serde::Deserialize)]
struct SchemaVersion {
    version: i64,
}

/// Database failures are intentionally opaque to HTTP callers.  The API logs
/// the underlying error, while external responses remain generic.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database connection failed")]
    Connect(#[source] Box<surrealdb::Error>),
    #[error("database authentication failed")]
    Authenticate(#[source] Box<surrealdb::Error>),
    #[error("database schema migration failed")]
    Schema(#[source] Box<surrealdb::Error>),
    #[error("unsupported Jarvis schema version {0}")]
    UnsupportedSchema(i64),
}

impl StoreError {
    pub fn connect(error: surrealdb::Error) -> Self {
        Self::Connect(Box::new(error))
    }

    pub fn authenticate(error: surrealdb::Error) -> Self {
        Self::Authenticate(Box::new(error))
    }

    pub fn schema(error: surrealdb::Error) -> Self {
        Self::Schema(Box::new(error))
    }
}

/// Private, authenticated SurrealDB connection used by Jarvis Core.
pub type Database = Surreal<surrealdb::engine::remote::ws::Client>;

/// Connect to the configured private SurrealDB websocket endpoint and select
/// the supplied namespace/database. Production provisioning creates a
/// database-scoped principal; Core must never receive the SurrealDB root
/// credential.
pub async fn connect(
    endpoint: &str,
    namespace: &str,
    database: &str,
    username: &str,
    password: &str,
) -> Result<Database, StoreError> {
    let db = Surreal::new::<Ws>(endpoint)
        .await
        .map_err(StoreError::connect)?;
    db.signin(DatabaseAuth {
        namespace: namespace.to_owned(),
        database: database.to_owned(),
        username: username.to_owned(),
        password: password.to_owned(),
    })
    .await
    .map_err(StoreError::authenticate)?;
    db.use_ns(namespace)
        .use_db(database)
        .await
        .map_err(StoreError::connect)?;
    Ok(db)
}

/// The current schema version, or `None` on an empty database. SurrealDB 3.x
/// errors on a read from a table that does not exist (2.x returns nothing), so
/// look the table up first; `INFO FOR DB` works on both.
async fn schema_version(db: &Database) -> Result<Option<SchemaVersion>, StoreError> {
    #[derive(serde::Deserialize)]
    struct DbInfo {
        tables: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
    }
    let info: Option<DbInfo> = db
        .query("INFO FOR DB")
        .await
        .map_err(StoreError::schema)?
        .take_serde(0)
        .map_err(StoreError::schema)?;
    if !info.is_some_and(|info| info.tables.contains_key("schema_version")) {
        return Ok(None);
    }
    db.query("SELECT version FROM schema_version:baseline")
        .await
        .map_err(StoreError::schema)?
        .take_serde(0)
        .map_err(StoreError::schema)
}

/// Apply the checked-in schema as a single database transaction. A failure
/// aborts startup; continuing with a partly-defined security schema would be
/// unsafe. This is an idempotent baseline for the empty, pre-production Home
/// Node only. Later schema changes must be explicit, versioned migrations.
///
/// SurrealDB 2.x builds an index over existing rows in transactions of its
/// own, outside the migration's transaction, and production runs RocksDB,
/// which fails the migration's commit when those writes overlap its own
/// (schema 0021, v0.0.87). In a migration, therefore:
/// - never remove or overwrite an index and define it again under the same
///   name: give the new index a new name;
/// - never write rows of a populated table in the same migration that
///   defines an index on it;
/// - avoid `DEFINE INDEX OVERWRITE` on a populated table.
pub async fn apply_baseline_schema(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 27) {
        return Ok(());
    }
    apply_through_twentysix(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0027_usage_routing.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_twentysix(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 26) {
        return Ok(());
    }
    apply_through_twentyfive(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0026_memecoin_signals.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_twentyfive(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 25) {
        return Ok(());
    }
    apply_through_twentyfour(db).await?;
    db.query(include_str!("../../../schema/surreal/0025_memories.surql"))
        .await
        .map_err(StoreError::schema)?
        .check_cause()
        .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_twentyfour(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 24) {
        return Ok(());
    }
    apply_through_twentythree(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0024_chat_summary.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_twentythree(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 23) {
        return Ok(());
    }
    apply_through_twentytwo(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0023_crypto_wallets.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_twentytwo(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 22) {
        return Ok(());
    }
    apply_through_twentyone(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0022_health_review.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_twentyone(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 21) {
        return Ok(());
    }
    apply_through_twenty(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0021_jobs_via_chat.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_twenty(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 20) {
        return Ok(());
    }
    apply_through_nineteen(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0020_chat_photos.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_nineteen(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 19) {
        return Ok(());
    }
    apply_through_eighteen(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0019_scheduled_jobs.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_eighteen(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 18) {
        return Ok(());
    }
    apply_through_seventeen(db).await?;
    db.query(include_str!("../../../schema/surreal/0018_roadmaps.surql"))
        .await
        .map_err(StoreError::schema)?
        .check_cause()
        .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_seventeen(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 17) {
        return Ok(());
    }
    apply_through_sixteen(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0017_memecoin_strategies.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_sixteen(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 16) {
        return Ok(());
    }
    apply_through_fifteen(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0016_session_password_anchor.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_fifteen(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 15) {
        return Ok(());
    }
    apply_through_fourteen(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0015_ibkr_portfolio.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_fourteen(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 14) {
        return Ok(());
    }
    apply_through_thirteen(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0014_memecoin_paper.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_thirteen(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 13) {
        return Ok(());
    }
    apply_through_twelve(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0013_pairing_request_details.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_twelve(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 12) {
        return Ok(());
    }
    apply_through_eleven(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0012_device_push_targets.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_eleven(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 11) {
        return Ok(());
    }
    apply_through_ten(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0011_account_recovery.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_ten(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 10) {
        return Ok(());
    }
    apply_through_nine(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0010_coding_reservations.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_nine(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 9) {
        return Ok(());
    }
    apply_through_eight(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0009_coding_runs.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_eight(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 8) {
        return Ok(());
    }
    apply_through_seven(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0008_account_passwords.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_seven(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if current.is_some_and(|v| v.version == 7) {
        return Ok(());
    }
    apply_through_six(db).await?;
    db.query(include_str!(
        "../../../schema/surreal/0007_assistant_runs.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

async fn apply_through_six(db: &Database) -> Result<(), StoreError> {
    let current = schema_version(db).await?;
    if let Some(current) = current {
        if current.version == 6 {
            return Ok(());
        }
        if current.version == 5 {
            db.query(include_str!(
                "../../../schema/surreal/0006_coding_sessions.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            return Ok(());
        }
        if current.version == 4 {
            db.query(include_str!(
                "../../../schema/surreal/0005_owner_brain_preferences.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0006_coding_sessions.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            return Ok(());
        }
        if current.version == 3 {
            db.query(include_str!(
                "../../../schema/surreal/0004_llm_routing_telemetry.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0005_owner_brain_preferences.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0006_coding_sessions.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            return Ok(());
        }
        if current.version == 2 {
            db.query(include_str!(
                "../../../schema/surreal/0003_llm_budget_reservations.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0004_llm_routing_telemetry.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0005_owner_brain_preferences.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0006_coding_sessions.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            return Ok(());
        }
        if current.version == 1 {
            db.query(include_str!(
                "../../../schema/surreal/0002_device_pairing.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0003_llm_budget_reservations.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0004_llm_routing_telemetry.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0005_owner_brain_preferences.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            db.query(include_str!(
                "../../../schema/surreal/0006_coding_sessions.surql"
            ))
            .await
            .map_err(StoreError::schema)?
            .check_cause()
            .map_err(StoreError::schema)?;
            return Ok(());
        }
        // An unknown schema must never be silently overwritten or downgraded.
        return Err(StoreError::UnsupportedSchema(current.version));
    }

    db.query(include_str!("../../../schema/surreal/0001_baseline.surql"))
        .await
        .map_err(StoreError::schema)?
        .check_cause()
        .map_err(StoreError::schema)?;
    db.query(include_str!(
        "../../../schema/surreal/0002_device_pairing.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    db.query(include_str!(
        "../../../schema/surreal/0003_llm_budget_reservations.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    db.query(include_str!(
        "../../../schema/surreal/0004_llm_routing_telemetry.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    db.query(include_str!(
        "../../../schema/surreal/0005_owner_brain_preferences.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    db.query(include_str!(
        "../../../schema/surreal/0006_coding_sessions.surql"
    ))
    .await
    .map_err(StoreError::schema)?
    .check_cause()
    .map_err(StoreError::schema)?;
    Ok(())
}

/// Database test fixtures. SurrealDB 4 refuses `USE` of a namespace or
/// database that was never defined, so fixtures define theirs first.
pub mod testing {
    use super::Database;

    fn identifier(name: &str) -> surrealdb::Result<&str> {
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            Ok(name)
        } else {
            Err(<surrealdb::Error as serde::de::Error>::custom(
                "fixture names are ASCII letters, digits and underscores",
            ))
        }
    }

    /// Define (if needed) and select `namespace` and `database`.
    pub async fn use_scratch(
        db: &Database,
        namespace: impl AsRef<str>,
        database: impl AsRef<str>,
    ) -> surrealdb::Result<()> {
        let namespace = identifier(namespace.as_ref())?;
        db.query(format!("DEFINE NAMESPACE IF NOT EXISTS {namespace}"))
            .await?
            .check()?;
        db.use_ns(namespace).await?;
        use_scratch_db(db, database).await
    }

    /// Define (if needed) and select `database` in the current namespace.
    pub async fn use_scratch_db(db: &Database, database: impl AsRef<str>) -> surrealdb::Result<()> {
        let database = identifier(database.as_ref())?;
        db.query(format!("DEFINE DATABASE IF NOT EXISTS {database}"))
            .await?
            .check()?;
        db.use_db(database).await?;
        Ok(())
    }
}
