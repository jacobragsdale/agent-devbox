//! Records for releases, grants, confirmations and deployer reports, and the rules about
//! them that need no database. `release_store_pg.rs` applies them.
//!
//! Rules that decide authority live here, in one transaction each: a confirmation is
//! applied only while every value it is bound to is unchanged, a deployer report never
//! moves a release back past a newer request, and a target's revision only rises.

use agent_devbox_protocol::{
    AccessScope, AppRole, AppState, BuildStatus, ConfirmationKind, ConfirmationState,
    ObservedState, PrincipalKind, RequestedState, Target,
};
use agent_devbox_source::BuildRunState;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::store::{AppRecord, RollbackPrompt};
use crate::store::StoreError;

/// Requested and observed state of one release on one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRecord {
    pub requested: RequestedState,
    pub observed: ObservedState,
    /// Revision of the latest request about this release on this target.
    pub revision: u64,
    /// The revision the deployer stamped on what it last reported, once accepted.
    pub observed_revision: Option<u64>,
    pub expires_at: Option<DateTime<Utc>>,
    pub observed_at: Option<DateTime<Utc>>,
    pub message: Option<String>,
    pub host: Option<String>,
}

impl TargetRecord {
    pub fn none() -> Self {
        Self {
            requested: RequestedState::None,
            observed: ObservedState::Unknown,
            revision: 0,
            observed_revision: None,
            expires_at: None,
            observed_at: None,
            message: None,
            host: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseRecord {
    pub app_id: String,
    pub number: u32,
    pub release_id: String,
    pub source_commit: String,
    pub template_version: String,
    pub build: BuildStatus,
    pub build_message: Option<String>,
    pub build_run_id: Option<u64>,
    pub build_run_attempt: Option<u32>,
    pub build_artifact_name: Option<String>,
    pub build_url: Option<String>,
    pub build_run_state: Option<BuildRunState>,
    /// Platform-repository commit the build ran from, as the source host reported it.
    pub build_pipeline_commit: Option<String>,
    pub image_digest: Option<String>,
    pub evidence: Option<Value>,
    pub dev: TargetRecord,
    pub prod: TargetRecord,
    /// The current prod request is a rollback: `main` is never moved for it.
    pub prod_rollback: bool,
    pub dev_served_at: Option<DateTime<Utc>>,
    pub prod_last_healthy_at: Option<DateTime<Utc>>,
    pub prod_published_revision: Option<u64>,
    pub owner_confirmed_by: Option<String>,
    pub owner_confirmed_by_upn: Option<String>,
    pub owner_confirmed_at: Option<DateTime<Utc>>,
    pub created_by: String,
    pub created_by_upn: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub rediscovered: bool,
}

impl ReleaseRecord {
    pub fn target(&self, target: Target) -> &TargetRecord {
        match target {
            Target::Dev => &self.dev,
            Target::Prod => &self.prod,
        }
    }

    pub fn target_mut(&mut self, target: Target) -> &mut TargetRecord {
        match target {
            Target::Dev => &mut self.dev,
            Target::Prod => &mut self.prod,
        }
    }

    /// A review that is requested and unexpired at `now`.
    pub fn review_live(&self, now: DateTime<Utc>) -> bool {
        self.dev.requested == RequestedState::Serve && self.dev.expires_at.is_none_or(|e| e > now)
    }
}

/// What `deploy dev` writes. The review host is `<slug>-r<number>-<nonce>.<dev_domain>`,
/// composed once the number is allocated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRelease {
    pub app_id: String,
    pub release_id: String,
    pub source_commit: String,
    pub template_version: String,
    pub host_nonce: String,
    pub dev_domain: String,
    pub expires_at: DateTime<Utc>,
    pub created_by: String,
    pub created_by_upn: String,
    pub now: DateTime<Utc>,
}

pub fn review_host(slug: &str, number: u32, nonce: &str, domain: &str) -> String {
    format!("{slug}-r{number}-{nonce}.{domain}")
}

/// Fields of a build to change. `None` leaves a field as it is. A `built` release never
/// goes back to another status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildUpdate {
    pub status: Option<BuildStatus>,
    pub run_id: Option<u64>,
    pub run_attempt: Option<u32>,
    pub artifact_name: Option<String>,
    pub url: Option<String>,
    pub run_state: Option<BuildRunState>,
    pub pipeline_commit: Option<String>,
    /// `Some(None)` clears the message.
    pub message: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedUpdate {
    /// The revision the deployer stamped. Below the recorded one, the update is stale.
    pub revision: u64,
    pub state: ObservedState,
    pub message: Option<String>,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRecord {
    pub id: String,
    pub app_id: String,
    pub scope: AccessScope,
    pub principal_kind: PrincipalKind,
    /// Stable directory ID, never a name.
    pub principal_id: String,
    pub display_name: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub granted_by: String,
    pub granted_by_upn: String,
    pub granted_at: DateTime<Utc>,
    pub confirmation_id: Option<String>,
    pub suspended_at: Option<DateTime<Utc>>,
    pub suspended_reason: Option<String>,
}

impl GrantRecord {
    /// Gives access: not suspended and not expired.
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        self.suspended_at.is_none() && self.expires_at.is_none_or(|e| e > now)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmationRecord {
    pub id: String,
    pub app_id: String,
    pub kind: ConfirmationKind,
    pub state: ConfirmationState,
    pub required_role: AppRole,
    pub requested_by: String,
    pub requested_by_upn: String,
    pub summary: String,
    /// Kind-specific: the principals of a grant, the releases of a switch.
    pub payload: Value,
    pub access_revision: u64,
    /// Release and rollback only: the prod revision it was requested at.
    pub prod_revision: Option<u64>,
    pub image_digest: Option<String>,
    pub release_number: Option<u32>,
    pub operation_id: Option<String>,
    /// An approver's confirmation points at the owner's confirmation it belongs to.
    pub parent_id: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub decided_by: Option<String>,
    pub decided_by_upn: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// What a confirmation changes when it is confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmEffect {
    None,
    /// Inserted (or un-suspended) only when every confirmation of the group, this one
    /// included, is confirmed. Bumps the app's access revision.
    Grants(Vec<GrantRecord>),
    /// Requests `serve` for `release` on prod at the next prod revision and `stopped` for
    /// whatever was requested before.
    ProdSwitch {
        release: u32,
        prod_host: String,
        /// A rollback: recorded on the release so `main` is never moved for it.
        rollback: bool,
        /// Replaces the app's rollback question; a release clears it.
        rollback_prompt: Option<RollbackPrompt>,
    },
}

/// What became of one deployer report about one release.
#[derive(Debug, Clone, PartialEq)]
pub enum ObservedOutcome {
    Recorded(Box<ReleaseRecord>),
    /// Its revision is below the current request's.
    Stale,
    /// Not what the API asked for; nothing is recorded.
    Refused(&'static str),
}

/// Control flag set by `restore.sh` after a database restore and cleared by reconcile.
pub const RESTORE_PENDING: &str = "restore_pending";

#[derive(Debug, Clone, PartialEq)]
pub struct DecideRequest {
    pub confirmation_id: String,
    /// `false` rejects. A rejection needs no bound value to be unchanged.
    pub confirm: bool,
    pub actor_id: String,
    pub actor_upn: String,
    pub now: DateTime<Utc>,
    /// The other confirmations that must also be confirmed before the effect applies. On
    /// a rejection, the pending ones are superseded.
    pub group: Vec<String>,
    pub effect: ConfirmEffect,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecideOutcome {
    /// Confirmed or rejected. `applied` is true when the effect took place.
    Decided {
        record: ConfirmationRecord,
        applied: bool,
    },
    /// A bound value changed; the confirmation is now `superseded`.
    Superseded(ConfirmationRecord),
    /// Past its expiry; now `expired`.
    Expired(ConfirmationRecord),
    /// Already decided, expired or superseded before this request.
    NotPending(ConfirmationRecord),
}

/// Pause (`Some`) or resume (`None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseInfo {
    pub reason: String,
    pub actor_upn: String,
}

/// Why a pending confirmation cannot be confirmed now, if it cannot.
pub(crate) enum BoundCheck {
    Ok,
    Expired,
    Superseded,
}

/// The single check every confirmation passes before its effect applies.
pub(crate) fn check_bound(
    conf: &ConfirmationRecord,
    app: &AppRecord,
    release_digest: Option<Option<&str>>,
    now: DateTime<Utc>,
    confirm: bool,
) -> BoundCheck {
    if conf.expires_at <= now {
        return BoundCheck::Expired;
    }
    if !confirm {
        return BoundCheck::Ok;
    }
    if app.state != AppState::Active || app.access_revision != conf.access_revision {
        return BoundCheck::Superseded;
    }
    if let Some(bound) = conf.prod_revision {
        if app.prod_revision != bound {
            return BoundCheck::Superseded;
        }
    }
    if let Some(digest) = &conf.image_digest {
        if release_digest != Some(Some(digest.as_str())) {
            return BoundCheck::Superseded;
        }
    }
    BoundCheck::Ok
}

pub(crate) fn decided(
    mut conf: ConfirmationRecord,
    state: ConfirmationState,
    req: &DecideRequest,
) -> ConfirmationRecord {
    conf.state = state;
    conf.decided_at = Some(req.now);
    if matches!(
        state,
        ConfirmationState::Confirmed | ConfirmationState::Rejected
    ) {
        conf.decided_by = Some(req.actor_id.clone());
        conf.decided_by_upn = Some(req.actor_upn.clone());
    }
    conf
}

/// The rules for one deployer report about one release. A report
/// counts only for the revision the API requested: below it is stale, above it is not
/// something the API asked for. `Serving` counts only while serving is requested, and a
/// review's first serve (the promotion gate) only while the review is unexpired.
pub(crate) fn apply_observed(
    r: &mut ReleaseRecord,
    target: Target,
    update: &ObservedUpdate,
) -> Result<(), ObservedOutcome> {
    let t = r.target(target);
    if update.revision < t.revision {
        return Err(ObservedOutcome::Stale);
    }
    if update.revision > t.revision {
        return Err(ObservedOutcome::Refused("revision_ahead"));
    }
    let serving = update.state == ObservedState::Serving;
    if serving && t.requested != RequestedState::Serve {
        return Err(ObservedOutcome::Refused("not_requested"));
    }
    let review_live = r.review_live(update.now);
    let t = r.target_mut(target);
    t.observed = update.state;
    t.observed_at = Some(update.now);
    t.observed_revision = Some(update.revision);
    t.message = update.message.clone();
    if serving {
        match target {
            Target::Dev if review_live => {
                r.dev_served_at.get_or_insert(update.now);
            }
            Target::Dev => {}
            Target::Prod => r.prod_last_healthy_at = Some(update.now),
        }
    }
    r.updated_at = update.now;
    Ok(())
}

/// The record `deploy dev` inserts: requested to serve on dev at
/// `revision`, reusing `reuse`'s image when another release built the same commit.
pub(crate) fn new_release_record(
    new: &NewRelease,
    slug: &str,
    number: u32,
    revision: u64,
    reuse: Option<&ReleaseRecord>,
) -> ReleaseRecord {
    let mut record = ReleaseRecord {
        app_id: new.app_id.clone(),
        number,
        release_id: new.release_id.clone(),
        source_commit: new.source_commit.clone(),
        template_version: new.template_version.clone(),
        build: BuildStatus::Pending,
        build_message: None,
        build_run_id: None,
        build_run_attempt: None,
        build_artifact_name: None,
        build_url: None,
        build_run_state: None,
        build_pipeline_commit: None,
        image_digest: None,
        evidence: None,
        dev: TargetRecord {
            requested: RequestedState::Serve,
            revision,
            expires_at: Some(new.expires_at),
            host: Some(review_host(slug, number, &new.host_nonce, &new.dev_domain)),
            ..TargetRecord::none()
        },
        prod: TargetRecord::none(),
        prod_rollback: false,
        dev_served_at: None,
        prod_last_healthy_at: None,
        prod_published_revision: None,
        owner_confirmed_by: None,
        owner_confirmed_by_upn: None,
        owner_confirmed_at: None,
        created_by: new.created_by.clone(),
        created_by_upn: new.created_by_upn.clone(),
        created_at: new.now,
        updated_at: new.now,
        rediscovered: false,
    };
    if let Some(source) = reuse {
        record.build = BuildStatus::Built;
        record.image_digest = source.image_digest.clone();
        record.evidence = source.evidence.clone();
        record.build_run_id = source.build_run_id;
        record.build_run_attempt = source.build_run_attempt;
        record.build_run_state = source.build_run_state;
        record.build_pipeline_commit = source.build_pipeline_commit.clone();
        record.build_message = Some(format!("reuses the image of release {}", source.number));
    }
    record
}

pub fn new_grant_id() -> String {
    format!("gr-{}", Uuid::new_v4().simple())
}

// ---------------------------------------------------------------------------------------
// Memory implementation
// ---------------------------------------------------------------------------------------

/// Stable text forms stored in PostgreSQL.
pub(crate) mod text {
    use super::*;

    pub fn build_status(s: BuildStatus) -> &'static str {
        match s {
            BuildStatus::Pending => "pending",
            BuildStatus::Dispatched => "dispatched",
            BuildStatus::Running => "running",
            BuildStatus::Built => "built",
            BuildStatus::Failed => "failed",
        }
    }

    pub fn parse_build_status(raw: &str) -> Result<BuildStatus, StoreError> {
        Ok(match raw {
            "pending" => BuildStatus::Pending,
            "dispatched" => BuildStatus::Dispatched,
            "running" => BuildStatus::Running,
            "built" => BuildStatus::Built,
            "failed" => BuildStatus::Failed,
            other => return Err(bad("build status", other)),
        })
    }

    pub fn run_state(s: BuildRunState) -> &'static str {
        match s {
            BuildRunState::Queued => "queued",
            BuildRunState::Running => "running",
            BuildRunState::Succeeded => "succeeded",
            BuildRunState::Failed => "failed",
        }
    }

    pub fn parse_run_state(raw: &str) -> Result<BuildRunState, StoreError> {
        Ok(match raw {
            "queued" => BuildRunState::Queued,
            "running" => BuildRunState::Running,
            "succeeded" => BuildRunState::Succeeded,
            "failed" => BuildRunState::Failed,
            other => return Err(bad("run state", other)),
        })
    }

    pub fn requested(s: RequestedState) -> &'static str {
        match s {
            RequestedState::None => "none",
            RequestedState::Serve => "serve",
            RequestedState::Stopped => "stopped",
        }
    }

    pub fn parse_requested(raw: &str) -> Result<RequestedState, StoreError> {
        Ok(match raw {
            "none" => RequestedState::None,
            "serve" => RequestedState::Serve,
            "stopped" => RequestedState::Stopped,
            other => return Err(bad("requested state", other)),
        })
    }

    pub fn observed(s: ObservedState) -> &'static str {
        match s {
            ObservedState::Unknown => "unknown",
            ObservedState::Progressing => "progressing",
            ObservedState::Serving => "serving",
            ObservedState::Stopped => "stopped",
            ObservedState::Failed => "failed",
        }
    }

    pub fn parse_observed(raw: &str) -> Result<ObservedState, StoreError> {
        Ok(match raw {
            "unknown" => ObservedState::Unknown,
            "progressing" => ObservedState::Progressing,
            "serving" => ObservedState::Serving,
            "stopped" => ObservedState::Stopped,
            "failed" => ObservedState::Failed,
            other => return Err(bad("observed state", other)),
        })
    }

    pub fn kind(k: ConfirmationKind) -> &'static str {
        match k {
            ConfirmationKind::Grant => "grant",
            ConfirmationKind::AudienceApproval => "audience_approval",
            ConfirmationKind::Release => "release",
            ConfirmationKind::Rollback => "rollback",
        }
    }

    pub fn parse_kind(raw: &str) -> Result<ConfirmationKind, StoreError> {
        Ok(match raw {
            "grant" => ConfirmationKind::Grant,
            "audience_approval" => ConfirmationKind::AudienceApproval,
            "release" => ConfirmationKind::Release,
            "rollback" => ConfirmationKind::Rollback,
            other => return Err(bad("confirmation kind", other)),
        })
    }

    pub fn conf_state(s: ConfirmationState) -> &'static str {
        match s {
            ConfirmationState::Pending => "pending",
            ConfirmationState::Confirmed => "confirmed",
            ConfirmationState::Rejected => "rejected",
            ConfirmationState::Expired => "expired",
            ConfirmationState::Superseded => "superseded",
        }
    }

    pub fn parse_conf_state(raw: &str) -> Result<ConfirmationState, StoreError> {
        Ok(match raw {
            "pending" => ConfirmationState::Pending,
            "confirmed" => ConfirmationState::Confirmed,
            "rejected" => ConfirmationState::Rejected,
            "expired" => ConfirmationState::Expired,
            "superseded" => ConfirmationState::Superseded,
            other => return Err(bad("confirmation state", other)),
        })
    }

    pub fn role(r: AppRole) -> &'static str {
        match r {
            AppRole::Owner => "owner",
            AppRole::Viewer => "viewer",
            AppRole::Approver => "approver",
            AppRole::Admin => "admin",
        }
    }

    pub fn parse_role(raw: &str) -> Result<AppRole, StoreError> {
        Ok(match raw {
            "owner" => AppRole::Owner,
            "viewer" => AppRole::Viewer,
            "approver" => AppRole::Approver,
            "admin" => AppRole::Admin,
            other => return Err(bad("role", other)),
        })
    }

    pub fn principal_kind(k: PrincipalKind) -> &'static str {
        match k {
            PrincipalKind::User => "user",
            PrincipalKind::Group => "group",
        }
    }

    pub fn parse_principal_kind(raw: &str) -> Result<PrincipalKind, StoreError> {
        Ok(match raw {
            "user" => PrincipalKind::User,
            "group" => PrincipalKind::Group,
            other => return Err(bad("principal kind", other)),
        })
    }

    /// `(scope, review_release)` columns.
    pub fn scope(s: AccessScope) -> (&'static str, Option<i32>) {
        match s {
            AccessScope::Prod => ("prod", None),
            AccessScope::Review { release } => ("review", Some(release as i32)),
        }
    }

    pub fn parse_scope(raw: &str, release: Option<i32>) -> Result<AccessScope, StoreError> {
        match (raw, release) {
            ("prod", _) => Ok(AccessScope::Prod),
            ("review", Some(n)) => Ok(AccessScope::Review {
                release: n.max(0) as u32,
            }),
            (other, _) => Err(bad("grant scope", other)),
        }
    }

    fn bad(what: &str, raw: &str) -> StoreError {
        StoreError::InvalidState(format!("unknown {what} `{raw}`"))
    }
}
