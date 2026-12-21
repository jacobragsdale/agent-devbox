//! Confirmations: the only way a release reaches production, a rollback happens or a
//! viewer is added. Each is single use, expires, names the role that must act and is
//! bound to the exact values it was shown with. Only the portal form decides one; no
//! JSON or CLI path can.

use agent_devbox_protocol::{
    app_routes, limits, AccessScope, AppRestoreRequest, AppRole, ConfirmationKind,
    ConfirmationRequired, ConfirmationState, ConfirmationView, PrincipalKind, RequestedState,
};
use axum::extract::{Path, State};
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api_routes::ApiState;
use crate::apps::release_store::{
    new_grant_id, ConfirmEffect, ConfirmationRecord, DecideOutcome, DecideRequest, GrantRecord,
    ReleaseRecord,
};
use crate::apps::routes::require_admin;
use crate::apps::save::restore_app_with_message;
use crate::apps::store::{AppRecord, OperationRecord, OperationState, RollbackPrompt};
use crate::apps::web::random_hex;
use crate::apps::{app_store_err, decode_json, ensure_no_restore_pending, ensure_owner_env_access};
use crate::auth::CallerIdentity;
use crate::error::{ok_json, ApiError, ApiResult};

pub fn user_routes(router: Router<ApiState>) -> Router<ApiState> {
    router.route(app_routes::CONFIRMATION, get(get_handler))
}

/// 128 random bits: the ID is in a link and must not be guessable.
pub fn new_confirmation_id() -> String {
    format!("cf{}", random_hex(16))
}

/// One principal of a grant confirmation, exactly as it was resolved and shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantPrincipal {
    pub kind: PrincipalKind,
    pub id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upn: Option<String>,
}

/// The payload of a `grant` or `audience_approval` confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantPayload {
    pub scope: AccessScope,
    pub principals: Vec<GrantPrincipal>,
    pub data_mode: String,
}

pub struct NewConfirmation<'a> {
    pub id: String,
    pub app: &'a AppRecord,
    pub kind: ConfirmationKind,
    pub required_role: AppRole,
    pub requested_by: &'a CallerIdentity,
    pub summary: String,
    pub payload: Value,
    pub prod_revision: Option<u64>,
    pub image_digest: Option<String>,
    pub release_number: Option<u32>,
    pub operation_id: Option<String>,
    pub parent_id: Option<String>,
}

/// A pending confirmation bound to the app's current access revision.
pub fn build(new: NewConfirmation<'_>) -> ConfirmationRecord {
    let now = Utc::now();
    ConfirmationRecord {
        id: new.id,
        app_id: new.app.id.clone(),
        kind: new.kind,
        state: ConfirmationState::Pending,
        required_role: new.required_role,
        requested_by: new.requested_by.principal_id.clone(),
        requested_by_upn: new.requested_by.upn.clone(),
        summary: new.summary,
        payload: new.payload,
        access_revision: new.app.access_revision,
        prod_revision: new.prod_revision,
        image_digest: new.image_digest,
        release_number: new.release_number,
        operation_id: new.operation_id,
        parent_id: new.parent_id,
        expires_at: now + Duration::minutes(limits::CONFIRMATION_TTL_MINUTES),
        decided_by: None,
        decided_by_upn: None,
        decided_at: None,
        created_at: now,
    }
}

pub fn confirmation_url(state: &ApiState, id: &str) -> String {
    format!("{}/portal/confirm/{id}", state.app_settings.portal_url)
}

/// A pending confirmation past its expiry shows as expired before the sweep marks it.
pub fn effective_state(rec: &ConfirmationRecord, now: DateTime<Utc>) -> ConfirmationState {
    if rec.state == ConfirmationState::Pending && rec.expires_at <= now {
        ConfirmationState::Expired
    } else {
        rec.state
    }
}

pub fn confirmation_view(state: &ApiState, rec: &ConfirmationRecord) -> ConfirmationView {
    ConfirmationView {
        id: rec.id.clone(),
        app_id: rec.app_id.clone(),
        kind: rec.kind,
        state: effective_state(rec, Utc::now()),
        required_role: rec.required_role,
        summary: rec.summary.clone(),
        url: confirmation_url(state, &rec.id),
        expires_at: rec.expires_at,
        decided_by_upn: rec.decided_by_upn.clone(),
        decided_at: rec.decided_at,
    }
}

pub async fn required_from_ids(
    state: &ApiState,
    ids: &[String],
) -> Result<ConfirmationRequired, ApiError> {
    let mut views = Vec::with_capacity(ids.len());
    for id in ids {
        let rec = state
            .apps
            .get_confirmation(id)
            .await
            .map_err(app_store_err)?
            .ok_or_else(|| ApiError::internal("an issued confirmation is missing"))?;
        views.push(confirmation_view(state, &rec));
    }
    let mut views = views.into_iter();
    let confirmation = views
        .next()
        .ok_or_else(|| ApiError::internal("an operation issued no confirmation"))?;
    Ok(ConfirmationRequired {
        confirmation,
        also_required: views.collect(),
    })
}

/// Inserts the confirmations of `op` (once: their IDs come from the operation's input) and
/// finishes it. The first record is the owner's.
pub async fn issue(
    state: &ApiState,
    op: &OperationRecord,
    records: Vec<ConfirmationRecord>,
) -> Result<ConfirmationRequired, ApiError> {
    let ids = insert_once(state, records).await?;
    state
        .apps
        .finish_operation(
            &op.id,
            OperationState::Done,
            json!({ "confirmation_ids": ids }),
        )
        .await
        .map_err(app_store_err)?;
    required_from_ids(state, &ids).await
}

/// Inserts the confirmations unless the first one exists already (a retry). Returns their
/// IDs, the owner's first.
pub async fn insert_once(
    state: &ApiState,
    records: Vec<ConfirmationRecord>,
) -> Result<Vec<String>, ApiError> {
    ensure_no_restore_pending(state).await?;
    let ids: Vec<String> = records.iter().map(|r| r.id.clone()).collect();
    let first = ids
        .first()
        .ok_or_else(|| ApiError::internal("no confirmation to issue"))?;
    if state
        .apps
        .get_confirmation(first)
        .await
        .map_err(app_store_err)?
        .is_none()
    {
        state
            .apps
            .insert_confirmations(records)
            .await
            .map_err(app_store_err)?;
    }
    Ok(ids)
}

/// What a finished operation issued, as it stands now.
pub async fn replay(
    state: &ApiState,
    op: &OperationRecord,
) -> Result<ConfirmationRequired, ApiError> {
    let ids: Vec<String> = decode_json(
        &op.result
            .as_ref()
            .map(|r| r["confirmation_ids"].clone())
            .unwrap_or(Value::Null),
        "issued confirmations",
    )?;
    required_from_ids(state, &ids).await
}

/// Members of the approver group, resolved in the audience directory now.
pub async fn is_approver(state: &ApiState, actor: &CallerIdentity) -> Result<bool, ApiError> {
    let Some(group) = state.app_settings.approver_group.as_deref() else {
        return Ok(false);
    };
    let identity = state
        .directory
        .for_access(actor, state.app_settings.audience_directory, false)
        .await?;
    Ok(identity.enabled && identity.groups.iter().any(|g| g.id == group))
}

/// The actor holds the role the confirmation needs, now. An approver never approves an
/// audience of their own app.
pub async fn may_act(
    state: &ApiState,
    actor: &CallerIdentity,
    rec: &ConfirmationRecord,
    app: &AppRecord,
) -> Result<bool, ApiError> {
    Ok(match rec.required_role {
        AppRole::Owner => actor.enabled && actor.principal_id == app.owner_id,
        AppRole::Approver => {
            actor.enabled && actor.principal_id != app.owner_id && is_approver(state, actor).await?
        }
        AppRole::Viewer | AppRole::Admin => false,
    })
}

/// The owner, an approver and an administrator may look at a confirmation.
pub async fn may_view(
    state: &ApiState,
    actor: &CallerIdentity,
    app: &AppRecord,
) -> Result<bool, ApiError> {
    if actor.principal_id == app.owner_id {
        return Ok(true);
    }
    if is_approver(state, actor).await? {
        return Ok(true);
    }
    match require_admin(state, actor).await {
        Ok(()) => Ok(true),
        Err(err) if err.code == agent_devbox_protocol::ErrorCode::AccessDenied => Ok(false),
        Err(err) => Err(err),
    }
}

/// The confirmation and the app it belongs to, for someone allowed to see it. Anyone else
/// gets `not_found`, so confirmation IDs reveal nothing.
pub async fn load_for(
    state: &ApiState,
    actor: &CallerIdentity,
    id: &str,
) -> Result<(ConfirmationRecord, AppRecord), ApiError> {
    let missing = || ApiError::not_found("confirmation not found");
    let rec = state
        .apps
        .get_confirmation(id)
        .await
        .map_err(app_store_err)?
        .ok_or_else(missing)?;
    let app = state
        .apps
        .get_app(&rec.app_id)
        .await
        .map_err(app_store_err)?
        .ok_or_else(missing)?;
    if !may_view(state, actor, &app).await? {
        return Err(missing());
    }
    Ok((rec, app))
}

async fn get_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> ApiResult<ConfirmationView> {
    let (rec, _) = load_for(&state, &caller, &id).await?;
    ok_json(confirmation_view(&state, &rec))
}

/// The owner's confirmation and every approver confirmation that belongs to it.
async fn group_of(state: &ApiState, rec: &ConfirmationRecord) -> Result<Vec<String>, ApiError> {
    let root = rec.parent_id.clone().unwrap_or_else(|| rec.id.clone());
    let all = state
        .apps
        .list_confirmations(&rec.app_id, false)
        .await
        .map_err(app_store_err)?;
    let mut ids = vec![root.clone()];
    ids.extend(
        all.into_iter()
            .filter(|c| c.parent_id.as_deref() == Some(root.as_str()))
            .map(|c| c.id),
    );
    Ok(ids)
}

/// What confirming `rec` changes, computed from its payload and the current records.
/// `Err` when the change can no longer apply for a reason the store does not bind.
async fn effect_for(
    state: &ApiState,
    rec: &ConfirmationRecord,
    app: &AppRecord,
    now: DateTime<Utc>,
) -> Result<ConfirmEffect, ApiError> {
    match rec.kind {
        ConfirmationKind::Grant | ConfirmationKind::AudienceApproval => {
            let payload: GrantPayload = decode_json(&rec.payload, "grant confirmation")?;
            let expires_at = match payload.scope {
                AccessScope::Prod => None,
                AccessScope::Review { release } => {
                    let review = state
                        .apps
                        .get_release(&app.id, release)
                        .await
                        .map_err(app_store_err)?
                        .filter(|r| r.review_live(now))
                        .ok_or_else(|| {
                            ApiError::conflict(format!("the review of release {release} has ended"))
                        })?;
                    review.dev.expires_at
                }
            };
            let root = rec.parent_id.clone().unwrap_or_else(|| rec.id.clone());
            let owner = match &rec.parent_id {
                Some(parent) => state
                    .apps
                    .get_confirmation(parent)
                    .await
                    .map_err(app_store_err)?
                    .ok_or_else(|| ApiError::internal("parent confirmation missing"))?,
                None => rec.clone(),
            };
            Ok(ConfirmEffect::Grants(
                payload
                    .principals
                    .iter()
                    .map(|p| GrantRecord {
                        id: new_grant_id(),
                        app_id: app.id.clone(),
                        scope: payload.scope,
                        principal_kind: p.kind,
                        principal_id: p.id.clone(),
                        display_name: p.display_name.clone(),
                        expires_at,
                        granted_by: owner.requested_by.clone(),
                        granted_by_upn: owner.requested_by_upn.clone(),
                        granted_at: now,
                        confirmation_id: Some(root.clone()),
                        suspended_at: None,
                        suspended_reason: None,
                    })
                    .collect(),
            ))
        }
        ConfirmationKind::Release | ConfirmationKind::Rollback => {
            let release = rec
                .release_number
                .ok_or_else(|| ApiError::internal("release confirmation without a release"))?;
            let record = state
                .apps
                .get_release(&app.id, release)
                .await
                .map_err(app_store_err)?
                .ok_or_else(|| ApiError::internal("confirmed release is missing"))?;
            if rec.kind == ConfirmationKind::Release && record.dev_served_at.is_none() {
                return Err(ApiError::conflict(format!(
                    "release {release} has not served for review"
                )));
            }
            if rec.kind == ConfirmationKind::Rollback {
                rollback_target_ok(&record)?;
            }
            let prod_host = rec.payload["prod_host"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| state.app_settings.prod_host(&app.slug))
                .ok_or_else(|| ApiError::internal("no production host"))?;
            let rollback_prompt = if rec.kind == ConfirmationKind::Rollback {
                let from_commit = rec.payload["from_commit"].as_str().unwrap_or_default();
                // Draft unchanged since the release being left: the draft simply gains a
                // checkpoint of the healthy release. Newer work: the owner is asked.
                (app.draft.commit != from_commit).then(|| RollbackPrompt {
                    release,
                    draft_commit: app.draft.commit.clone(),
                })
            } else {
                None
            };
            Ok(ConfirmEffect::ProdSwitch {
                release,
                prod_host,
                rollback: rec.kind == ConfirmationKind::Rollback,
                rollback_prompt,
            })
        }
    }
}

/// A rollback returns production only to a release that served it healthily and is not
/// the one requested now; anything else would publish a release nobody reviewed.
pub fn rollback_target_ok(target: &ReleaseRecord) -> Result<(), ApiError> {
    if target.prod_last_healthy_at.is_none() {
        return Err(ApiError::conflict(format!(
            "release {} never served production; a rollback can only return to a release that did",
            target.number
        ))
        .with_hint("To publish it, deploy it for review and promote it."));
    }
    if target.prod.requested == RequestedState::Serve {
        return Err(ApiError::conflict(format!(
            "release {} is already the production release",
            target.number
        )));
    }
    Ok(())
}

/// How a decision ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Confirmed, and the change took effect.
    Applied(ConfirmationRecord),
    /// Confirmed; another confirmation must also complete.
    Waiting(ConfirmationRecord),
    Rejected(ConfirmationRecord),
    /// A bound value changed since it was requested.
    Superseded(ConfirmationRecord),
    Expired(ConfirmationRecord),
    /// Already used.
    NotPending(ConfirmationRecord),
}

/// Decides a confirmation for `actor`. Called only by the portal form after its CSRF,
/// origin and fetch-site checks.
pub async fn decide(
    state: &ApiState,
    actor: &CallerIdentity,
    id: &str,
    confirm: bool,
) -> Result<Decision, ApiError> {
    let (rec, app) = load_for(state, actor, id).await?;
    if !may_act(state, actor, &rec, &app).await? {
        state
            .record_audit(
                &actor.principal_id,
                &actor.upn,
                None,
                "app.confirmation.decide",
                false,
                json!({ "app_id": app.id, "confirmation_id": rec.id, "reason": "wrong role" }),
            )
            .await;
        return Err(ApiError::access_denied(match rec.required_role {
            AppRole::Approver => "only an approver who does not own the app can approve this",
            _ => "only the app's owner can confirm this",
        }));
    }
    ensure_no_restore_pending(state).await?;
    if confirm {
        ensure_owner_env_access(state, actor, &app).await?;
    }
    let now = Utc::now();
    let effect = if confirm && rec.state == ConfirmationState::Pending && rec.expires_at > now {
        effect_for(state, &rec, &app, now).await?
    } else {
        ConfirmEffect::None
    };
    let group = match rec.kind {
        ConfirmationKind::Grant | ConfirmationKind::AudienceApproval => {
            group_of(state, &rec).await?
        }
        ConfirmationKind::Release | ConfirmationKind::Rollback => vec![rec.id.clone()],
    };
    let outcome = state
        .apps
        .decide_confirmation(DecideRequest {
            confirmation_id: rec.id.clone(),
            confirm,
            actor_id: actor.principal_id.clone(),
            actor_upn: actor.upn.clone(),
            now,
            group,
            effect: effect.clone(),
        })
        .await
        .map_err(app_store_err)?;
    let decision = match outcome {
        DecideOutcome::Decided { record, applied } => {
            if !confirm {
                Decision::Rejected(record)
            } else if applied {
                Decision::Applied(record)
            } else {
                Decision::Waiting(record)
            }
        }
        DecideOutcome::Superseded(r) => Decision::Superseded(r),
        DecideOutcome::Expired(r) => Decision::Expired(r),
        DecideOutcome::NotPending(r) => Decision::NotPending(r),
    };
    let label = match &decision {
        Decision::Applied(_) => "applied",
        Decision::Waiting(_) => "waiting",
        Decision::Rejected(_) => "rejected",
        Decision::Superseded(_) => "superseded",
        Decision::Expired(_) => "expired",
        Decision::NotPending(_) => "not_pending",
    };
    state
        .record_audit(
            &actor.principal_id,
            &actor.upn,
            None,
            "app.confirmation.decide",
            matches!(
                decision,
                Decision::Applied(_) | Decision::Waiting(_) | Decision::Rejected(_)
            ),
            json!({
                "app_id": app.id,
                "confirmation_id": rec.id,
                "kind": rec.kind,
                "outcome": label,
                "release": rec.release_number,
                "image_digest": rec.image_digest,
            }),
        )
        .await;
    if let (
        Decision::Applied(_),
        ConfirmEffect::ProdSwitch {
            release,
            rollback_prompt: None,
            ..
        },
    ) = (&decision, &effect)
    {
        if rec.kind == ConfirmationKind::Rollback {
            start_from_release(state, actor, &app, *release, &rec.id).await;
        }
    }
    Ok(decision)
}

/// After a rollback whose draft had no newer work: the draft gains a checkpoint holding the
/// release production returned to.
async fn start_from_release(
    state: &ApiState,
    actor: &CallerIdentity,
    app: &AppRecord,
    release: u32,
    confirmation_id: &str,
) {
    let record = match state.apps.get_release(&app.id, release).await {
        Ok(Some(record)) => record,
        _ => return,
    };
    let current = match state.apps.get_app(&app.id).await {
        Ok(Some(current)) => current,
        _ => return,
    };
    if let Err(err) = restore_app_with_message(
        state,
        actor,
        current,
        AppRestoreRequest {
            request_id: format!("rollback-{confirmation_id}"),
            commit: record.source_commit.clone(),
        },
        Some(format!("Start from release {release} after rollback")),
    )
    .await
    {
        tracing::warn!(app_id = %app.id, error = %err.message, "could not add the rollback checkpoint");
    }
}
