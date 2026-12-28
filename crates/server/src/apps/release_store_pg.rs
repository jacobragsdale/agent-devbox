//! The release half of [`AppStore`]. Every method that decides authority runs in one
//! transaction and locks the app row first, so it serializes with every other change to
//! the same app.

use agent_devbox_protocol::{
    limits, AccessScope, AppState, BuildStatus, ConfirmationState, ObservedReport, RequestedState,
    Target,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{Postgres, Row, Transaction};

use super::release_store::{
    apply_observed, check_bound, decided, new_release_record, text, BoundCheck, BuildUpdate,
    ConfirmEffect, ConfirmationRecord, DecideOutcome, DecideRequest, GrantRecord, NewRelease,
    ObservedOutcome, ObservedUpdate, PauseInfo, ReleaseRecord, TargetRecord,
};
use super::store::{
    app_state_to_str, is_unique_violation, row_to_app, to_u64, AppRecord, AppStore, APP_COLS,
};
use crate::store::StoreError;

const RELEASE_COLS: &str = "app_id, number, release_id, source_commit, template_version, \
    build_status, build_message, build_run_id, build_run_attempt, build_artifact_name, build_url, \
    build_run_state, image_digest, evidence, dev_requested, dev_observed, dev_revision, \
    dev_expires_at, dev_observed_at, dev_message, dev_host, prod_requested, prod_observed, \
    prod_revision, prod_expires_at, prod_observed_at, prod_message, prod_host, dev_served_at, \
    prod_last_healthy_at, prod_published_revision, owner_confirmed_by, owner_confirmed_by_upn, \
    owner_confirmed_at, created_by, created_by_upn, created_at, updated_at, rediscovered, \
    dev_observed_revision, prod_observed_revision, prod_rollback, build_pipeline_commit";

const GRANT_COLS: &str = "id, app_id, scope, review_release, principal_kind, principal_id, \
    display_name, expires_at, granted_by, granted_by_upn, granted_at, confirmation_id, \
    suspended_at, suspended_reason";

const CONF_COLS: &str = "id, app_id, kind, state, required_role, requested_by, requested_by_upn, \
    summary, payload, access_revision, prod_revision, image_digest, release_number, operation_id, \
    parent_id, expires_at, decided_by, decided_by_upn, decided_at, created_at";

fn prefix(target: Target) -> &'static str {
    match target {
        Target::Dev => "dev",
        Target::Prod => "prod",
    }
}

fn row_target(row: &PgRow, p: &str) -> Result<TargetRecord, StoreError> {
    let requested: String = row.try_get(format!("{p}_requested").as_str())?;
    let observed: String = row.try_get(format!("{p}_observed").as_str())?;
    Ok(TargetRecord {
        requested: text::parse_requested(&requested)?,
        observed: text::parse_observed(&observed)?,
        revision: to_u64(row.try_get(format!("{p}_revision").as_str())?),
        observed_revision: row
            .try_get::<Option<i64>, _>(format!("{p}_observed_revision").as_str())?
            .map(to_u64),
        expires_at: row.try_get(format!("{p}_expires_at").as_str())?,
        observed_at: row.try_get(format!("{p}_observed_at").as_str())?,
        message: row.try_get(format!("{p}_message").as_str())?,
        host: row.try_get(format!("{p}_host").as_str())?,
    })
}

fn row_to_release(row: &PgRow) -> Result<ReleaseRecord, StoreError> {
    let build: String = row.try_get("build_status")?;
    let run_state: Option<String> = row.try_get("build_run_state")?;
    let number: i32 = row.try_get("number")?;
    Ok(ReleaseRecord {
        app_id: row.try_get("app_id")?,
        number: number.max(0) as u32,
        release_id: row.try_get("release_id")?,
        source_commit: row.try_get("source_commit")?,
        template_version: row.try_get("template_version")?,
        build: text::parse_build_status(&build)?,
        build_message: row.try_get("build_message")?,
        build_run_id: row.try_get::<Option<i64>, _>("build_run_id")?.map(to_u64),
        build_run_attempt: row
            .try_get::<Option<i32>, _>("build_run_attempt")?
            .map(|n| n.max(0) as u32),
        build_artifact_name: row.try_get("build_artifact_name")?,
        build_url: row.try_get("build_url")?,
        build_run_state: run_state
            .as_deref()
            .map(text::parse_run_state)
            .transpose()?,
        build_pipeline_commit: row.try_get("build_pipeline_commit")?,
        image_digest: row.try_get("image_digest")?,
        evidence: row.try_get("evidence")?,
        dev: row_target(row, "dev")?,
        prod: row_target(row, "prod")?,
        prod_rollback: row.try_get("prod_rollback")?,
        dev_served_at: row.try_get("dev_served_at")?,
        prod_last_healthy_at: row.try_get("prod_last_healthy_at")?,
        prod_published_revision: row
            .try_get::<Option<i64>, _>("prod_published_revision")?
            .map(to_u64),
        owner_confirmed_by: row.try_get("owner_confirmed_by")?,
        owner_confirmed_by_upn: row.try_get("owner_confirmed_by_upn")?,
        owner_confirmed_at: row.try_get("owner_confirmed_at")?,
        created_by: row.try_get("created_by")?,
        created_by_upn: row.try_get("created_by_upn")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        rediscovered: row.try_get("rediscovered")?,
    })
}

fn row_to_grant(row: &PgRow) -> Result<GrantRecord, StoreError> {
    let scope: String = row.try_get("scope")?;
    let kind: String = row.try_get("principal_kind")?;
    Ok(GrantRecord {
        id: row.try_get("id")?,
        app_id: row.try_get("app_id")?,
        scope: text::parse_scope(&scope, row.try_get("review_release")?)?,
        principal_kind: text::parse_principal_kind(&kind)?,
        principal_id: row.try_get("principal_id")?,
        display_name: row.try_get("display_name")?,
        expires_at: row.try_get("expires_at")?,
        granted_by: row.try_get("granted_by")?,
        granted_by_upn: row.try_get("granted_by_upn")?,
        granted_at: row.try_get("granted_at")?,
        confirmation_id: row.try_get("confirmation_id")?,
        suspended_at: row.try_get("suspended_at")?,
        suspended_reason: row.try_get("suspended_reason")?,
    })
}

fn row_to_conf(row: &PgRow) -> Result<ConfirmationRecord, StoreError> {
    let kind: String = row.try_get("kind")?;
    let state: String = row.try_get("state")?;
    let role: String = row.try_get("required_role")?;
    Ok(ConfirmationRecord {
        id: row.try_get("id")?,
        app_id: row.try_get("app_id")?,
        kind: text::parse_kind(&kind)?,
        state: text::parse_conf_state(&state)?,
        required_role: text::parse_role(&role)?,
        requested_by: row.try_get("requested_by")?,
        requested_by_upn: row.try_get("requested_by_upn")?,
        summary: row.try_get("summary")?,
        payload: row.try_get("payload")?,
        access_revision: to_u64(row.try_get("access_revision")?),
        prod_revision: row.try_get::<Option<i64>, _>("prod_revision")?.map(to_u64),
        image_digest: row.try_get("image_digest")?,
        release_number: row
            .try_get::<Option<i32>, _>("release_number")?
            .map(|n| n.max(0) as u32),
        operation_id: row.try_get("operation_id")?,
        parent_id: row.try_get("parent_id")?,
        expires_at: row.try_get("expires_at")?,
        decided_by: row.try_get("decided_by")?,
        decided_by_upn: row.try_get("decided_by_upn")?,
        decided_at: row.try_get("decided_at")?,
        created_at: row.try_get("created_at")?,
    })
}

async fn lock_app(
    tx: &mut Transaction<'_, Postgres>,
    app_id: &str,
) -> Result<AppRecord, StoreError> {
    let sql = format!("SELECT {APP_COLS} FROM apps WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(&sql)
        .bind(app_id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(StoreError::Missing("app"))?;
    row_to_app(&row)
}

async fn insert_release_row(
    tx: &mut Transaction<'_, Postgres>,
    r: &ReleaseRecord,
) -> Result<(), StoreError> {
    let sql = format!(
        "INSERT INTO releases ({RELEASE_COLS}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, \
            $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, \
            $28, $29, $30, $31, $32, $33, $34, $35, $36, $37, $38, $39, $40, $41, $42, $43)"
    );
    let result = sqlx::query(&sql)
        .bind(&r.app_id)
        .bind(r.number as i32)
        .bind(&r.release_id)
        .bind(&r.source_commit)
        .bind(&r.template_version)
        .bind(text::build_status(r.build))
        .bind(&r.build_message)
        .bind(r.build_run_id.map(|n| n as i64))
        .bind(r.build_run_attempt.map(|n| n as i32))
        .bind(&r.build_artifact_name)
        .bind(&r.build_url)
        .bind(r.build_run_state.map(text::run_state))
        .bind(&r.image_digest)
        .bind(&r.evidence)
        .bind(text::requested(r.dev.requested))
        .bind(text::observed(r.dev.observed))
        .bind(r.dev.revision as i64)
        .bind(r.dev.expires_at)
        .bind(r.dev.observed_at)
        .bind(&r.dev.message)
        .bind(&r.dev.host)
        .bind(text::requested(r.prod.requested))
        .bind(text::observed(r.prod.observed))
        .bind(r.prod.revision as i64)
        .bind(r.prod.expires_at)
        .bind(r.prod.observed_at)
        .bind(&r.prod.message)
        .bind(&r.prod.host)
        .bind(r.dev_served_at)
        .bind(r.prod_last_healthy_at)
        .bind(r.prod_published_revision.map(|n| n as i64))
        .bind(&r.owner_confirmed_by)
        .bind(&r.owner_confirmed_by_upn)
        .bind(r.owner_confirmed_at)
        .bind(&r.created_by)
        .bind(&r.created_by_upn)
        .bind(r.created_at)
        .bind(r.updated_at)
        .bind(r.rediscovered)
        .bind(r.dev.observed_revision.map(|n| n as i64))
        .bind(r.prod.observed_revision.map(|n| n as i64))
        .bind(r.prod_rollback)
        .bind(&r.build_pipeline_commit)
        .execute(&mut **tx)
        .await;
    match result {
        Ok(_) => Ok(()),
        Err(err) if is_unique_violation(&err) => Err(StoreError::Conflict(
            "release number, release ID or review host already taken".into(),
        )),
        Err(err) => Err(err.into()),
    }
}

/// Prod requests `stopped` for every release of `app_id` but `keep`, at `revision`: every
/// change of a request carries a revision the deployer has not stamped yet.
async fn stop_other_prod(
    tx: &mut Transaction<'_, Postgres>,
    app_id: &str,
    keep: u32,
    revision: i64,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE releases SET prod_requested = 'stopped', \
            prod_revision = GREATEST(prod_revision, $4), updated_at = $3 \
         WHERE app_id = $1 AND number <> $2 AND prod_requested = 'serve'",
    )
    .bind(app_id)
    .bind(keep as i32)
    .bind(now)
    .bind(revision)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The app's next dev revision. The caller holds the app's row lock.
async fn next_dev_revision(
    tx: &mut Transaction<'_, Postgres>,
    app_id: &str,
    now: DateTime<Utc>,
) -> Result<i64, StoreError> {
    let (revision,): (i64,) = sqlx::query_as(
        "UPDATE apps SET dev_revision = dev_revision + 1, updated_at = $2 \
         WHERE id = $1 RETURNING dev_revision",
    )
    .bind(app_id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(revision)
}

async fn write_decision(
    tx: &mut Transaction<'_, Postgres>,
    rec: &ConfirmationRecord,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE confirmations SET state = $2, decided_by = $3, decided_by_upn = $4, decided_at = $5 \
         WHERE id = $1",
    )
    .bind(&rec.id)
    .bind(text::conf_state(rec.state))
    .bind(&rec.decided_by)
    .bind(&rec.decided_by_upn)
    .bind(rec.decided_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn get_release_tx(
    tx: &mut Transaction<'_, Postgres>,
    app_id: &str,
    number: u32,
) -> Result<Option<ReleaseRecord>, StoreError> {
    let sql = format!("SELECT {RELEASE_COLS} FROM releases WHERE app_id = $1 AND number = $2");
    let row = sqlx::query(&sql)
        .bind(app_id)
        .bind(number as i32)
        .fetch_optional(&mut **tx)
        .await?;
    row.as_ref().map(row_to_release).transpose()
}

/// Writes a release's observed fields and promotion markers back, after the shared rules
/// changed them in memory.
async fn write_observed(
    tx: &mut Transaction<'_, Postgres>,
    r: &ReleaseRecord,
    target: Target,
) -> Result<(), StoreError> {
    let p = prefix(target);
    let t = r.target(target);
    let sql = format!(
        "UPDATE releases SET {p}_observed = $3, {p}_observed_at = $4, {p}_message = $5, \
            {p}_observed_revision = $6, dev_served_at = $7, prod_last_healthy_at = $8, \
            updated_at = $9 \
         WHERE app_id = $1 AND number = $2"
    );
    sqlx::query(&sql)
        .bind(&r.app_id)
        .bind(r.number as i32)
        .bind(text::observed(t.observed))
        .bind(t.observed_at)
        .bind(&t.message)
        .bind(t.observed_revision.map(|n| n as i64))
        .bind(r.dev_served_at)
        .bind(r.prod_last_healthy_at)
        .bind(r.updated_at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Every release requested to serve on `target` is re-requested at `revision`.
async fn stamp_serving(
    tx: &mut Transaction<'_, Postgres>,
    app_id: &str,
    target: Target,
    revision: i64,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let t = target.as_str();
    let sql = format!(
        "UPDATE releases SET {t}_revision = $3, updated_at = $2 \
         WHERE app_id = $1 AND {t}_requested = 'serve'"
    );
    sqlx::query(&sql)
        .bind(app_id)
        .bind(now)
        .bind(revision)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn supersede_all(
    tx: &mut Transaction<'_, Postgres>,
    app_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<u32, StoreError> {
    let done = sqlx::query(
        "UPDATE confirmations SET state = 'superseded', decided_at = $2 \
         WHERE state = 'pending' AND ($1::text IS NULL OR app_id = $1)",
    )
    .bind(app_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() as u32)
}

async fn suspend_all(
    tx: &mut Transaction<'_, Postgres>,
    now: DateTime<Utc>,
    reason: &str,
) -> Result<Vec<GrantRecord>, StoreError> {
    sqlx::query(
        "UPDATE grants SET suspended_at = $1, suspended_reason = $2 WHERE suspended_at IS NULL",
    )
    .bind(now)
    .bind(reason)
    .execute(&mut **tx)
    .await?;
    let sql =
        format!("SELECT {GRANT_COLS} FROM grants ORDER BY app_id ASC, granted_at ASC, id ASC");
    let rows = sqlx::query(&sql).fetch_all(&mut **tx).await?;
    rows.iter().map(row_to_grant).collect()
}

impl AppStore {
    /// Inserts a release with the next number, requests `serve` on dev at the app's next dev
    /// revision and, when another release of the app built the same commit and template
    /// version, reuses its image. Refused (`Conflict`) while the app is paused. A release
    /// ID that already exists returns that release and `false`. Records the number on
    /// `op_id`'s progress.
    pub async fn create_release(
        &self,
        new: NewRelease,
        op_id: &str,
    ) -> Result<(ReleaseRecord, bool), StoreError> {
        let mut tx = self.pool.begin().await?;
        let app = lock_app(&mut tx, &new.app_id).await?;
        let sql = format!("SELECT {RELEASE_COLS} FROM releases WHERE release_id = $1");
        if let Some(row) = sqlx::query(&sql)
            .bind(&new.release_id)
            .fetch_optional(&mut *tx)
            .await?
        {
            return Ok((row_to_release(&row)?, false));
        }
        if app.state != AppState::Active {
            return Err(StoreError::Conflict("the app is paused".into()));
        }
        let (max,): (Option<i32>,) =
            sqlx::query_as("SELECT MAX(number) FROM releases WHERE app_id = $1")
                .bind(&new.app_id)
                .fetch_one(&mut *tx)
                .await?;
        let number = max.unwrap_or(0).max(0) as u32 + 1;
        let sql = format!(
            "SELECT {RELEASE_COLS} FROM releases WHERE app_id = $1 AND source_commit = $2 \
               AND template_version = $3 AND build_status = 'built' AND image_digest IS NOT NULL \
             ORDER BY number DESC LIMIT 1"
        );
        let reuse = sqlx::query(&sql)
            .bind(&new.app_id)
            .bind(&new.source_commit)
            .bind(&new.template_version)
            .fetch_optional(&mut *tx)
            .await?
            .as_ref()
            .map(row_to_release)
            .transpose()?;
        if reuse.is_none() {
            // Builds run one after another, for everybody. An older version of this app that
            // is not built yet is not worth the wait of others.
            sqlx::query(
                "UPDATE releases SET build_status = 'failed', build_message = $2, \
                    dev_requested = 'stopped', updated_at = $3 \
                 WHERE app_id = $1 AND build_status IN ('pending', 'dispatched', 'running')",
            )
            .bind(&new.app_id)
            .bind(format!(
                "a newer version, release {number}, replaced it before it was built"
            ))
            .bind(new.now)
            .execute(&mut *tx)
            .await?;
            let (waiting,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM releases r JOIN apps a ON a.id = r.app_id \
                 WHERE a.owner_id = $1 AND r.build_status IN ('pending', 'dispatched', 'running')",
            )
            .bind(&app.owner_id)
            .fetch_one(&mut *tx)
            .await?;
            if waiting >= limits::UNBUILT_PER_OWNER {
                return Err(StoreError::Conflict(format!(
                    "{waiting} of your other apps are still being prepared; try again when one is done"
                )));
            }
        }
        let revision = app.dev_revision + 1;
        let record = new_release_record(&new, &app.slug, number, revision, reuse.as_ref());
        insert_release_row(&mut tx, &record).await?;
        sqlx::query("UPDATE apps SET dev_revision = $2, updated_at = $3 WHERE id = $1")
            .bind(&new.app_id)
            .bind(revision as i64)
            .bind(new.now)
            .execute(&mut *tx)
            .await?;
        let done = sqlx::query(
            "UPDATE operations SET progress = progress || $2, updated_at = NOW() WHERE id = $1",
        )
        .bind(op_id)
        .bind(json!({ "number": number }))
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::Missing("operation"));
        }
        tx.commit().await?;
        Ok((record, true))
    }

    pub async fn get_release(
        &self,
        app_id: &str,
        number: u32,
    ) -> Result<Option<ReleaseRecord>, StoreError> {
        let sql = format!("SELECT {RELEASE_COLS} FROM releases WHERE app_id = $1 AND number = $2");
        let row = sqlx::query(&sql)
            .bind(app_id)
            .bind(number as i32)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_release).transpose()
    }

    pub async fn get_release_by_id(
        &self,
        release_id: &str,
    ) -> Result<Option<ReleaseRecord>, StoreError> {
        let sql = format!("SELECT {RELEASE_COLS} FROM releases WHERE release_id = $1");
        let row = sqlx::query(&sql)
            .bind(release_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_release).transpose()
    }

    pub async fn find_release_by_dev_host(
        &self,
        host: &str,
    ) -> Result<Option<ReleaseRecord>, StoreError> {
        let sql = format!("SELECT {RELEASE_COLS} FROM releases WHERE dev_host = $1");
        let row = sqlx::query(&sql)
            .bind(host)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_release).transpose()
    }

    /// One app's releases, oldest first.
    pub async fn list_releases(&self, app_id: &str) -> Result<Vec<ReleaseRecord>, StoreError> {
        let sql =
            format!("SELECT {RELEASE_COLS} FROM releases WHERE app_id = $1 ORDER BY number ASC");
        let rows = sqlx::query(&sql).bind(app_id).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_release).collect()
    }

    /// Every release, by app and number.
    pub async fn list_all_releases(&self) -> Result<Vec<ReleaseRecord>, StoreError> {
        let sql = format!("SELECT {RELEASE_COLS} FROM releases ORDER BY app_id ASC, number ASC");
        let rows = sqlx::query(&sql).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_release).collect()
    }

    pub async fn update_build(
        &self,
        release_id: &str,
        update: BuildUpdate,
    ) -> Result<ReleaseRecord, StoreError> {
        let sql = format!(
            "UPDATE releases SET \
                build_status = CASE WHEN build_status = 'built' THEN build_status \
                                    ELSE COALESCE($2, build_status) END, \
                build_run_id = COALESCE($3, build_run_id), \
                build_run_attempt = COALESCE($4, build_run_attempt), \
                build_artifact_name = COALESCE($5, build_artifact_name), \
                build_url = COALESCE($6, build_url), \
                build_run_state = COALESCE($7, build_run_state), \
                build_message = CASE WHEN $9 THEN $8 ELSE build_message END, \
                build_pipeline_commit = COALESCE($10, build_pipeline_commit), \
                updated_at = NOW() \
             WHERE release_id = $1 RETURNING {RELEASE_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(release_id)
            .bind(update.status.map(text::build_status))
            .bind(update.run_id.map(|n| n as i64))
            .bind(update.run_attempt.map(|n| n as i32))
            .bind(update.artifact_name)
            .bind(update.url)
            .bind(update.run_state.map(text::run_state))
            .bind(update.message.clone().flatten())
            .bind(update.message.is_some())
            .bind(update.pipeline_commit)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(StoreError::Missing("release"))?;
        row_to_release(&row)
    }

    /// Marks the build `built` with its digest. Repeating it with the same digest is
    /// accepted; another digest is `Conflict`.
    pub async fn record_built(
        &self,
        release_id: &str,
        digest: &str,
        evidence: Value,
    ) -> Result<ReleaseRecord, StoreError> {
        let mut tx = self.pool.begin().await?;
        let app_id: Option<(String,)> =
            sqlx::query_as("SELECT app_id FROM releases WHERE release_id = $1")
                .bind(release_id)
                .fetch_optional(&mut *tx)
                .await?;
        let (app_id,) = app_id.ok_or(StoreError::Missing("release"))?;
        // App before release, the order every writer takes.
        lock_app(&mut tx, &app_id).await?;
        let sql = format!("SELECT {RELEASE_COLS} FROM releases WHERE release_id = $1 FOR UPDATE");
        let current = sqlx::query(&sql)
            .bind(release_id)
            .fetch_optional(&mut *tx)
            .await?
            .as_ref()
            .map(row_to_release)
            .transpose()?
            .ok_or(StoreError::Missing("release"))?;
        if current.build == BuildStatus::Built {
            return match current.image_digest.as_deref() {
                Some(d) if d == digest => Ok(current),
                _ => Err(StoreError::Conflict(
                    "the release is already built with another image".into(),
                )),
            };
        }
        let now = Utc::now();
        // The review becomes servable now: it needs a revision above any the deployer has
        // stamped for the app since the release was created.
        let dev_revision = if current.dev.requested == RequestedState::Serve {
            Some(next_dev_revision(&mut tx, &app_id, now).await?)
        } else {
            None
        };
        let sql = format!(
            "UPDATE releases SET build_status = 'built', image_digest = $2, evidence = $3, \
                build_message = NULL, dev_revision = COALESCE($4, dev_revision), updated_at = $5 \
             WHERE release_id = $1 RETURNING {RELEASE_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(release_id)
            .bind(digest)
            .bind(&evidence)
            .bind(dev_revision)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        row_to_release(&row)
    }

    /// Records what a deployer observed, by the rules of [`apply_observed`].
    pub async fn record_observed(
        &self,
        app_id: &str,
        number: u32,
        target: Target,
        update: ObservedUpdate,
    ) -> Result<ObservedOutcome, StoreError> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "SELECT {RELEASE_COLS} FROM releases WHERE app_id = $1 AND number = $2 FOR UPDATE"
        );
        let mut r = sqlx::query(&sql)
            .bind(app_id)
            .bind(number as i32)
            .fetch_optional(&mut *tx)
            .await?
            .as_ref()
            .map(row_to_release)
            .transpose()?
            .ok_or(StoreError::Missing("release"))?;
        if let Err(outcome) = apply_observed(&mut r, target, &update) {
            return Ok(outcome);
        }
        write_observed(&mut tx, &r, target).await?;
        tx.commit().await?;
        Ok(ObservedOutcome::Recorded(Box::new(r)))
    }

    /// Recovery: raises the app's revision on `target` to at least `at_least` and re-requests
    /// every release requested to serve there at it.
    pub async fn raise_revision(
        &self,
        app_id: &str,
        target: Target,
        at_least: u64,
    ) -> Result<(), StoreError> {
        let t = target.as_str();
        let mut tx = self.pool.begin().await?;
        lock_app(&mut tx, app_id).await?;
        let sql = format!(
            "UPDATE apps SET {t}_revision = GREATEST({t}_revision, $2), updated_at = NOW() \
             WHERE id = $1 RETURNING {t}_revision"
        );
        let (rev,): (i64,) = sqlx::query_as(&sql)
            .bind(app_id)
            .bind(at_least as i64)
            .fetch_one(&mut *tx)
            .await?;
        stamp_serving(&mut tx, app_id, target, rev, Utc::now()).await?;
        tx.commit().await?;
        Ok(())
    }

    /// `main` follows this release at `revision`.
    pub async fn mark_published(
        &self,
        app_id: &str,
        number: u32,
        revision: u64,
    ) -> Result<(), StoreError> {
        let done = sqlx::query(
            "UPDATE releases SET prod_published_revision = $3 WHERE app_id = $1 AND number = $2",
        )
        .bind(app_id)
        .bind(number as i32)
        .bind(revision as i64)
        .execute(&self.pool)
        .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::Missing("release"));
        }
        Ok(())
    }

    /// Requests `stopped` on dev for every review that expired by `now` and deletes their
    /// review grants. Returns the stopped releases.
    pub async fn stop_expired_reviews(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReleaseRecord>, StoreError> {
        let mut tx = self.pool.begin().await?;
        let app_ids: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT app_id FROM releases \
             WHERE dev_requested = 'serve' AND dev_expires_at <= $1 ORDER BY app_id",
        )
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        let mut stopped: Vec<ReleaseRecord> = Vec::new();
        // Apps are locked in ID order, so two passes cannot deadlock.
        for (app_id,) in app_ids {
            lock_app(&mut tx, &app_id).await?;
            let revision = next_dev_revision(&mut tx, &app_id, now).await?;
            let sql = format!(
                "UPDATE releases SET dev_requested = 'stopped', dev_revision = $3, updated_at = $1 \
                 WHERE app_id = $2 AND dev_requested = 'serve' AND dev_expires_at <= $1 \
                 RETURNING {RELEASE_COLS}"
            );
            let rows = sqlx::query(&sql)
                .bind(now)
                .bind(&app_id)
                .bind(revision)
                .fetch_all(&mut *tx)
                .await?;
            for row in &rows {
                stopped.push(row_to_release(row)?);
            }
        }
        for r in &stopped {
            sqlx::query(
                "DELETE FROM grants WHERE app_id = $1 AND scope = 'review' AND review_release = $2",
            )
            .bind(&r.app_id)
            .bind(r.number as i32)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        stopped.sort_by(|a, b| a.app_id.cmp(&b.app_id).then(a.number.cmp(&b.number)));
        Ok(stopped)
    }

    pub async fn save_observed_report(
        &self,
        target: Target,
        report: &ObservedReport,
        at: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let value =
            serde_json::to_value(report).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        sqlx::query(
            "INSERT INTO observed_reports (target, report, received_at) VALUES ($1, $2, $3) \
             ON CONFLICT (target) DO UPDATE SET report = EXCLUDED.report, \
                received_at = EXCLUDED.received_at",
        )
        .bind(target.as_str())
        .bind(&value)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_observed_report(
        &self,
        target: Target,
    ) -> Result<Option<(ObservedReport, DateTime<Utc>)>, StoreError> {
        let row: Option<(Value, DateTime<Utc>)> =
            sqlx::query_as("SELECT report, received_at FROM observed_reports WHERE target = $1")
                .bind(target.as_str())
                .fetch_optional(&self.pool)
                .await?;
        match row {
            Some((value, at)) => {
                let report = serde_json::from_value(value)
                    .map_err(|e| StoreError::InvalidState(format!("observed report: {e}")))?;
                Ok(Some((report, at)))
            }
            None => Ok(None),
        }
    }

    /// Recovery: records a release a deployer observed. `false` when the number or release ID
    /// is already taken.
    pub async fn insert_rediscovered_release(
        &self,
        record: ReleaseRecord,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_app(&mut tx, &record.app_id).await?;
        match insert_release_row(&mut tx, &record).await {
            Ok(()) => {
                tx.commit().await?;
                Ok(true)
            }
            Err(StoreError::Conflict(_)) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Recovery: the release of the last prod order a deployer obeyed becomes the requested
    /// one, at least at the observed revision.
    pub async fn adopt_prod_release(
        &self,
        app_id: &str,
        number: u32,
        revision: u64,
        prod_host: &str,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_app(&mut tx, app_id).await?;
        let now = Utc::now();
        let row: Option<(i64,)> = sqlx::query_as(
            "UPDATE releases SET prod_requested = 'serve', \
                prod_revision = GREATEST(prod_revision, $3), \
                prod_host = COALESCE(prod_host, $4), prod_rollback = FALSE, updated_at = $5 \
             WHERE app_id = $1 AND number = $2 RETURNING prod_revision",
        )
        .bind(app_id)
        .bind(number as i32)
        .bind(revision as i64)
        .bind(prod_host)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let (rev,) = row.ok_or(StoreError::Missing("release"))?;
        stop_other_prod(&mut tx, app_id, number, rev, now).await?;
        sqlx::query(
            "UPDATE apps SET prod_revision = GREATEST(prod_revision, $2), updated_at = NOW() \
             WHERE id = $1",
        )
        .bind(app_id)
        .bind(rev)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Pauses (`Some`) or resumes (`None`) the app: both target revisions rise, every
    /// release requested to serve is re-requested at the new revisions and, on pause,
    /// pending confirmations are superseded. Returns the app, whether anything changed and
    /// how many confirmations were superseded.
    pub async fn set_app_paused(
        &self,
        app_id: &str,
        pause: Option<PauseInfo>,
        now: DateTime<Utc>,
    ) -> Result<(AppRecord, bool, u32), StoreError> {
        let mut tx = self.pool.begin().await?;
        let app = lock_app(&mut tx, app_id).await?;
        let want = if pause.is_some() {
            AppState::Paused
        } else {
            AppState::Active
        };
        if app.state == want {
            return Ok((app, false, 0));
        }
        let sql = format!(
            "UPDATE apps SET state = $2, pause_reason = $3, paused_by_upn = $4, paused_at = $5, \
                dev_revision = dev_revision + 1, prod_revision = prod_revision + 1, updated_at = $6 \
             WHERE id = $1 RETURNING {APP_COLS}"
        );
        let row = sqlx::query(&sql)
            .bind(app_id)
            .bind(app_state_to_str(want))
            .bind(pause.as_ref().map(|p| p.reason.clone()))
            .bind(pause.as_ref().map(|p| p.actor_upn.clone()))
            .bind(pause.as_ref().map(|_| now))
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
        let app = row_to_app(&row)?;
        for (target, revision) in [
            (Target::Dev, app.dev_revision),
            (Target::Prod, app.prod_revision),
        ] {
            stamp_serving(&mut tx, app_id, target, revision as i64, now).await?;
        }
        let superseded = if pause.is_some() {
            sqlx::query(
                "UPDATE confirmations SET state = 'superseded', decided_at = $2 \
                 WHERE app_id = $1 AND state = 'pending'",
            )
            .bind(app_id)
            .bind(now)
            .execute(&mut *tx)
            .await?
            .rows_affected() as u32
        } else {
            0
        };
        tx.commit().await?;
        Ok((app, true, superseded))
    }

    pub async fn list_grants(&self, app_id: &str) -> Result<Vec<GrantRecord>, StoreError> {
        let sql = format!(
            "SELECT {GRANT_COLS} FROM grants WHERE app_id = $1 ORDER BY granted_at ASC, id ASC"
        );
        let rows = sqlx::query(&sql).bind(app_id).fetch_all(&self.pool).await?;
        rows.iter().map(row_to_grant).collect()
    }

    /// Deletes the grants and bumps the access revision. Returns the new revision.
    /// The new access revision. Whatever still waited to be confirmed was asked for with the
    /// people as they were, so it is superseded.
    pub async fn remove_grants(&self, app_id: &str, ids: &[String]) -> Result<u64, StoreError> {
        let mut tx = self.pool.begin().await?;
        lock_app(&mut tx, app_id).await?;
        supersede_all(&mut tx, Some(app_id), Utc::now()).await?;
        sqlx::query("DELETE FROM grants WHERE app_id = $1 AND id = ANY($2)")
            .bind(app_id)
            .bind(ids)
            .execute(&mut *tx)
            .await?;
        let (rev,): (i64,) = sqlx::query_as(
            "UPDATE apps SET access_revision = access_revision + 1, updated_at = NOW() \
             WHERE id = $1 RETURNING access_revision",
        )
        .bind(app_id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(to_u64(rev))
    }

    /// Inserts all of them or none.
    pub async fn insert_confirmations(
        &self,
        records: Vec<ConfirmationRecord>,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "INSERT INTO confirmations ({CONF_COLS}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, \
                $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20)"
        );
        for r in &records {
            let result = sqlx::query(&sql)
                .bind(&r.id)
                .bind(&r.app_id)
                .bind(text::kind(r.kind))
                .bind(text::conf_state(r.state))
                .bind(text::role(r.required_role))
                .bind(&r.requested_by)
                .bind(&r.requested_by_upn)
                .bind(&r.summary)
                .bind(&r.payload)
                .bind(r.access_revision as i64)
                .bind(r.prod_revision.map(|n| n as i64))
                .bind(&r.image_digest)
                .bind(r.release_number.map(|n| n as i32))
                .bind(&r.operation_id)
                .bind(&r.parent_id)
                .bind(r.expires_at)
                .bind(&r.decided_by)
                .bind(&r.decided_by_upn)
                .bind(r.decided_at)
                .bind(r.created_at)
                .execute(&mut *tx)
                .await;
            match result {
                Ok(_) => {}
                Err(err) if is_unique_violation(&err) => {
                    return Err(StoreError::Conflict(format!(
                        "confirmation {} already exists",
                        r.id
                    )))
                }
                Err(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23503") => {
                    return Err(StoreError::Missing("app"))
                }
                Err(err) => return Err(err.into()),
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn get_confirmation(
        &self,
        id: &str,
    ) -> Result<Option<ConfirmationRecord>, StoreError> {
        let sql = format!("SELECT {CONF_COLS} FROM confirmations WHERE id = $1");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_conf).transpose()
    }

    /// Oldest first.
    pub async fn list_confirmations(
        &self,
        app_id: &str,
        pending_only: bool,
    ) -> Result<Vec<ConfirmationRecord>, StoreError> {
        let sql = format!(
            "SELECT {CONF_COLS} FROM confirmations WHERE app_id = $1 \
               AND (NOT $2 OR state = 'pending') ORDER BY created_at ASC, id ASC"
        );
        let rows = sqlx::query(&sql)
            .bind(app_id)
            .bind(pending_only)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(row_to_conf).collect()
    }

    /// Single use: decides a pending confirmation and applies its effect in one
    /// transaction, after checking that it is unexpired, the app is active and every bound
    /// value (access revision, prod revision, release digest) is unchanged.
    pub async fn decide_confirmation(
        &self,
        req: DecideRequest,
    ) -> Result<DecideOutcome, StoreError> {
        let mut tx = self.pool.begin().await?;
        // Lock order: app, then confirmation, as every other app change does.
        let (app_id,): (String,) = sqlx::query_as("SELECT app_id FROM confirmations WHERE id = $1")
            .bind(&req.confirmation_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(StoreError::Missing("confirmation"))?;
        let app = lock_app(&mut tx, &app_id).await?;
        let sql = format!("SELECT {CONF_COLS} FROM confirmations WHERE id = $1 FOR UPDATE");
        let conf = row_to_conf(
            &sqlx::query(&sql)
                .bind(&req.confirmation_id)
                .fetch_one(&mut *tx)
                .await?,
        )?;
        if conf.state != ConfirmationState::Pending {
            return Ok(DecideOutcome::NotPending(conf));
        }
        let release = match conf.release_number {
            Some(n) => get_release_tx(&mut tx, &app_id, n).await?,
            None => None,
        };
        let digest = conf
            .release_number
            .map(|_| release.as_ref().and_then(|r| r.image_digest.as_deref()));
        match check_bound(&conf, &app, digest, req.now, req.confirm) {
            BoundCheck::Expired => {
                let rec = decided(conf, ConfirmationState::Expired, &req);
                write_decision(&mut tx, &rec).await?;
                tx.commit().await?;
                return Ok(DecideOutcome::Expired(rec));
            }
            BoundCheck::Superseded => {
                let rec = decided(conf, ConfirmationState::Superseded, &req);
                write_decision(&mut tx, &rec).await?;
                tx.commit().await?;
                return Ok(DecideOutcome::Superseded(rec));
            }
            BoundCheck::Ok => {}
        }
        if !req.confirm {
            let rec = decided(conf, ConfirmationState::Rejected, &req);
            write_decision(&mut tx, &rec).await?;
            sqlx::query(
                "UPDATE confirmations SET state = 'superseded', decided_at = $2 \
                 WHERE id = ANY($1) AND state = 'pending'",
            )
            .bind(&req.group)
            .bind(req.now)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(DecideOutcome::Decided {
                record: rec,
                applied: false,
            });
        }
        let rec = decided(conf, ConfirmationState::Confirmed, &req);
        write_decision(&mut tx, &rec).await?;
        let applied = match &req.effect {
            ConfirmEffect::None => false,
            ConfirmEffect::Grants(grants) => {
                let (confirmed,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) FROM confirmations WHERE id = ANY($1) AND state = 'confirmed'",
                )
                .bind(&req.group)
                .fetch_one(&mut *tx)
                .await?;
                let complete = confirmed as usize == req.group.len();
                if complete {
                    let sql = format!(
                        "INSERT INTO grants ({GRANT_COLS}) VALUES ($1, $2, $3, $4, $5, $6, $7, \
                            $8, $9, $10, $11, $12, $13, $14) \
                         ON CONFLICT (app_id, scope, (COALESCE(review_release, 0)), \
                            principal_kind, principal_id) \
                         DO UPDATE SET display_name = EXCLUDED.display_name, \
                            expires_at = EXCLUDED.expires_at, granted_by = EXCLUDED.granted_by, \
                            granted_by_upn = EXCLUDED.granted_by_upn, \
                            granted_at = EXCLUDED.granted_at, \
                            confirmation_id = EXCLUDED.confirmation_id, \
                            suspended_at = EXCLUDED.suspended_at, \
                            suspended_reason = EXCLUDED.suspended_reason"
                    );
                    for g in grants {
                        let (scope, review) = text::scope(g.scope);
                        sqlx::query(&sql)
                            .bind(&g.id)
                            .bind(&g.app_id)
                            .bind(scope)
                            .bind(review)
                            .bind(text::principal_kind(g.principal_kind))
                            .bind(&g.principal_id)
                            .bind(&g.display_name)
                            .bind(g.expires_at)
                            .bind(&g.granted_by)
                            .bind(&g.granted_by_upn)
                            .bind(g.granted_at)
                            .bind(&g.confirmation_id)
                            .bind(g.suspended_at)
                            .bind(&g.suspended_reason)
                            .execute(&mut *tx)
                            .await?;
                    }
                    sqlx::query(
                        "UPDATE apps SET access_revision = access_revision + 1, updated_at = $2 \
                         WHERE id = $1",
                    )
                    .bind(&app_id)
                    .bind(req.now)
                    .execute(&mut *tx)
                    .await?;
                    // One more viewer changes nothing for other people's waiting requests. A
                    // publish waits for who can open the live app, so only a review leaves it.
                    sqlx::query(
                        "UPDATE confirmations SET access_revision = access_revision + 1 \
                         WHERE app_id = $1 AND state = 'pending' AND access_revision = $2 \
                           AND ($3 OR kind IN ('grant', 'audience_approval'))",
                    )
                    .bind(&app_id)
                    .bind(app.access_revision as i64)
                    .bind(
                        grants
                            .iter()
                            .all(|g| matches!(g.scope, AccessScope::Review { .. })),
                    )
                    .execute(&mut *tx)
                    .await?;
                }
                complete
            }
            ConfirmEffect::ProdSwitch {
                release,
                prod_host,
                rollback,
                rollback_prompt,
            } => {
                let (revision,): (i64,) = sqlx::query_as(
                    "UPDATE apps SET prod_revision = prod_revision + 1, rollback_release = $2, \
                        rollback_draft_commit = $3, updated_at = $4 \
                     WHERE id = $1 RETURNING prod_revision",
                )
                .bind(&app_id)
                .bind(rollback_prompt.as_ref().map(|p| p.release as i32))
                .bind(rollback_prompt.as_ref().map(|p| p.draft_commit.clone()))
                .bind(req.now)
                .fetch_one(&mut *tx)
                .await?;
                stop_other_prod(&mut tx, &app_id, *release, revision, req.now).await?;
                let done = sqlx::query(
                    "UPDATE releases SET prod_requested = 'serve', prod_revision = $3, \
                        prod_host = $4, prod_expires_at = NULL, owner_confirmed_by = $5, \
                        owner_confirmed_by_upn = $6, owner_confirmed_at = $7, updated_at = $7, \
                        prod_rollback = $8 \
                     WHERE app_id = $1 AND number = $2",
                )
                .bind(&app_id)
                .bind(*release as i32)
                .bind(revision)
                .bind(prod_host)
                .bind(&req.actor_id)
                .bind(&req.actor_upn)
                .bind(req.now)
                .bind(*rollback)
                .execute(&mut *tx)
                .await?;
                if done.rows_affected() == 0 {
                    return Err(StoreError::Missing("release"));
                }
                true
            }
        };
        tx.commit().await?;
        Ok(DecideOutcome::Decided {
            record: rec,
            applied,
        })
    }

    /// Marks pending confirmations past their expiry `expired`.
    pub async fn expire_confirmations(&self, now: DateTime<Utc>) -> Result<u32, StoreError> {
        let done = sqlx::query(
            "UPDATE confirmations SET state = 'expired', decided_at = $1 \
             WHERE state = 'pending' AND expires_at <= $1",
        )
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() as u32)
    }

    /// After a restore, in one transaction: supersedes every pending confirmation, then
    /// suspends every grant. Returns the number superseded and the grants.
    pub async fn invalidate_authority(
        &self,
        now: DateTime<Utc>,
        reason: &str,
    ) -> Result<(u32, Vec<GrantRecord>), StoreError> {
        let mut tx = self.pool.begin().await?;
        let superseded = supersede_all(&mut tx, None, now).await?;
        let grants = suspend_all(&mut tx, now, reason).await?;
        tx.commit().await?;
        Ok((superseded, grants))
    }

    /// When the flag was set, if it is set.
    pub async fn get_control_flag(&self, name: &str) -> Result<Option<DateTime<Utc>>, StoreError> {
        let row: Option<(DateTime<Utc>,)> =
            sqlx::query_as("SELECT set_at FROM adb_control_flags WHERE name = $1")
                .bind(name)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(at,)| at))
    }

    pub async fn set_control_flag(&self, name: &str, at: DateTime<Utc>) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO adb_control_flags (name, set_at) VALUES ($1, $2) \
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(name)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_control_flag(&self, name: &str) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM adb_control_flags WHERE name = $1")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Records `id` as used. `false` when it was used before. Forgets IDs past expiry.
    pub async fn use_token_once(
        &self,
        id: &str,
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        sqlx::query("DELETE FROM used_tokens WHERE expires_at <= $1")
            .bind(now)
            .execute(&self.pool)
            .await?;
        let done = sqlx::query(
            "INSERT INTO used_tokens (id, expires_at, used_at) VALUES ($1, $2, $3) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id)
        .bind(expires_at)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }
}
