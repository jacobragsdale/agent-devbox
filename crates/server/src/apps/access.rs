//! Who may view an app. One evaluation function decides every viewing request (the
//! gateway, `access check`, `still_allowed_via`); grants are added only through
//! confirmations and removed at once.
//!
//! Administrators and approvers get no view by their role: only the owner and granted
//! viewers do.

use agent_devbox_protocol::{
    app_routes, AccessChangeRequest, AccessChangeResponse, AccessCheckResponse, AccessListResponse,
    AccessScope, AppRole, AppState, ConfirmationKind, ConfirmationRequired, DirectoryKind,
    ErrorCode, GrantView, PrincipalKind, RequestedState,
};
use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api_routes::ApiState;
use crate::apps::confirm::{self, GrantPayload, GrantPrincipal, NewConfirmation};
use crate::apps::release_store::{GrantRecord, ReleaseRecord, RESTORE_PENDING};
use crate::apps::routes::load_owned_app;
use crate::apps::store::{op_kinds, AppRecord, NewOperation, OperationRecord, DATA_MODE_SYNTHETIC};
use crate::apps::{
    app_store_err, decode_json, ensure_active, ensure_no_restore_pending, ensure_owner_env_access,
    error_from_json, validate_request_id, OperationState, REASON_REQUEST_ID_REUSED,
};
use crate::auth::{CallerIdentity, DirectoryError, ResolvedPrincipal};
use crate::error::{ok_json, ApiError, ApiResult};

const MAX_PRINCIPALS_PER_CHANGE: usize = 50;

pub fn user_routes(router: Router<ApiState>) -> Router<ApiState> {
    router
        .route(
            app_routes::APP_ACCESS,
            get(list_handler).post(change_handler),
        )
        .route(app_routes::APP_ACCESS_CHECK, get(check_handler))
}

pub fn grant_view(g: &GrantRecord) -> GrantView {
    GrantView {
        principal_kind: g.principal_kind,
        principal_id: g.principal_id.clone(),
        display_name: match g.suspended_at {
            Some(_) => format!(
                "{} (suspended until the owner confirms it again)",
                g.display_name
            ),
            None => g.display_name.clone(),
        },
        scope: g.scope,
        expires_at: g.expires_at,
        granted_by_upn: g.granted_by_upn.clone(),
        granted_at: g.granted_at,
    }
}

pub fn scope_words(state: &ApiState, app: &AppRecord, scope: AccessScope) -> String {
    match scope {
        AccessScope::Prod => match state.app_settings.prod_host(&app.slug) {
            Some(host) => format!("production (https://{host})"),
            None => "production".into(),
        },
        AccessScope::Review { release } => format!("the review of release {release}"),
    }
}

// ---------------------------------------------------------------------------------------
// The evaluation
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewDecision {
    pub allowed: bool,
    /// Why: `owner`, `direct grant`, `group <name>`, or the reasons for denial.
    pub via: Vec<String>,
}

impl ViewDecision {
    fn deny(reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            via: vec![reason.into()],
        }
    }
}

/// True when something is published at `scope`: the production release, or a review that
/// is requested and unexpired.
pub fn scope_is_live(releases: &[ReleaseRecord], scope: AccessScope, now: DateTime<Utc>) -> bool {
    match scope {
        AccessScope::Prod => releases
            .iter()
            .any(|r| r.prod.requested == RequestedState::Serve),
        AccessScope::Review { release } => releases
            .iter()
            .any(|r| r.number == release && r.review_live(now)),
    }
}

/// The one viewing decision. `person` is the signed-in identity from the primary
/// directory (cached for at most the directory cache's lifetime); grants are matched in
/// the audience directory by stable ID. Directory errors fail closed.
pub async fn decide_view(
    state: &ApiState,
    app: &AppRecord,
    scope: AccessScope,
    person: &CallerIdentity,
    now: DateTime<Utc>,
) -> Result<ViewDecision, ApiError> {
    if app.state != AppState::Active {
        return Ok(ViewDecision::deny("the app is paused by an administrator"));
    }
    let releases = state
        .apps
        .list_releases(&app.id)
        .await
        .map_err(app_store_err)?;
    if !scope_is_live(&releases, scope, now) {
        return Ok(ViewDecision::deny(match scope {
            AccessScope::Prod => "nothing is published to production",
            AccessScope::Review { .. } => "this review has ended",
        }));
    }
    if !person.enabled {
        return Ok(ViewDecision::deny("the account is disabled"));
    }
    if person.principal_id == app.owner_id {
        return Ok(ViewDecision {
            allowed: true,
            via: vec!["owner".into()],
        });
    }
    // Grants in a restored database may predate revocations made after the backup.
    if state
        .apps
        .get_control_flag(RESTORE_PENDING)
        .await
        .map_err(app_store_err)?
        .is_some()
    {
        return Ok(ViewDecision::deny(
            "the database was restored from a backup; only the owner has access until an administrator reconciles it",
        ));
    }
    let audience = match state
        .directory
        .for_access(person, state.app_settings.audience_directory, false)
        .await
    {
        Ok(identity) => identity,
        Err(DirectoryError::NotFound(_)) => {
            return Ok(ViewDecision::deny("the account is not in the directory"))
        }
        Err(err) => return Err(err.into()),
    };
    if !audience.enabled {
        return Ok(ViewDecision::deny("the account is disabled"));
    }
    let grants = state
        .apps
        .list_grants(&app.id)
        .await
        .map_err(app_store_err)?;
    let mut via = Vec::new();
    let mut suspended = false;
    for g in grants.iter().filter(|g| g.scope == scope) {
        let matches = match g.principal_kind {
            PrincipalKind::User => g.principal_id == audience.principal_id,
            PrincipalKind::Group => audience.groups.iter().any(|m| m.id == g.principal_id),
        };
        if !matches {
            continue;
        }
        if g.suspended_at.is_some() {
            suspended = true;
            continue;
        }
        if !g.is_active(now) {
            continue;
        }
        via.push(match g.principal_kind {
            PrincipalKind::User => "direct grant".to_string(),
            PrincipalKind::Group => format!("group {}", g.display_name),
        });
    }
    if via.is_empty() {
        return Ok(ViewDecision::deny(if suspended {
            "the grant is suspended until the owner confirms it again"
        } else {
            "no grant for this person"
        }));
    }
    Ok(ViewDecision { allowed: true, via })
}

// ---------------------------------------------------------------------------------------
// Resolving names
// ---------------------------------------------------------------------------------------

/// A user by UPN or sAMAccountName, else a security group by name, in the audience
/// directory. A name that matches nothing fails the request and is named.
async fn resolve_name(state: &ApiState, name: &str) -> Result<ResolvedPrincipal, ApiError> {
    let directory = state.app_settings.audience_directory;
    let not_found = || {
        ApiError::invalid_input(format!(
            "`{name}` is not a person or group in the directory"
        ))
        .with_details(json!({ "principal": name }))
    };
    match state
        .directory
        .resolve_principal(directory, PrincipalKind::User, name)
        .await
    {
        Ok(user) => return Ok(user),
        Err(DirectoryError::NotFound(_)) => {}
        Err(err) => return Err(err.into()),
    }
    if name.contains('@') {
        return Err(not_found());
    }
    match state
        .directory
        .resolve_principal(directory, PrincipalKind::Group, name)
        .await
    {
        Ok(group) => Ok(group),
        Err(DirectoryError::NotFound(_)) => Err(not_found()),
        Err(err) => Err(err.into()),
    }
}

/// The person with this UPN or account name, in the directory people sign in with. Looked
/// up by name and then by ID: a UPN need not be the name they sign in as.
pub async fn person_by_name(
    state: &ApiState,
    name: &str,
) -> Result<CallerIdentity, DirectoryError> {
    let found = state
        .directory
        .resolve_principal(DirectoryKind::Ad, PrincipalKind::User, name)
        .await?;
    state.directory.lookup_by_principal_id(&found.id).await
}

fn clean_names(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for n in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(n)) {
            out.push(n.to_string());
        }
    }
    out
}

// ---------------------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------------------

async fn list_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
) -> ApiResult<AccessListResponse> {
    let app = load_owned_app(&state, &caller, &key).await?;
    let now = Utc::now();
    let grants = state
        .apps
        .list_grants(&app.id)
        .await
        .map_err(app_store_err)?;
    ok_json(AccessListResponse {
        app_id: app.id.clone(),
        owner_upn: app.owner_upn.clone(),
        access_revision: app.access_revision,
        grants: grants
            .iter()
            .filter(|g| g.expires_at.is_none_or(|e| e > now))
            .map(grant_view)
            .collect(),
    })
}

#[derive(Debug, Default, Deserialize)]
struct CheckQuery {
    #[serde(default)]
    principal: Option<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    release: Option<u32>,
}

fn scope_from(target: Option<&str>, release: Option<u32>) -> Result<AccessScope, ApiError> {
    match (target.unwrap_or("prod"), release) {
        ("prod", None) => Ok(AccessScope::Prod),
        ("review" | "dev", Some(release)) => Ok(AccessScope::Review { release }),
        ("review" | "dev", None) => Err(ApiError::invalid_input("a review check needs `release`")),
        ("prod", Some(_)) => Err(ApiError::invalid_input(
            "`release` applies to review checks only",
        )),
        (other, _) => Err(ApiError::invalid_input(format!(
            "unknown target `{other}` (use prod or review)"
        ))),
    }
}

async fn check_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Query(query): Query<CheckQuery>,
) -> ApiResult<AccessCheckResponse> {
    let app = load_owned_app(&state, &caller, &key).await?;
    let scope = scope_from(query.target.as_deref(), query.release)?;
    let name = query
        .principal
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| ApiError::invalid_input("`principal` is required"))?;
    let person = person_by_name(&state, name)
        .await
        .map_err(|err| match err {
            DirectoryError::NotFound(_) => {
                ApiError::invalid_input(format!("`{name}` is not a person in the directory"))
            }
            other => other.into(),
        })?;
    let decision = decide_view(&state, &app, scope, &person, Utc::now()).await?;
    ok_json(AccessCheckResponse {
        principal_id: person.principal_id,
        display_name: person.display_name,
        scope,
        allowed: decision.allowed,
        via: decision.via,
    })
}

/// Persisted by an access change: what was asked, and the IDs of the confirmations it
/// issues, so a retry issues them once.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChangeInput {
    scope: AccessScope,
    add: Vec<String>,
    remove: Vec<String>,
    confirmation_ids: Vec<String>,
}

/// Recorded once the removals are done, so a retry never removes (or bumps) twice.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemovalDone {
    access_revision: u64,
    removed: Vec<GrantView>,
    still_allowed_via: Vec<AccessCheckResponse>,
    #[serde(default)]
    withdrawn: Vec<String>,
}

/// Someone named in a removal: a grant's principal, or one the directory knows.
#[derive(PartialEq, Eq)]
struct Named {
    kind: PrincipalKind,
    id: String,
    display_name: String,
}

async fn change_handler(
    State(state): State<ApiState>,
    axum::Extension(caller): axum::Extension<CallerIdentity>,
    Path(key): Path<String>,
    Json(req): Json<AccessChangeRequest>,
) -> ApiResult<AccessChangeResponse> {
    ok_json(change_access(&state, &caller, &key, req).await?)
}

async fn replay_change(
    state: &ApiState,
    op: &OperationRecord,
) -> Result<AccessChangeResponse, ApiError> {
    let result = op.result.clone().unwrap_or_default();
    let mut response: AccessChangeResponse = decode_json(&result["response"], "access change")?;
    let ids: Vec<String> =
        serde_json::from_value(result["confirmation_ids"].clone()).unwrap_or_default();
    if !ids.is_empty() {
        response.pending = Some(confirm::required_from_ids(state, &ids).await?);
    }
    Ok(response)
}

/// For each user named in a removal, any group grant that still lets them in.
async fn still_allowed(
    state: &ApiState,
    app: &AppRecord,
    scope: AccessScope,
    named: &[Named],
) -> Vec<AccessCheckResponse> {
    let mut out = Vec::new();
    let now = Utc::now();
    for g in named.iter().filter(|g| g.kind == PrincipalKind::User) {
        let person = match state.directory.lookup_by_principal_id(&g.id).await {
            Ok(person) => person,
            Err(err) => {
                tracing::info!(principal = %g.id, error = %err, "could not check remaining access");
                continue;
            }
        };
        if let Ok(decision) = decide_view(state, app, scope, &person, now).await {
            if decision.allowed {
                out.push(AccessCheckResponse {
                    principal_id: g.id.clone(),
                    display_name: g.display_name.clone(),
                    scope,
                    allowed: true,
                    via: decision.via,
                });
            }
        }
    }
    out
}

/// The grant `name` means, without asking the directory for anything but a UPN: a
/// directory ID, then a UPN, then a display name that only one grant carries. Two people
/// can share a display name, so a name that matches several grants is refused rather than
/// guessed.
async fn grant_named(
    state: &ApiState,
    in_scope: &[&GrantRecord],
    name: &str,
) -> Result<Option<GrantRecord>, ApiError> {
    if let Some(g) = in_scope.iter().find(|g| g.principal_id == name) {
        return Ok(Some((*g).clone()));
    }
    if name.contains('@') {
        let p = resolve_name(state, name).await?;
        return Ok(in_scope
            .iter()
            .find(|g| g.principal_id == p.id && g.principal_kind == p.kind)
            .map(|g| (*g).clone()));
    }
    let named: Vec<&&GrantRecord> = in_scope
        .iter()
        .filter(|g| g.display_name.eq_ignore_ascii_case(name))
        .collect();
    match named.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((**one).clone())),
        many => Err(ApiError::invalid_input(format!(
            "`{name}` matches {} grants; name the one to remove by its UPN or directory ID",
            many.len()
        ))
        .with_details(json!({
            "reason": agent_devbox_protocol::reasons::AMBIGUOUS_NAME,
            "candidates": many
                .iter()
                .map(|g| json!({
                    "principal_id": g.principal_id,
                    "kind": g.principal_kind,
                    "display_name": g.display_name,
                }))
                .collect::<Vec<_>>(),
        }))),
    }
}

/// `POST /api/v1/apps/{app}/access`: removals take effect at once; additions wait for
/// the owner's confirmation and, for production, an approver's.
pub async fn change_access(
    state: &ApiState,
    caller: &CallerIdentity,
    key: &str,
    req: AccessChangeRequest,
) -> Result<AccessChangeResponse, ApiError> {
    validate_request_id(&req.request_id)?;
    let app = load_owned_app(state, caller, key).await?;
    let add = clean_names(&req.add);
    let remove = clean_names(&req.remove);
    if add.is_empty() && remove.is_empty() {
        return Err(ApiError::invalid_input("nothing to add or remove"));
    }
    if add.len() + remove.len() > MAX_PRINCIPALS_PER_CHANGE {
        return Err(ApiError::invalid_input(format!(
            "at most {MAX_PRINCIPALS_PER_CHANGE} names per change"
        )));
    }
    if let Some(op) = state
        .apps
        .get_operation(
            &caller.principal_id,
            op_kinds::ACCESS_CHANGE,
            &req.request_id,
        )
        .await
        .map_err(app_store_err)?
    {
        match op.state {
            OperationState::Done => return replay_change(state, &op).await,
            OperationState::Failed => return Err(error_from_json(op.result.as_ref())),
            OperationState::Pending => {}
        }
    }
    let now = Utc::now();
    let releases = state
        .apps
        .list_releases(&app.id)
        .await
        .map_err(app_store_err)?;
    if let AccessScope::Review { release } = req.scope {
        let review = releases
            .iter()
            .find(|r| r.number == release)
            .ok_or_else(|| {
                ApiError::not_found(format!("`{}` has no release {release}", app.slug))
            })?;
        if !add.is_empty() && !review.review_live(now) {
            return Err(
                ApiError::conflict(format!("release {release} is not up for review"))
                    .with_hint("Deploy it for review first."),
            );
        }
    }
    if !add.is_empty() {
        ensure_active(&app)?;
        ensure_no_restore_pending(state).await?;
        ensure_owner_env_access(state, caller, &app).await?;
        if req.scope == AccessScope::Prod && state.app_settings.approver_group.is_none() {
            return Err(ApiError::new(
                ErrorCode::SetupRequired,
                "no approver group is configured (--approver-group)",
            ));
        }
    }

    // Resolve everything before changing anything.
    let mut principals: Vec<ResolvedPrincipal> = Vec::new();
    for name in &add {
        let p = resolve_name(state, name).await?;
        if matches!(req.scope, AccessScope::Review { .. }) && p.kind == PrincipalKind::Group {
            return Err(ApiError::invalid_input(format!(
                "`{name}` is a group; a review is shared with named people only"
            )));
        }
        if p.kind == PrincipalKind::User && p.id == app.owner_id {
            continue;
        }
        if !principals.iter().any(|q| q.id == p.id && q.kind == p.kind) {
            principals.push(p);
        }
    }
    let grants = state
        .apps
        .list_grants(&app.id)
        .await
        .map_err(app_store_err)?;
    let in_scope: Vec<&GrantRecord> = grants.iter().filter(|g| g.scope == req.scope).collect();
    let mut to_remove: Vec<GrantRecord> = Vec::new();
    let mut named: Vec<Named> = Vec::new();
    for name in &remove {
        let grant = grant_named(state, &in_scope, name).await?;
        let who = match &grant {
            Some(g) => Named {
                kind: g.principal_kind,
                id: g.principal_id.clone(),
                display_name: g.display_name.clone(),
            },
            None => {
                let p = resolve_name(state, name).await?;
                Named {
                    kind: p.kind,
                    id: p.id,
                    display_name: p.display_name,
                }
            }
        };
        let of_theirs =
            |g: &&&GrantRecord| g.principal_id == who.id && g.principal_kind == who.kind;
        if let Some(g) = grant.or_else(|| in_scope.iter().find(of_theirs).map(|g| (*g).clone())) {
            if !to_remove.iter().any(|r| r.id == g.id) {
                to_remove.push(g);
            }
        }
        if !named.contains(&who) {
            named.push(who);
        }
    }
    // Someone who is only about to get in is taken out too.
    let withdrawn: Vec<String> = if named.is_empty() {
        Vec::new()
    } else {
        let waiting = state
            .apps
            .list_confirmations(&app.id, true)
            .await
            .map_err(app_store_err)?;
        waiting
            .iter()
            .filter(|c| c.kind == ConfirmationKind::Grant && c.expires_at > now)
            .filter(|c| {
                serde_json::from_value::<GrantPayload>(c.payload.clone()).is_ok_and(|p| {
                    p.scope == req.scope
                        && p.principals
                            .iter()
                            .any(|p| named.iter().any(|n| n.id == p.id && n.kind == p.kind))
                })
            })
            .map(|c| c.summary.clone())
            .collect()
    };

    let input = ChangeInput {
        scope: req.scope,
        add: add.clone(),
        remove: remove.clone(),
        confirmation_ids: vec![
            confirm::new_confirmation_id(),
            confirm::new_confirmation_id(),
        ],
    };
    let (op, _) = state
        .apps
        .begin_operation(NewOperation {
            actor_id: caller.principal_id.clone(),
            kind: op_kinds::ACCESS_CHANGE.into(),
            request_id: req.request_id.clone(),
            app_id: Some(app.id.clone()),
            unique_key: None,
            input: serde_json::to_value(&input).map_err(|e| ApiError::internal(e.to_string()))?,
        })
        .await
        .map_err(app_store_err)?;
    let input: ChangeInput = decode_json(&op.input, "access change input")?;
    if op.app_id.as_deref() != Some(app.id.as_str())
        || input.scope != req.scope
        || input.add != add
        || input.remove != remove
    {
        return Err(ApiError::invalid_input(
            "request_id was already used for another access change",
        )
        .with_details(json!({ "reason": REASON_REQUEST_ID_REUSED })));
    }

    let removal: RemovalDone = match op.progress.get("removal") {
        Some(done) => decode_json(done, "access removal")?,
        None => {
            let access_revision = if to_remove.is_empty() && withdrawn.is_empty() {
                app.access_revision
            } else {
                let ids: Vec<String> = to_remove.iter().map(|g| g.id.clone()).collect();
                state
                    .apps
                    .remove_grants(&app.id, &ids)
                    .await
                    .map_err(app_store_err)?
            };
            let done = RemovalDone {
                access_revision,
                removed: to_remove.iter().map(grant_view).collect(),
                still_allowed_via: still_allowed(state, &app, req.scope, &named).await,
                withdrawn,
            };
            state
                .apps
                .record_operation_progress(&op.id, json!({ "removal": done }))
                .await
                .map_err(app_store_err)?;
            if access_revision != app.access_revision {
                state
                    .record_audit(
                        &caller.principal_id,
                        &caller.upn,
                        "app.access.remove",
                        true,
                        json!({
                            "app_id": app.id,
                            "scope": req.scope,
                            "removed": to_remove.iter().map(|g| &g.principal_id).collect::<Vec<_>>(),
                            "withdrawn": done.withdrawn,
                            "access_revision": access_revision,
                        }),
                    )
                    .await;
            }
            done
        }
    };

    // Already granted and not suspended: nothing to confirm for them.
    principals.retain(|p| {
        !grants.iter().any(|g| {
            g.scope == req.scope
                && g.principal_kind == p.kind
                && g.principal_id == p.id
                && g.is_active(now)
                && !to_remove.iter().any(|r| r.id == g.id)
        })
    });
    let pending: Option<(ConfirmationRequired, Vec<String>)> = if principals.is_empty() {
        None
    } else {
        let current = state
            .apps
            .get_app(&app.id)
            .await
            .map_err(app_store_err)?
            .ok_or_else(|| ApiError::not_found("app not found"))?;
        let payload = GrantPayload {
            scope: req.scope,
            principals: principals
                .iter()
                .map(|p| GrantPrincipal {
                    kind: p.kind,
                    id: p.id.clone(),
                    display_name: p.display_name.clone(),
                    upn: p.upn.clone(),
                })
                .collect(),
            data_mode: DATA_MODE_SYNTHETIC.into(),
        };
        let names: Vec<String> = principals
            .iter()
            .map(|p| match (&p.kind, &p.upn) {
                (PrincipalKind::User, Some(upn)) => format!("{} ({upn})", p.display_name),
                (PrincipalKind::Group, _) => format!("group {}", p.display_name),
                _ => p.display_name.clone(),
            })
            .collect();
        let payload_json =
            serde_json::to_value(&payload).map_err(|e| ApiError::internal(e.to_string()))?;
        let owner_id = input.confirmation_ids[0].clone();
        let mut records = vec![confirm::build(NewConfirmation {
            id: owner_id.clone(),
            app: &current,
            kind: ConfirmationKind::Grant,
            required_role: AppRole::Owner,
            requested_by: caller,
            summary: format!(
                "Let {} view {} of \u{201c}{}\u{201d}.",
                names.join(", "),
                scope_words(state, &current, req.scope),
                current.name
            ),
            payload: payload_json.clone(),
            prod_revision: None,
            image_digest: None,
            release_number: None,
            operation_id: Some(op.id.clone()),
            parent_id: None,
        })];
        if req.scope == AccessScope::Prod {
            records.push(confirm::build(NewConfirmation {
                id: input.confirmation_ids[1].clone(),
                app: &current,
                kind: ConfirmationKind::AudienceApproval,
                required_role: AppRole::Approver,
                requested_by: caller,
                summary: format!(
                    "Approve {} as a production audience of \u{201c}{}\u{201d}, owned by {} (data: {}).",
                    names.join(", "),
                    current.name,
                    current.owner_upn,
                    DATA_MODE_SYNTHETIC
                ),
                payload: payload_json,
                prod_revision: None,
                image_digest: None,
                release_number: None,
                operation_id: Some(op.id.clone()),
                parent_id: Some(owner_id),
            }));
        }
        let ids = confirm::insert_once(state, records).await?;
        Some((confirm::required_from_ids(state, &ids).await?, ids))
    };
    let response = AccessChangeResponse {
        access_revision: removal.access_revision,
        removed: removal.removed,
        still_allowed_via: removal.still_allowed_via,
        withdrawn: removal.withdrawn,
        pending: pending.as_ref().map(|(p, _)| p.clone()),
    };
    let ids = pending.map(|(_, ids)| ids).unwrap_or_default();
    state
        .apps
        .finish_operation(
            &op.id,
            OperationState::Done,
            json!({ "response": response, "confirmation_ids": ids }),
        )
        .await
        .map_err(app_store_err)?;
    if !ids.is_empty() {
        state
            .record_audit(
                &caller.principal_id,
                &caller.upn,
                "app.access.add_requested",
                true,
                json!({
                    "app_id": app.id,
                    "scope": req.scope,
                    "principals": principals.iter().map(|p| &p.id).collect::<Vec<_>>(),
                    "confirmations": ids,
                }),
            )
            .await;
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_scopes_parse() {
        assert_eq!(scope_from(None, None).unwrap(), AccessScope::Prod);
        assert_eq!(
            scope_from(Some("review"), Some(3)).unwrap(),
            AccessScope::Review { release: 3 }
        );
        assert!(scope_from(Some("review"), None).is_err());
        assert!(scope_from(Some("prod"), Some(1)).is_err());
        assert!(scope_from(Some("staging"), None).is_err());
        assert_eq!(
            clean_names(&[" a@x ".into(), "A@X".into(), "".into()]),
            vec!["a@x".to_string()]
        );
    }
}
