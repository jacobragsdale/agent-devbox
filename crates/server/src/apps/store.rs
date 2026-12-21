//! Records for managed applications and the operations that change them.
//!
//! The workspace side of an app (link, disk state, hold) stays on [`crate::store::Store`].
//! The methods for releases, grants, confirmations and deployer reports are in
//! `release_store_pg.rs`.

use agent_devbox_protocol::{AppState, EditorSession};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::store::StoreError;

/// The only data mode of the pilot.
pub const DATA_MODE_SYNTHETIC: &str = "synthetic";

/// `operations.kind` values.
pub mod op_kinds {
    pub const APP_CREATE: &str = "app.create";
    pub const APP_SAVE: &str = "app.save";
    pub const APP_RESTORE: &str = "app.restore";
    pub const RELEASE_CREATE: &str = "release.create";
    pub const RELEASE_PROMOTE: &str = "release.promote";
    pub const RELEASE_ROLLBACK: &str = "release.rollback";
    pub const ACCESS_CHANGE: &str = "access.change";
    pub const APP_REDISCOVER: &str = "app.rediscover";
}

/// `operations.unique_key` an app create holds for its slug, so two creates can never
/// provision two repositories for one slug and a slug is never reused.
pub fn slug_reservation_key(slug: &str) -> String {
    format!("app-slug:{slug}")
}

/// The last saved commit on the `draft` branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftPointer {
    pub commit: String,
    pub tree_digest: String,
    pub saved_at: DateTime<Utc>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorSessionRecord {
    pub id: String,
    pub holder_id: String,
    pub holder_upn: String,
    pub expires_at: DateTime<Utc>,
}

impl EditorSessionRecord {
    pub fn is_live(&self, now: DateTime<Utc>) -> bool {
        self.expires_at > now
    }

    pub fn view(&self) -> EditorSession {
        EditorSession {
            id: self.id.clone(),
            holder_upn: self.holder_upn.clone(),
            expires_at: self.expires_at,
        }
    }
}

/// Set by every rollback: the owner is asked whether to keep the draft or start from the
/// release production returned to. Cleared when a draft without newer work got its
/// checkpoint of that release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackPrompt {
    pub release: u32,
    /// The draft head at the rollback. The question stands while the draft is still here.
    pub draft_commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRecord {
    /// 12 lowercase alphanumerics. Immutable.
    pub id: String,
    pub slug: String,
    pub name: String,
    pub purpose: String,
    pub sbu: String,
    pub env_id: String,
    pub owner_id: String,
    pub owner_upn: String,
    /// Author name on saved commits.
    pub owner_name: String,
    pub state: AppState,
    pub pause_reason: Option<String>,
    pub paused_by_upn: Option<String>,
    pub paused_at: Option<DateTime<Utc>>,
    pub data_mode: String,
    pub repo_id: u64,
    pub repo_full_name: String,
    pub template: String,
    pub template_version: String,
    /// Frozen dependency paths of the template version at creation.
    pub frozen_paths: Vec<String>,
    /// The first commit, which holds the template's original frozen files.
    pub initial_commit: String,
    pub draft: DraftPointer,
    /// The stored session, live or expired. Use [`AppRecord::live_session`].
    pub editor_session: Option<EditorSessionRecord>,
    pub access_revision: u64,
    pub dev_revision: u64,
    pub prod_revision: u64,
    pub rollback_prompt: Option<RollbackPrompt>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AppRecord {
    pub fn live_session(&self, now: DateTime<Utc>) -> Option<&EditorSessionRecord> {
        self.editor_session.as_ref().filter(|s| s.is_live(now))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationState {
    Pending,
    Done,
    Failed,
}

impl OperationState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "pending" => Ok(Self::Pending),
            "done" => Ok(Self::Done),
            "failed" => Ok(Self::Failed),
            other => Err(StoreError::InvalidState(format!(
                "unknown operation state `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewOperation {
    pub actor_id: String,
    pub kind: String,
    pub request_id: String,
    pub app_id: Option<String>,
    pub unique_key: Option<String>,
    /// Everything the operation needs to be repeated exactly. Written before any
    /// source-host call.
    pub input: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OperationRecord {
    pub id: String,
    pub actor_id: String,
    pub kind: String,
    pub request_id: String,
    pub app_id: Option<String>,
    pub unique_key: Option<String>,
    pub state: OperationState,
    pub input: Value,
    /// Intermediate results, such as the commit ID, merged key by key.
    pub progress: Value,
    /// Final result (`Done`) or error (`Failed`).
    pub result: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// App records, over the same pool as [`crate::store::Store`], which owns
/// the migrations.
#[derive(Clone)]
pub struct AppStore {
    pub(crate) pool: PgPool,
}

impl AppStore {
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }
}

pub(crate) const APP_COLS: &str = "id, slug, name, purpose, sbu, env_id, owner_id, owner_upn, owner_name, \
    state, pause_reason, paused_by_upn, paused_at, data_mode, repo_id, repo_full_name, template, \
    template_version, frozen_paths, initial_commit, draft_commit, draft_tree_digest, draft_saved_at, \
    draft_message, editor_session_id, editor_session_holder_id, editor_session_holder_upn, \
    editor_session_expires_at, access_revision, dev_revision, prod_revision, rollback_release, \
    rollback_draft_commit, created_at, updated_at";

const OP_COLS: &str = "id, actor_id, kind, request_id, app_id, unique_key, state, input, \
    progress, result, created_at, updated_at";

pub(crate) fn app_state_to_str(state: AppState) -> &'static str {
    match state {
        AppState::Active => "active",
        AppState::Paused => "paused",
    }
}

fn app_state_from_str(raw: &str) -> Result<AppState, StoreError> {
    match raw {
        "active" => Ok(AppState::Active),
        "paused" => Ok(AppState::Paused),
        other => Err(StoreError::InvalidState(format!(
            "unknown app state `{other}`"
        ))),
    }
}

pub(crate) fn to_u64(raw: i64) -> u64 {
    raw.max(0) as u64
}

pub(crate) fn row_to_app(row: &sqlx::postgres::PgRow) -> Result<AppRecord, StoreError> {
    let frozen: Value = row.try_get("frozen_paths")?;
    let frozen_paths: Vec<String> = serde_json::from_value(frozen)
        .map_err(|e| StoreError::InvalidState(format!("frozen_paths: {e}")))?;
    let session_id: Option<String> = row.try_get("editor_session_id")?;
    let editor_session = match session_id {
        Some(id) => Some(EditorSessionRecord {
            id,
            holder_id: row
                .try_get::<Option<String>, _>("editor_session_holder_id")?
                .unwrap_or_default(),
            holder_upn: row
                .try_get::<Option<String>, _>("editor_session_holder_upn")?
                .unwrap_or_default(),
            expires_at: row
                .try_get::<Option<DateTime<Utc>>, _>("editor_session_expires_at")?
                .ok_or_else(|| StoreError::InvalidState("session without expiry".into()))?,
        }),
        None => None,
    };
    let state: String = row.try_get("state")?;
    let rollback_release: Option<i32> = row.try_get("rollback_release")?;
    let rollback_draft: Option<String> = row.try_get("rollback_draft_commit")?;
    let rollback_prompt = match (rollback_release, rollback_draft) {
        (Some(release), Some(draft_commit)) => Some(RollbackPrompt {
            release: release.max(0) as u32,
            draft_commit,
        }),
        _ => None,
    };
    Ok(AppRecord {
        id: row.try_get("id")?,
        slug: row.try_get("slug")?,
        name: row.try_get("name")?,
        purpose: row.try_get("purpose")?,
        sbu: row.try_get("sbu")?,
        env_id: row.try_get("env_id")?,
        owner_id: row.try_get("owner_id")?,
        owner_upn: row.try_get("owner_upn")?,
        owner_name: row.try_get("owner_name")?,
        state: app_state_from_str(&state)?,
        pause_reason: row.try_get("pause_reason")?,
        paused_by_upn: row.try_get("paused_by_upn")?,
        paused_at: row.try_get("paused_at")?,
        data_mode: row.try_get("data_mode")?,
        repo_id: to_u64(row.try_get("repo_id")?),
        repo_full_name: row.try_get("repo_full_name")?,
        template: row.try_get("template")?,
        template_version: row.try_get("template_version")?,
        frozen_paths,
        initial_commit: row.try_get("initial_commit")?,
        draft: DraftPointer {
            commit: row.try_get("draft_commit")?,
            tree_digest: row.try_get("draft_tree_digest")?,
            saved_at: row.try_get("draft_saved_at")?,
            message: row.try_get("draft_message")?,
        },
        editor_session,
        access_revision: to_u64(row.try_get("access_revision")?),
        dev_revision: to_u64(row.try_get("dev_revision")?),
        prod_revision: to_u64(row.try_get("prod_revision")?),
        rollback_prompt,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn row_to_op(row: &sqlx::postgres::PgRow) -> Result<OperationRecord, StoreError> {
    let state: String = row.try_get("state")?;
    Ok(OperationRecord {
        id: row.try_get("id")?,
        actor_id: row.try_get("actor_id")?,
        kind: row.try_get("kind")?,
        request_id: row.try_get("request_id")?,
        app_id: row.try_get("app_id")?,
        unique_key: row.try_get("unique_key")?,
        state: OperationState::parse(&state)?,
        input: row.try_get("input")?,
        progress: row.try_get("progress")?,
        result: row.try_get("result")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub(crate) fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

/// `%q%` for `ILIKE`, with the pattern characters of `q` escaped.
fn like_pattern(q: &str) -> String {
    let mut out = String::with_capacity(q.len() + 2);
    out.push('%');
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

impl AppStore {
    /// Inserts the operation, or returns the existing one with the same
    /// `(actor_id, kind, request_id)` and `false`. Fails with `Conflict` when another
    /// operation already holds `unique_key`.
    pub async fn begin_operation(
        &self,
        new: NewOperation,
    ) -> Result<(OperationRecord, bool), StoreError> {
        let mut tx = self.pool.begin().await?;
        // Serializes retries of one request, so the lookup and the insert cannot race.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1 || '/' || $2 || '/' || $3))")
            .bind(&new.actor_id)
            .bind(&new.kind)
            .bind(&new.request_id)
            .execute(&mut *tx)
            .await?;
        let sql = format!(
            "SELECT {OP_COLS} FROM operations WHERE actor_id = $1 AND kind = $2 AND request_id = $3"
        );
        if let Some(row) = sqlx::query(&sql)
            .bind(&new.actor_id)
            .bind(&new.kind)
            .bind(&new.request_id)
            .fetch_optional(&mut *tx)
            .await?
        {
            return Ok((row_to_op(&row)?, false));
        }
        let sql = format!(
            "INSERT INTO operations (id, actor_id, kind, request_id, app_id, unique_key, state, input) \
             VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7) RETURNING {OP_COLS}"
        );
        let inserted = sqlx::query(&sql)
            .bind(Uuid::new_v4().to_string())
            .bind(&new.actor_id)
            .bind(&new.kind)
            .bind(&new.request_id)
            .bind(&new.app_id)
            .bind(&new.unique_key)
            .bind(&new.input)
            .fetch_one(&mut *tx)
            .await;
        let row = match inserted {
            Ok(row) => row,
            Err(err) if is_unique_violation(&err) => {
                return Err(StoreError::Conflict(format!(
                    "`{}` is already reserved",
                    new.unique_key.unwrap_or_default()
                )));
            }
            Err(err) => return Err(err.into()),
        };
        tx.commit().await?;
        Ok((row_to_op(&row)?, true))
    }

    pub async fn get_operation(
        &self,
        actor_id: &str,
        kind: &str,
        request_id: &str,
    ) -> Result<Option<OperationRecord>, StoreError> {
        let sql = format!(
            "SELECT {OP_COLS} FROM operations WHERE actor_id = $1 AND kind = $2 AND request_id = $3"
        );
        let row = sqlx::query(&sql)
            .bind(actor_id)
            .bind(kind)
            .bind(request_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_op).transpose()
    }

    /// Merges the keys of `progress` into the operation's progress.
    pub async fn record_operation_progress(
        &self,
        op_id: &str,
        progress: Value,
    ) -> Result<OperationRecord, StoreError> {
        let sql = format!(
            "UPDATE operations SET progress = progress || $2, updated_at = NOW() \
             WHERE id = $1 RETURNING {OP_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(op_id)
            .bind(&progress)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::Missing("operation"))?;
        row_to_op(&row)
    }

    /// Ends a pending operation. One that a concurrent retry already ended keeps its first
    /// answer; that record is returned.
    pub async fn finish_operation(
        &self,
        op_id: &str,
        state: OperationState,
        result: Value,
    ) -> Result<OperationRecord, StoreError> {
        let sql = format!(
            "UPDATE operations SET state = $2, result = $3, updated_at = NOW() \
             WHERE id = $1 AND state = 'pending' RETURNING {OP_COLS}"
        );
        let ended = sqlx::query(&sql)
            .bind(op_id)
            .bind(state.as_str())
            .bind(&result)
            .fetch_optional(&self.pool)
            .await?;
        let row = match ended {
            Some(row) => row,
            None => sqlx::query(&format!("SELECT {OP_COLS} FROM operations WHERE id = $1"))
                .bind(op_id)
                .fetch_optional(&self.pool)
                .await?
                .ok_or(StoreError::Missing("operation"))?,
        };
        row_to_op(&row)
    }

    /// Unfinished operations of one app, oldest first.
    pub async fn list_pending_operations(
        &self,
        app_id: &str,
    ) -> Result<Vec<OperationRecord>, StoreError> {
        let sql = format!(
            "SELECT {OP_COLS} FROM operations WHERE app_id = $1 AND state = 'pending' \
             ORDER BY created_at ASC"
        );
        let rows = sqlx::query(&sql).bind(app_id).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_op).collect()
    }

    /// True when an app has the slug or an operation has reserved it.
    pub async fn slug_taken(&self, slug: &str) -> Result<bool, StoreError> {
        let row = sqlx::query(
            "SELECT EXISTS (SELECT 1 FROM apps WHERE slug = $1) \
                 OR EXISTS (SELECT 1 FROM operations WHERE unique_key = $2) AS taken",
        )
        .bind(slug)
        .bind(slug_reservation_key(slug))
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get("taken")?)
    }

    /// Inserts the app and marks its create operation done in one transaction. Inserting
    /// the same app ID again returns the stored row.
    pub async fn insert_app(
        &self,
        app: AppRecord,
        op_id: &str,
        result: Value,
    ) -> Result<AppRecord, StoreError> {
        let mut tx = self.pool.begin().await?;
        let sql = format!("SELECT {APP_COLS} FROM apps WHERE id = $1");
        if let Some(row) = sqlx::query(&sql)
            .bind(&app.id)
            .fetch_optional(&mut *tx)
            .await?
        {
            return row_to_app(&row);
        }
        let frozen = serde_json::to_value(&app.frozen_paths)
            .map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let sql = format!(
            "INSERT INTO apps (id, slug, name, purpose, sbu, env_id, owner_id, owner_upn, owner_name, \
                state, data_mode, repo_id, repo_full_name, template, template_version, frozen_paths, \
                initial_commit, draft_commit, draft_tree_digest, draft_saved_at, draft_message, \
                access_revision, dev_revision, prod_revision, created_at, updated_at, pause_reason, \
                paused_by_upn, paused_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
                $18, $19, $20, $21, $22, $23, $24, $25, $25, $26, $27, $28) \
             RETURNING {APP_COLS}"
        );
        let inserted = sqlx::query(&sql)
            .bind(&app.id)
            .bind(&app.slug)
            .bind(&app.name)
            .bind(&app.purpose)
            .bind(&app.sbu)
            .bind(&app.env_id)
            .bind(&app.owner_id)
            .bind(&app.owner_upn)
            .bind(&app.owner_name)
            .bind(app_state_to_str(app.state))
            .bind(&app.data_mode)
            .bind(app.repo_id as i64)
            .bind(&app.repo_full_name)
            .bind(&app.template)
            .bind(&app.template_version)
            .bind(&frozen)
            .bind(&app.initial_commit)
            .bind(&app.draft.commit)
            .bind(&app.draft.tree_digest)
            .bind(app.draft.saved_at)
            .bind(&app.draft.message)
            .bind(app.access_revision as i64)
            .bind(app.dev_revision as i64)
            .bind(app.prod_revision as i64)
            .bind(app.created_at)
            .bind(&app.pause_reason)
            .bind(&app.paused_by_upn)
            .bind(app.paused_at)
            .fetch_one(&mut *tx)
            .await;
        let row = match inserted {
            Ok(row) => row,
            Err(err) if is_unique_violation(&err) => {
                return Err(StoreError::Conflict(format!(
                    "slug `{}` or repository {} already belongs to an app",
                    app.slug, app.repo_id
                )));
            }
            Err(err) => return Err(err.into()),
        };
        let done = sqlx::query(
            "UPDATE operations SET state = 'done', result = $2, updated_at = NOW() WHERE id = $1",
        )
        .bind(op_id)
        .bind(&result)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::Missing("operation"));
        }
        tx.commit().await?;
        row_to_app(&row)
    }

    /// By immutable ID or by slug.
    pub async fn get_app(&self, id_or_slug: &str) -> Result<Option<AppRecord>, StoreError> {
        let sql = format!(
            "SELECT {APP_COLS} FROM apps WHERE id = $1 OR slug = $1 ORDER BY (id = $1) DESC LIMIT 1"
        );
        let row = sqlx::query(&sql)
            .bind(id_or_slug)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_app).transpose()
    }

    /// The owner's apps, oldest first. `query` matches name, slug or purpose,
    /// case-insensitively.
    pub async fn list_apps_for_owner(
        &self,
        owner_id: &str,
        query: Option<&str>,
    ) -> Result<Vec<AppRecord>, StoreError> {
        let sql = format!(
            "SELECT {APP_COLS} FROM apps WHERE owner_id = $1 \
             AND ($2::text IS NULL OR name ILIKE $2 OR slug ILIKE $2 OR purpose ILIKE $2) \
             ORDER BY created_at ASC, id ASC"
        );
        let rows = sqlx::query(&sql)
            .bind(owner_id)
            .bind(query.map(like_pattern))
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(row_to_app).collect()
    }

    pub async fn list_apps(&self) -> Result<Vec<AppRecord>, StoreError> {
        let sql = format!("SELECT {APP_COLS} FROM apps ORDER BY created_at ASC, id ASC");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_app).collect()
    }

    /// Moves the draft pointer from `expected_old` to `draft` (a pointer already at
    /// `draft.commit` is accepted) and, in the same transaction, marks `finish` done with
    /// its result. Any other current pointer is `Conflict`.
    pub async fn advance_draft(
        &self,
        app_id: &str,
        expected_old: &str,
        draft: DraftPointer,
        finish: Option<(&str, Value)>,
    ) -> Result<AppRecord, StoreError> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "UPDATE apps SET draft_commit = $3, draft_tree_digest = $4, draft_saved_at = $5, \
                draft_message = $6, updated_at = NOW() \
             WHERE id = $1 AND draft_commit IN ($2, $3) RETURNING {APP_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(app_id)
            .bind(expected_old)
            .bind(&draft.commit)
            .bind(&draft.tree_digest)
            .bind(draft.saved_at)
            .bind(&draft.message)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            let current: Option<(String,)> =
                sqlx::query_as("SELECT draft_commit FROM apps WHERE id = $1")
                    .bind(app_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            return Err(match current {
                Some((commit,)) => StoreError::Conflict(format!("draft is at {commit}")),
                None => StoreError::Missing("app"),
            });
        };
        if let Some((op_id, result)) = finish {
            let done = sqlx::query(
                "UPDATE operations SET state = 'done', result = $2, updated_at = NOW() WHERE id = $1",
            )
            .bind(op_id)
            .bind(&result)
            .execute(&mut *tx)
            .await?;
            if done.rows_affected() == 0 {
                return Err(StoreError::Missing("operation"));
            }
        }
        tx.commit().await?;
        row_to_app(&row)
    }

    pub async fn clear_rollback_prompt(&self, app_id: &str) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE apps SET rollback_release = NULL, rollback_draft_commit = NULL WHERE id = $1",
        )
        .bind(app_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Replaces the writer session when the stored session ID is still `expected`
    /// (`None`: no session stored). Otherwise `Conflict`.
    pub async fn set_editor_session(
        &self,
        app_id: &str,
        expected: Option<&str>,
        session: Option<EditorSessionRecord>,
    ) -> Result<AppRecord, StoreError> {
        let sql = format!(
            "UPDATE apps SET editor_session_id = $3, editor_session_holder_id = $4, \
                editor_session_holder_upn = $5, editor_session_expires_at = $6, updated_at = NOW() \
             WHERE id = $1 AND editor_session_id IS NOT DISTINCT FROM $2 RETURNING {APP_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(app_id)
            .bind(expected)
            .bind(session.as_ref().map(|s| s.id.clone()))
            .bind(session.as_ref().map(|s| s.holder_id.clone()))
            .bind(session.as_ref().map(|s| s.holder_upn.clone()))
            .bind(session.as_ref().map(|s| s.expires_at))
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => row_to_app(&row),
            None => {
                let exists: Option<(String,)> = sqlx::query_as("SELECT id FROM apps WHERE id = $1")
                    .bind(app_id)
                    .fetch_optional(&self.pool)
                    .await?;
                Err(match exists {
                    Some(_) => StoreError::Conflict("writer session changed".into()),
                    None => StoreError::Missing("app"),
                })
            }
        }
    }

    /// Pushes a live session's expiry out to at least `until`. Returns the session when
    /// one was live at `now`.
    pub async fn extend_editor_session(
        &self,
        app_id: &str,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Option<EditorSessionRecord>, StoreError> {
        let sql = format!(
            "UPDATE apps SET editor_session_expires_at = GREATEST(editor_session_expires_at, $3) \
             WHERE id = $1 AND editor_session_id IS NOT NULL AND editor_session_expires_at > $2 \
             RETURNING {APP_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(app_id)
            .bind(now)
            .bind(until)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some(row) => row_to_app(&row)?.editor_session,
            None => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns_escape_wildcards() {
        assert_eq!(like_pattern("a%b_c\\"), "%a\\%b\\_c\\\\%");
    }
}
