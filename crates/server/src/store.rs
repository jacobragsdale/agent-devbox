use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Row};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("{0}")]
    Conflict(String),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("invalid stored state: {0}")]
    InvalidState(String),
    #[error("{0} not found")]
    Missing(&'static str),
}

#[derive(Debug, Clone)]
pub struct AuditEventRecord {
    pub id: String,
    pub actor_id: String,
    pub actor_upn: String,
    pub action: String,
    pub allowed: bool,
    pub detail_json: Value,
    pub created_at: DateTime<Utc>,
}

impl AuditEventRecord {
    pub fn new(
        actor_id: impl Into<String>,
        actor_upn: impl Into<String>,
        action: impl Into<String>,
        allowed: bool,
        detail_json: Value,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            actor_id: actor_id.into(),
            actor_upn: actor_upn.into(),
            action: action.into(),
            allowed,
            detail_json,
            created_at: Utc::now(),
        }
    }
}

/// PostgreSQL-backed `Store` using runtime queries (no compile-time `query!` macros).
#[derive(Clone)]
pub struct Store {
    pool: PgPool,
}

impl Store {
    pub async fn connect_and_migrate(database_url: &str) -> Result<Self, StoreError> {
        let pool = PgPool::connect(database_url).await?;
        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }

    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Applies the numbered migrations in order, each once. Each runs in its own
    /// transaction under an advisory lock, so replicas starting together apply it once.
    pub async fn migrate(&self) -> Result<(), StoreError> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS _adb_schema_migrations (
                version BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .execute(&self.pool)
        .await?;

        for (version, name, sql) in MIGRATIONS {
            let mut tx = self.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(MIGRATION_LOCK_KEY)
                .execute(&mut *tx)
                .await?;
            let applied: Option<(i64,)> =
                sqlx::query_as("SELECT version FROM _adb_schema_migrations WHERE version = $1")
                    .bind(version)
                    .fetch_optional(&mut *tx)
                    .await?;
            if applied.is_none() {
                sqlx::raw_sql(sql).execute(&mut *tx).await?;
                sqlx::query(
                    "INSERT INTO _adb_schema_migrations (version, name) VALUES ($1, $2) \
                     ON CONFLICT (version) DO NOTHING",
                )
                .bind(version)
                .bind(name)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        }
        Ok(())
    }

    pub async fn record_audit(&self, event: AuditEventRecord) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO audit_events (id, actor_id, actor_upn, action, allowed, detail_json, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(&event.id)
        .bind(&event.actor_id)
        .bind(&event.actor_upn)
        .bind(&event.action)
        .bind(event.allowed)
        .bind(&event.detail_json)
        .bind(event.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_audit_events(
        &self,
        limit: usize,
    ) -> Result<Vec<AuditEventRecord>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, actor_id, actor_upn, action, allowed, detail_json, created_at \
             FROM audit_events ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit.min(1000) as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut events: Vec<AuditEventRecord> = rows
            .into_iter()
            .map(|r| -> Result<AuditEventRecord, sqlx::Error> {
                Ok(AuditEventRecord {
                    id: r.try_get("id")?,
                    actor_id: r.try_get("actor_id")?,
                    actor_upn: r.try_get("actor_upn")?,
                    action: r.try_get("action")?,
                    allowed: r.try_get("allowed")?,
                    detail_json: r.try_get("detail_json")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect::<Result<_, _>>()?;
        events.reverse();
        Ok(events)
    }
}

/// Numbered migrations, applied in order. Never edit one that has shipped; add the next.
const MIGRATIONS: &[(i64, &str, &str)] = &[
    (
        1,
        "0001_initial",
        include_str!("../migrations/0001_initial.sql"),
    ),
    (2, "0002_apps", include_str!("../migrations/0002_apps.sql")),
    (
        3,
        "0003_apps_release",
        include_str!("../migrations/0003_apps_release.sql"),
    ),
    (
        4,
        "0004_apps_hardening",
        include_str!("../migrations/0004_apps_hardening.sql"),
    ),
    (
        5,
        "0005_no_workspaces",
        include_str!("../migrations/0005_no_workspaces.sql"),
    ),
];

/// Arbitrary constant shared by every API replica.
const MIGRATION_LOCK_KEY: i64 = 0x0adb_5c4e_3a00;
