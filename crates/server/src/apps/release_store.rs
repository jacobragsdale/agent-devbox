//! Records for releases, grants, confirmations and deployer reports, and the in-memory
//! implementation. The PostgreSQL implementation is in `release_store_pg.rs`; both are
//! covered by one conformance suite and must stay equivalent.
//!
//! Rules that decide authority live here, in one transaction each: a confirmation is
//! applied only while every value it is bound to is unchanged, a deployer report never
//! moves a release back past a newer request, and a target's revision only rises.

use agent_devbox_protocol::{
    AccessScope, AppRole, AppState, BuildStatus, ConfirmationKind, ConfirmationState,
    ObservedReport, ObservedState, PrincipalKind, RequestedState, Target,
};
use agent_devbox_source::BuildRunState;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::store::{AppRecord, MemoryAppData, MemoryAppStore, RollbackPrompt};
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

    fn same_principal(&self, other: &GrantRecord) -> bool {
        self.app_id == other.app_id
            && self.scope == other.scope
            && self.principal_kind == other.principal_kind
            && self.principal_id == other.principal_id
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
        /// Replaces the app's rollback question (`None` clears it).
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

#[async_trait]
pub trait ReleaseStore: Send + Sync {
    // --- releases ---------------------------------------------------------------------

    /// Inserts a release with the next number, requests `serve` on dev at the app's next dev
    /// revision and, when another release of the app built the same commit and template
    /// version, reuses its image. Refused (`Conflict`) while the app is paused. A release
    /// ID that already exists returns that release and `false`. Records the number on
    /// `op_id`'s progress.
    async fn create_release(
        &self,
        new: NewRelease,
        op_id: &str,
    ) -> Result<(ReleaseRecord, bool), StoreError>;

    async fn get_release(
        &self,
        app_id: &str,
        number: u32,
    ) -> Result<Option<ReleaseRecord>, StoreError>;

    async fn get_release_by_id(
        &self,
        release_id: &str,
    ) -> Result<Option<ReleaseRecord>, StoreError>;

    async fn find_release_by_dev_host(
        &self,
        host: &str,
    ) -> Result<Option<ReleaseRecord>, StoreError>;

    /// One app's releases, oldest first.
    async fn list_releases(&self, app_id: &str) -> Result<Vec<ReleaseRecord>, StoreError>;

    /// Every release, by app and number.
    async fn list_all_releases(&self) -> Result<Vec<ReleaseRecord>, StoreError>;

    async fn update_build(
        &self,
        release_id: &str,
        update: BuildUpdate,
    ) -> Result<ReleaseRecord, StoreError>;

    /// Marks the build `built` with its digest. Repeating it with the same digest is
    /// accepted; another digest is `Conflict`.
    async fn record_built(
        &self,
        release_id: &str,
        digest: &str,
        evidence: Value,
    ) -> Result<ReleaseRecord, StoreError>;

    /// Records what a deployer observed, by the rules of [`apply_observed`].
    async fn record_observed(
        &self,
        app_id: &str,
        number: u32,
        target: Target,
        update: ObservedUpdate,
    ) -> Result<ObservedOutcome, StoreError>;

    /// Recovery: raises the app's prod revision to at least `at_least` and re-requests
    /// every release requested to serve on prod at it. Returns the new revision.
    async fn raise_prod_revision(&self, app_id: &str, at_least: u64) -> Result<u64, StoreError>;

    /// `main` and the repository stamps match this release at `revision`.
    async fn mark_published(
        &self,
        app_id: &str,
        number: u32,
        revision: u64,
    ) -> Result<(), StoreError>;

    /// Requests `stopped` on dev for every review that expired by `now` and deletes their
    /// review grants. Returns the stopped releases.
    async fn stop_expired_reviews(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReleaseRecord>, StoreError>;

    async fn save_observed_report(
        &self,
        target: Target,
        report: &ObservedReport,
        at: DateTime<Utc>,
    ) -> Result<(), StoreError>;

    async fn get_observed_report(
        &self,
        target: Target,
    ) -> Result<Option<(ObservedReport, DateTime<Utc>)>, StoreError>;

    /// Recovery: records a release a deployer observed. When it is requested on prod, every
    /// other prod request of the app becomes `stopped`. Raises the app's revisions to at
    /// least the record's. `false` when the number or release ID is already taken.
    async fn insert_rediscovered_release(&self, record: ReleaseRecord) -> Result<bool, StoreError>;

    /// Recovery: a known release that prod observes serving becomes the requested one, at
    /// least at the observed revision.
    async fn adopt_prod_release(
        &self,
        app_id: &str,
        number: u32,
        revision: u64,
        prod_host: &str,
    ) -> Result<(), StoreError>;

    // --- app state ----------------------------------------------------------------------

    /// Pauses (`Some`) or resumes (`None`) the app: both target revisions rise, every
    /// release requested to serve is re-requested at the new revisions and, on pause,
    /// pending confirmations are superseded. Returns the app, whether anything changed and
    /// how many confirmations were superseded.
    async fn set_app_paused(
        &self,
        app_id: &str,
        pause: Option<PauseInfo>,
        now: DateTime<Utc>,
    ) -> Result<(AppRecord, bool, u32), StoreError>;

    async fn set_rollback_prompt(
        &self,
        app_id: &str,
        prompt: Option<RollbackPrompt>,
    ) -> Result<(), StoreError>;

    // --- grants -------------------------------------------------------------------------

    async fn list_grants(&self, app_id: &str) -> Result<Vec<GrantRecord>, StoreError>;

    /// Deletes the grants and bumps the access revision. Returns the new revision.
    async fn remove_grants(&self, app_id: &str, ids: &[String]) -> Result<u64, StoreError>;

    /// Recovery after a restore: every grant is suspended until its owner reconfirms it.
    async fn suspend_all_grants(
        &self,
        now: DateTime<Utc>,
        reason: &str,
    ) -> Result<Vec<GrantRecord>, StoreError>;

    // --- confirmations ------------------------------------------------------------------

    /// Inserts all of them or none.
    async fn insert_confirmations(
        &self,
        records: Vec<ConfirmationRecord>,
    ) -> Result<(), StoreError>;

    async fn get_confirmation(&self, id: &str) -> Result<Option<ConfirmationRecord>, StoreError>;

    /// Oldest first.
    async fn list_confirmations(
        &self,
        app_id: &str,
        pending_only: bool,
    ) -> Result<Vec<ConfirmationRecord>, StoreError>;

    /// Single use: decides a pending confirmation and applies its effect in one
    /// transaction, after checking that it is unexpired, the app is active and every bound
    /// value (access revision, prod revision, release digest) is unchanged.
    async fn decide_confirmation(&self, req: DecideRequest) -> Result<DecideOutcome, StoreError>;

    /// Marks pending confirmations past their expiry `expired`.
    async fn expire_confirmations(&self, now: DateTime<Utc>) -> Result<u32, StoreError>;

    /// Supersedes the pending confirmations of one app, or of every app.
    async fn supersede_pending_confirmations(
        &self,
        app_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<u32, StoreError>;

    /// After a restore, in one transaction: supersedes every pending confirmation, then
    /// suspends every grant. Returns the number superseded and the grants.
    async fn invalidate_authority(
        &self,
        now: DateTime<Utc>,
        reason: &str,
    ) -> Result<(u32, Vec<GrantRecord>), StoreError>;

    // --- control flags ------------------------------------------------------------------

    /// When the flag was set, if it is set.
    async fn get_control_flag(&self, name: &str) -> Result<Option<DateTime<Utc>>, StoreError>;

    async fn set_control_flag(&self, name: &str, at: DateTime<Utc>) -> Result<(), StoreError>;

    async fn clear_control_flag(&self, name: &str) -> Result<(), StoreError>;

    // --- single-use credentials ---------------------------------------------------------

    /// Records `id` as used. `false` when it was used before. Forgets IDs past expiry.
    async fn use_token_once(
        &self,
        id: &str,
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;
}

// ---------------------------------------------------------------------------------------
// Rules shared by both stores
// ---------------------------------------------------------------------------------------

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

/// The rules for one deployer report about one release, shared by both stores. A report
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

/// The record `deploy dev` inserts, shared by both stores: requested to serve on dev at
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

/// Runs `f` on a copy and keeps the copy only when `f` succeeds, so a failing memory
/// operation changes nothing, as a rolled-back PostgreSQL transaction would.
fn transact<T>(
    data: &mut MemoryAppData,
    f: impl FnOnce(&mut MemoryAppData) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let mut work = data.clone();
    let out = f(&mut work)?;
    *data = work;
    Ok(out)
}

fn app_mut<'a>(data: &'a mut MemoryAppData, app_id: &str) -> Result<&'a mut AppRecord, StoreError> {
    data.apps.get_mut(app_id).ok_or(StoreError::Missing("app"))
}

fn release_mut<'a>(
    data: &'a mut MemoryAppData,
    app_id: &str,
    number: u32,
) -> Result<&'a mut ReleaseRecord, StoreError> {
    data.releases
        .iter_mut()
        .find(|r| r.app_id == app_id && r.number == number)
        .ok_or(StoreError::Missing("release"))
}

fn sorted(mut releases: Vec<ReleaseRecord>) -> Vec<ReleaseRecord> {
    releases.sort_by(|a, b| a.app_id.cmp(&b.app_id).then(a.number.cmp(&b.number)));
    releases
}

fn supersede_pending(data: &mut MemoryAppData, app_id: Option<&str>, now: DateTime<Utc>) -> u32 {
    let mut n = 0;
    for c in data.confirmations.iter_mut() {
        if c.state == ConfirmationState::Pending && app_id.is_none_or(|a| a == c.app_id) {
            c.state = ConfirmationState::Superseded;
            c.decided_at = Some(now);
            n += 1;
        }
    }
    n
}

/// Prod requests `stopped` for every release of `app_id` but `keep`, at `revision`: every
/// change of a request carries a revision the deployer has not stamped yet.
fn stop_other_prod(
    data: &mut MemoryAppData,
    app_id: &str,
    keep: u32,
    revision: u64,
    now: DateTime<Utc>,
) {
    for r in data.releases.iter_mut() {
        if r.app_id == app_id && r.number != keep && r.prod.requested == RequestedState::Serve {
            r.prod.requested = RequestedState::Stopped;
            r.prod.revision = r.prod.revision.max(revision);
            r.updated_at = now;
        }
    }
}

/// The app's next dev revision, taken under the store's lock.
fn next_dev_revision(
    data: &mut MemoryAppData,
    app_id: &str,
    now: DateTime<Utc>,
) -> Result<u64, StoreError> {
    let app = app_mut(data, app_id)?;
    app.dev_revision += 1;
    app.updated_at = now;
    Ok(app.dev_revision)
}

#[async_trait]
impl ReleaseStore for MemoryAppStore {
    async fn create_release(
        &self,
        new: NewRelease,
        op_id: &str,
    ) -> Result<(ReleaseRecord, bool), StoreError> {
        let mut data = self.inner.write().await;
        if let Some(existing) = data
            .releases
            .iter()
            .find(|r| r.release_id == new.release_id)
        {
            return Ok((existing.clone(), false));
        }
        if !data.ops.contains_key(op_id) {
            return Err(StoreError::Missing("operation"));
        }
        let app = data
            .apps
            .get(&new.app_id)
            .ok_or(StoreError::Missing("app"))?
            .clone();
        if app.state != AppState::Active {
            return Err(StoreError::Conflict("the app is paused".into()));
        }
        let number = data
            .releases
            .iter()
            .filter(|r| r.app_id == new.app_id)
            .map(|r| r.number)
            .max()
            .unwrap_or(0)
            + 1;
        let reuse = data
            .releases
            .iter()
            .filter(|r| {
                r.app_id == new.app_id
                    && r.source_commit == new.source_commit
                    && r.template_version == new.template_version
                    && r.build == BuildStatus::Built
                    && r.image_digest.is_some()
            })
            .max_by_key(|r| r.number)
            .cloned();
        let revision = app.dev_revision + 1;
        let record = new_release_record(&new, &app.slug, number, revision, reuse.as_ref());
        if data
            .releases
            .iter()
            .any(|r| r.dev.host.is_some() && r.dev.host == record.dev.host)
        {
            return Err(StoreError::Conflict("review host already taken".into()));
        }
        let app = app_mut(&mut data, &new.app_id)?;
        app.dev_revision = revision;
        app.updated_at = new.now;
        if let Some(op) = data.ops.get_mut(op_id) {
            super::store::merge_object(&mut op.progress, serde_json::json!({ "number": number }));
            op.updated_at = new.now;
        }
        data.releases.push(record.clone());
        Ok((record, true))
    }

    async fn get_release(
        &self,
        app_id: &str,
        number: u32,
    ) -> Result<Option<ReleaseRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(data
            .releases
            .iter()
            .find(|r| r.app_id == app_id && r.number == number)
            .cloned())
    }

    async fn get_release_by_id(
        &self,
        release_id: &str,
    ) -> Result<Option<ReleaseRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(data
            .releases
            .iter()
            .find(|r| r.release_id == release_id)
            .cloned())
    }

    async fn find_release_by_dev_host(
        &self,
        host: &str,
    ) -> Result<Option<ReleaseRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(data
            .releases
            .iter()
            .find(|r| r.dev.host.as_deref() == Some(host))
            .cloned())
    }

    async fn list_releases(&self, app_id: &str) -> Result<Vec<ReleaseRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(sorted(
            data.releases
                .iter()
                .filter(|r| r.app_id == app_id)
                .cloned()
                .collect(),
        ))
    }

    async fn list_all_releases(&self) -> Result<Vec<ReleaseRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(sorted(data.releases.clone()))
    }

    async fn update_build(
        &self,
        release_id: &str,
        update: BuildUpdate,
    ) -> Result<ReleaseRecord, StoreError> {
        let mut data = self.inner.write().await;
        let r = data
            .releases
            .iter_mut()
            .find(|r| r.release_id == release_id)
            .ok_or(StoreError::Missing("release"))?;
        if let Some(status) = update.status {
            if r.build != BuildStatus::Built {
                r.build = status;
            }
        }
        if update.run_id.is_some() {
            r.build_run_id = update.run_id;
        }
        if update.run_attempt.is_some() {
            r.build_run_attempt = update.run_attempt;
        }
        if update.artifact_name.is_some() {
            r.build_artifact_name = update.artifact_name;
        }
        if update.url.is_some() {
            r.build_url = update.url;
        }
        if update.run_state.is_some() {
            r.build_run_state = update.run_state;
        }
        if update.pipeline_commit.is_some() {
            r.build_pipeline_commit = update.pipeline_commit;
        }
        if let Some(message) = update.message {
            r.build_message = message;
        }
        r.updated_at = Utc::now();
        Ok(r.clone())
    }

    async fn record_built(
        &self,
        release_id: &str,
        digest: &str,
        evidence: Value,
    ) -> Result<ReleaseRecord, StoreError> {
        let mut data = self.inner.write().await;
        let r = data
            .releases
            .iter()
            .find(|r| r.release_id == release_id)
            .ok_or(StoreError::Missing("release"))?;
        if r.build == BuildStatus::Built {
            return match r.image_digest.as_deref() {
                Some(d) if d == digest => Ok(r.clone()),
                _ => Err(StoreError::Conflict(
                    "the release is already built with another image".into(),
                )),
            };
        }
        let (app_id, number, serving) = (
            r.app_id.clone(),
            r.number,
            r.dev.requested == RequestedState::Serve,
        );
        let now = Utc::now();
        // The review becomes servable now: it needs a revision above any the deployer has
        // stamped for the app since the release was created.
        let revision = if serving {
            Some(next_dev_revision(&mut data, &app_id, now)?)
        } else {
            None
        };
        let r = release_mut(&mut data, &app_id, number)?;
        if let Some(revision) = revision {
            r.dev.revision = revision;
        }
        r.build = BuildStatus::Built;
        r.image_digest = Some(digest.to_string());
        r.evidence = Some(evidence);
        r.build_message = None;
        r.updated_at = now;
        Ok(r.clone())
    }

    async fn record_observed(
        &self,
        app_id: &str,
        number: u32,
        target: Target,
        update: ObservedUpdate,
    ) -> Result<ObservedOutcome, StoreError> {
        let mut data = self.inner.write().await;
        let r = release_mut(&mut data, app_id, number)?;
        let mut work = r.clone();
        match apply_observed(&mut work, target, &update) {
            Ok(()) => {
                *r = work.clone();
                Ok(ObservedOutcome::Recorded(Box::new(work)))
            }
            Err(outcome) => Ok(outcome),
        }
    }

    async fn raise_prod_revision(&self, app_id: &str, at_least: u64) -> Result<u64, StoreError> {
        let mut data = self.inner.write().await;
        transact(&mut data, |data| {
            let app = app_mut(data, app_id)?;
            app.prod_revision = app.prod_revision.max(at_least);
            app.updated_at = Utc::now();
            let rev = app.prod_revision;
            for r in data.releases.iter_mut().filter(|r| r.app_id == app_id) {
                if r.prod.requested == RequestedState::Serve {
                    r.prod.revision = rev;
                }
            }
            Ok(rev)
        })
    }

    async fn mark_published(
        &self,
        app_id: &str,
        number: u32,
        revision: u64,
    ) -> Result<(), StoreError> {
        let mut data = self.inner.write().await;
        release_mut(&mut data, app_id, number)?.prod_published_revision = Some(revision);
        Ok(())
    }

    async fn stop_expired_reviews(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<ReleaseRecord>, StoreError> {
        let mut data = self.inner.write().await;
        let expiring = |r: &ReleaseRecord| {
            r.dev.requested == RequestedState::Serve && r.dev.expires_at.is_some_and(|e| e <= now)
        };
        let mut app_ids: Vec<String> = data
            .releases
            .iter()
            .filter(|r| expiring(r))
            .map(|r| r.app_id.clone())
            .collect();
        app_ids.sort();
        app_ids.dedup();
        let mut stopped = Vec::new();
        for app_id in app_ids {
            let revision = next_dev_revision(&mut data, &app_id, now)?;
            for r in data.releases.iter_mut().filter(|r| r.app_id == app_id) {
                if expiring(r) {
                    r.dev.requested = RequestedState::Stopped;
                    r.dev.revision = revision;
                    r.updated_at = now;
                    stopped.push(r.clone());
                }
            }
        }
        data.grants.retain(|g| {
            !stopped.iter().any(|r| {
                g.app_id == r.app_id && g.scope == AccessScope::Review { release: r.number }
            })
        });
        Ok(stopped)
    }

    async fn save_observed_report(
        &self,
        target: Target,
        report: &ObservedReport,
        at: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let mut data = self.inner.write().await;
        data.observed.insert(target.as_str(), (report.clone(), at));
        Ok(())
    }

    async fn get_observed_report(
        &self,
        target: Target,
    ) -> Result<Option<(ObservedReport, DateTime<Utc>)>, StoreError> {
        let data = self.inner.read().await;
        Ok(data.observed.get(target.as_str()).cloned())
    }

    async fn insert_rediscovered_release(&self, record: ReleaseRecord) -> Result<bool, StoreError> {
        let mut data = self.inner.write().await;
        if !data.apps.contains_key(&record.app_id) {
            return Err(StoreError::Missing("app"));
        }
        if data.releases.iter().any(|r| {
            r.release_id == record.release_id
                || (r.app_id == record.app_id && r.number == record.number)
        }) {
            return Ok(false);
        }
        if record.prod.requested == RequestedState::Serve {
            stop_other_prod(
                &mut data,
                &record.app_id,
                record.number,
                record.prod.revision,
                record.updated_at,
            );
        }
        let app = app_mut(&mut data, &record.app_id)?;
        app.dev_revision = app.dev_revision.max(record.dev.revision);
        app.prod_revision = app.prod_revision.max(record.prod.revision);
        data.releases.push(record);
        Ok(true)
    }

    async fn adopt_prod_release(
        &self,
        app_id: &str,
        number: u32,
        revision: u64,
        prod_host: &str,
    ) -> Result<(), StoreError> {
        let mut data = self.inner.write().await;
        transact(&mut data, |data| {
            let now = Utc::now();
            let r = release_mut(data, app_id, number)?;
            r.prod.requested = RequestedState::Serve;
            r.prod.revision = r.prod.revision.max(revision);
            r.prod.host.get_or_insert_with(|| prod_host.to_string());
            r.prod_rollback = false;
            r.updated_at = now;
            let rev = r.prod.revision;
            stop_other_prod(data, app_id, number, rev, now);
            let app = app_mut(data, app_id)?;
            app.prod_revision = app.prod_revision.max(rev);
            Ok(())
        })
    }

    async fn set_app_paused(
        &self,
        app_id: &str,
        pause: Option<PauseInfo>,
        now: DateTime<Utc>,
    ) -> Result<(AppRecord, bool, u32), StoreError> {
        let mut data = self.inner.write().await;
        let app = app_mut(&mut data, app_id)?;
        let want = if pause.is_some() {
            AppState::Paused
        } else {
            AppState::Active
        };
        if app.state == want {
            return Ok((app.clone(), false, 0));
        }
        app.state = want;
        app.pause_reason = pause.as_ref().map(|p| p.reason.clone());
        app.paused_by_upn = pause.as_ref().map(|p| p.actor_upn.clone());
        app.paused_at = pause.as_ref().map(|_| now);
        app.dev_revision += 1;
        app.prod_revision += 1;
        app.updated_at = now;
        let (dev, prod) = (app.dev_revision, app.prod_revision);
        for r in data.releases.iter_mut().filter(|r| r.app_id == app_id) {
            if r.dev.requested == RequestedState::Serve {
                r.dev.revision = dev;
            }
            if r.prod.requested == RequestedState::Serve {
                r.prod.revision = prod;
            }
        }
        let superseded = if pause.is_some() {
            supersede_pending(&mut data, Some(app_id), now)
        } else {
            0
        };
        let app = data
            .apps
            .get(app_id)
            .cloned()
            .ok_or(StoreError::Missing("app"))?;
        Ok((app, true, superseded))
    }

    async fn set_rollback_prompt(
        &self,
        app_id: &str,
        prompt: Option<RollbackPrompt>,
    ) -> Result<(), StoreError> {
        let mut data = self.inner.write().await;
        app_mut(&mut data, app_id)?.rollback_prompt = prompt;
        Ok(())
    }

    async fn list_grants(&self, app_id: &str) -> Result<Vec<GrantRecord>, StoreError> {
        let data = self.inner.read().await;
        let mut grants: Vec<GrantRecord> = data
            .grants
            .iter()
            .filter(|g| g.app_id == app_id)
            .cloned()
            .collect();
        grants.sort_by(|a, b| a.granted_at.cmp(&b.granted_at).then(a.id.cmp(&b.id)));
        Ok(grants)
    }

    async fn remove_grants(&self, app_id: &str, ids: &[String]) -> Result<u64, StoreError> {
        let mut data = self.inner.write().await;
        data.grants
            .retain(|g| !(g.app_id == app_id && ids.contains(&g.id)));
        let app = app_mut(&mut data, app_id)?;
        app.access_revision += 1;
        app.updated_at = Utc::now();
        Ok(app.access_revision)
    }

    async fn suspend_all_grants(
        &self,
        now: DateTime<Utc>,
        reason: &str,
    ) -> Result<Vec<GrantRecord>, StoreError> {
        let mut data = self.inner.write().await;
        let mut out = Vec::new();
        for g in data.grants.iter_mut() {
            if g.suspended_at.is_none() {
                g.suspended_at = Some(now);
                g.suspended_reason = Some(reason.to_string());
            }
            out.push(g.clone());
        }
        out.sort_by(|a, b| {
            a.app_id
                .cmp(&b.app_id)
                .then(a.granted_at.cmp(&b.granted_at))
        });
        Ok(out)
    }

    async fn insert_confirmations(
        &self,
        records: Vec<ConfirmationRecord>,
    ) -> Result<(), StoreError> {
        let mut data = self.inner.write().await;
        for r in &records {
            if data.confirmations.iter().any(|c| c.id == r.id) {
                return Err(StoreError::Conflict(format!(
                    "confirmation {} already exists",
                    r.id
                )));
            }
            if !data.apps.contains_key(&r.app_id) {
                return Err(StoreError::Missing("app"));
            }
        }
        data.confirmations.extend(records);
        Ok(())
    }

    async fn get_confirmation(&self, id: &str) -> Result<Option<ConfirmationRecord>, StoreError> {
        let data = self.inner.read().await;
        Ok(data.confirmations.iter().find(|c| c.id == id).cloned())
    }

    async fn list_confirmations(
        &self,
        app_id: &str,
        pending_only: bool,
    ) -> Result<Vec<ConfirmationRecord>, StoreError> {
        let data = self.inner.read().await;
        let mut out: Vec<ConfirmationRecord> = data
            .confirmations
            .iter()
            .filter(|c| {
                c.app_id == app_id && (!pending_only || c.state == ConfirmationState::Pending)
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    async fn decide_confirmation(&self, req: DecideRequest) -> Result<DecideOutcome, StoreError> {
        let mut guard = self.inner.write().await;
        transact(&mut guard, |data| decide_in_memory(data, &req))
    }

    async fn invalidate_authority(
        &self,
        now: DateTime<Utc>,
        reason: &str,
    ) -> Result<(u32, Vec<GrantRecord>), StoreError> {
        let mut data = self.inner.write().await;
        let superseded = supersede_pending(&mut data, None, now);
        for g in data.grants.iter_mut() {
            if g.suspended_at.is_none() {
                g.suspended_at = Some(now);
                g.suspended_reason = Some(reason.to_string());
            }
        }
        let mut grants = data.grants.clone();
        grants.sort_by(|a, b| {
            a.app_id
                .cmp(&b.app_id)
                .then(a.granted_at.cmp(&b.granted_at))
                .then(a.id.cmp(&b.id))
        });
        Ok((superseded, grants))
    }

    async fn get_control_flag(&self, name: &str) -> Result<Option<DateTime<Utc>>, StoreError> {
        Ok(self.inner.read().await.flags.get(name).copied())
    }

    async fn set_control_flag(&self, name: &str, at: DateTime<Utc>) -> Result<(), StoreError> {
        self.inner
            .write()
            .await
            .flags
            .entry(name.to_string())
            .or_insert(at);
        Ok(())
    }

    async fn clear_control_flag(&self, name: &str) -> Result<(), StoreError> {
        self.inner.write().await.flags.remove(name);
        Ok(())
    }

    async fn expire_confirmations(&self, now: DateTime<Utc>) -> Result<u32, StoreError> {
        let mut data = self.inner.write().await;
        let mut n = 0;
        for c in data.confirmations.iter_mut() {
            if c.state == ConfirmationState::Pending && c.expires_at <= now {
                c.state = ConfirmationState::Expired;
                c.decided_at = Some(now);
                n += 1;
            }
        }
        Ok(n)
    }

    async fn supersede_pending_confirmations(
        &self,
        app_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<u32, StoreError> {
        let mut data = self.inner.write().await;
        Ok(supersede_pending(&mut data, app_id, now))
    }

    async fn use_token_once(
        &self,
        id: &str,
        expires_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut data = self.inner.write().await;
        data.used_tokens.retain(|_, exp| *exp > now);
        if data.used_tokens.contains_key(id) {
            return Ok(false);
        }
        data.used_tokens.insert(id.to_string(), expires_at);
        Ok(true)
    }
}

fn decide_in_memory(
    data: &mut MemoryAppData,
    req: &DecideRequest,
) -> Result<DecideOutcome, StoreError> {
    let idx = data
        .confirmations
        .iter()
        .position(|c| c.id == req.confirmation_id)
        .ok_or(StoreError::Missing("confirmation"))?;
    let conf = data.confirmations[idx].clone();
    if conf.state != ConfirmationState::Pending {
        return Ok(DecideOutcome::NotPending(conf));
    }
    let app = data
        .apps
        .get(&conf.app_id)
        .cloned()
        .ok_or(StoreError::Missing("app"))?;
    let digest = conf.release_number.map(|n| {
        data.releases
            .iter()
            .find(|r| r.app_id == conf.app_id && r.number == n)
            .and_then(|r| r.image_digest.as_deref())
    });
    match check_bound(&conf, &app, digest, req.now, req.confirm) {
        BoundCheck::Expired => {
            let rec = decided(conf, ConfirmationState::Expired, req);
            data.confirmations[idx] = rec.clone();
            return Ok(DecideOutcome::Expired(rec));
        }
        BoundCheck::Superseded => {
            let rec = decided(conf, ConfirmationState::Superseded, req);
            data.confirmations[idx] = rec.clone();
            return Ok(DecideOutcome::Superseded(rec));
        }
        BoundCheck::Ok => {}
    }
    if !req.confirm {
        let rec = decided(conf, ConfirmationState::Rejected, req);
        data.confirmations[idx] = rec.clone();
        for c in data.confirmations.iter_mut() {
            if req.group.contains(&c.id) && c.state == ConfirmationState::Pending {
                c.state = ConfirmationState::Superseded;
                c.decided_at = Some(req.now);
            }
        }
        return Ok(DecideOutcome::Decided {
            record: rec,
            applied: false,
        });
    }
    let rec = decided(conf, ConfirmationState::Confirmed, req);
    data.confirmations[idx] = rec.clone();
    let applied = match &req.effect {
        ConfirmEffect::None => false,
        ConfirmEffect::Grants(grants) => {
            let complete = req.group.iter().all(|id| {
                data.confirmations
                    .iter()
                    .any(|c| &c.id == id && c.state == ConfirmationState::Confirmed)
            });
            if complete {
                for g in grants {
                    match data.grants.iter_mut().find(|e| e.same_principal(g)) {
                        Some(existing) => {
                            let id = existing.id.clone();
                            *existing = GrantRecord { id, ..g.clone() };
                        }
                        None => data.grants.push(g.clone()),
                    }
                }
                let app = app_mut(data, &rec.app_id)?;
                app.access_revision += 1;
                app.updated_at = req.now;
            }
            complete
        }
        ConfirmEffect::ProdSwitch {
            release,
            prod_host,
            rollback,
            rollback_prompt,
        } => {
            let app = app_mut(data, &rec.app_id)?;
            app.prod_revision += 1;
            app.rollback_prompt = rollback_prompt.clone();
            app.updated_at = req.now;
            let revision = app.prod_revision;
            stop_other_prod(data, &rec.app_id, *release, revision, req.now);
            let r = release_mut(data, &rec.app_id, *release)?;
            r.prod.requested = RequestedState::Serve;
            r.prod.revision = revision;
            r.prod.host = Some(prod_host.clone());
            r.prod.expires_at = None;
            r.prod_rollback = *rollback;
            r.owner_confirmed_by = Some(req.actor_id.clone());
            r.owner_confirmed_by_upn = Some(req.actor_upn.clone());
            r.owner_confirmed_at = Some(req.now);
            r.updated_at = req.now;
            true
        }
    };
    Ok(DecideOutcome::Decided {
        record: rec,
        applied,
    })
}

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
