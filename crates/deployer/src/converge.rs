//! Converge one namespace to the desired list and observe what runs there.
//!
//! Planning is pure over a [`Snapshot`] of the managed objects; execution applies the plan
//! through the [`Cluster`] and [`Registry`] traits. Rules:
//! - A request below the highest revision stamped for the app changes nothing; one at a
//!   stamped revision must carry the stamped content.
//! - Only an explicit `absent` entry, an expired dev review or a prod replacement removes
//!   anything. What the answer does not name is reported and left running.
//! - Prod serves one release per app and keeps the previous one routed until the new one is
//!   ready. Dev may serve several review releases of an app at once.
//! - Objects without this target's managed labels are never touched.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use agent_devbox_protocol::{
    stamps, DesiredDeployment, DesiredState, ObservedDeployment, ObservedReport, ObservedState,
    Target,
};
use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::Pod;
use serde::Serialize;

use crate::cluster::{Cluster, Kind, Object};
use crate::manifests::{
    app_ingress_name, auth_ingress_name, build_deployment, build_ingresses, build_network_policy,
    build_service, host_in_domain, managed_selector, release_name, validate_desired,
    ManifestConfig, ANN_APPLIED, ANN_STATE, AUTH_INGRESS_SUFFIX, LABEL_INSTANCE, STATE_PAUSED,
    STATE_SERVE,
};
use crate::registry::{tail, Registry};

/// Waiting reasons that mean the release will not start without a new image or fix.
const FAILING_WAIT_REASONS: &[&str] = &[
    "ImagePullBackOff",
    "ErrImagePull",
    "InvalidImageName",
    "CrashLoopBackOff",
    "CreateContainerConfigError",
    "CreateContainerError",
    "RunContainerError",
];
const MAX_MESSAGE_CHARS: usize = 200;
/// Default for `--max-removals-per-pass`.
pub const DEFAULT_MAX_REMOVALS_PER_PASS: usize = 5;

/// Managed objects of this target, read once per pass.
#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    pub objects: BTreeMap<(Kind, String), Object>,
    pub pods: Vec<Pod>,
}

impl Snapshot {
    pub async fn read(cluster: &dyn Cluster, target: Target) -> Result<Self> {
        let selector = managed_selector(target);
        let mut objects = BTreeMap::new();
        for kind in Kind::ALL {
            for object in cluster.list(kind, &selector).await? {
                // The selector is the guard; check again so a lax backend cannot widen it.
                if object.label(stamps::LABEL_MANAGED) == Some("true")
                    && object.label(stamps::LABEL_TARGET) == Some(target.as_str())
                {
                    objects.insert((kind, object.name().to_string()), object);
                }
            }
        }
        let pods = cluster.pods(&selector).await?;
        Ok(Self { objects, pods })
    }

    pub fn get(&self, kind: Kind, name: &str) -> Option<&Object> {
        self.objects.get(&(kind, name.to_string()))
    }

    pub fn deployment(&self, name: &str) -> Option<&Deployment> {
        match self.get(Kind::Deployment, name) {
            Some(Object::Deployment(d)) => Some(d),
            _ => None,
        }
    }

    fn app_of(object: &Object) -> String {
        object
            .label(stamps::LABEL_APP_ID)
            .unwrap_or_default()
            .to_string()
    }

    pub fn app_ids(&self) -> BTreeSet<String> {
        self.objects.values().map(Self::app_of).collect()
    }

    pub fn app_objects(&self, app_id: &str) -> Vec<(Kind, String)> {
        self.objects
            .iter()
            .filter(|(_, o)| Self::app_of(o) == app_id)
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn pods_of(&self, name: &str) -> Vec<&Pod> {
        self.pods
            .iter()
            .filter(|p| {
                p.metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(LABEL_INSTANCE))
                    .map(String::as_str)
                    == Some(name)
            })
            .collect()
    }

    /// Available replicas at least one, status current, and a Ready pod.
    pub fn is_ready(&self, name: &str) -> bool {
        let Some(dep) = self.deployment(name) else {
            return false;
        };
        let replicas = dep.spec.as_ref().and_then(|s| s.replicas).unwrap_or(1);
        let Some(status) = &dep.status else {
            return false;
        };
        replicas >= 1
            && status_is_current(dep)
            && status.available_replicas.unwrap_or(0) >= 1
            && self.pods_of(name).iter().any(|p| pod_ready(p))
    }
}

fn status_is_current(dep: &Deployment) -> bool {
    match (
        dep.metadata.generation,
        dep.status.as_ref().and_then(|s| s.observed_generation),
    ) {
        (Some(generation), Some(observed)) => observed >= generation,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

fn pod_ready(pod: &Pod) -> bool {
    pod.metadata.deletion_timestamp.is_none()
        && pod
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
}

fn annotation<'a>(dep: &'a Deployment, key: &str) -> Option<&'a str> {
    dep.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(key))
        .map(String::as_str)
}

/// The revision stamped on a Deployment. A stamp that does not parse is an error: the app
/// is left alone rather than guessed at.
pub fn stamped_revision(dep: &Deployment) -> Result<Option<u64>, String> {
    match annotation(dep, stamps::ANN_REVISION) {
        None => Ok(None),
        Some(raw) => raw.parse().map(Some).map_err(|_| {
            format!(
                "{}: revision stamp {:?} is not a number",
                dep.metadata.name.as_deref().unwrap_or_default(),
                tail(raw, 40)
            )
        }),
    }
}

/// An `expires_at` in the past means absent on dev, whatever the API last said. Prod
/// requests never expire: only an explicit entry removes a production release.
pub fn effective_state(d: &DesiredDeployment, now: DateTime<Utc>, target: Target) -> DesiredState {
    if target == Target::Dev && d.expires_at.is_some_and(|t| t <= now) {
        DesiredState::Absent
    } else {
        d.state
    }
}

/// True when `desired` differs from what was last applied, or the live Deployment drifted
/// in the two fields that matter most (replicas, image).
pub fn needs_apply(live: Option<&Object>, desired: &Object) -> bool {
    let Some(live) = live else {
        return true;
    };
    if live.annotation(ANN_APPLIED) != desired.annotation(ANN_APPLIED) {
        return true;
    }
    match (live, desired) {
        (Object::Deployment(l), Object::Deployment(d)) => {
            let replicas = |x: &Deployment| x.spec.as_ref().and_then(|s| s.replicas);
            let image = |x: &Deployment| {
                x.spec
                    .as_ref()
                    .and_then(|s| s.template.spec.as_ref())
                    .and_then(|p| p.containers.first())
                    .and_then(|c| c.image.clone())
            };
            replicas(l) != replicas(d) || image(l) != image(d)
        }
        _ => false,
    }
}

/// A dev release about to serve a new Deployment: its digest is checked against the
/// registry and against what this process imported before anything is applied.
#[derive(Debug, Clone)]
pub struct DigestCheck {
    pub release: String,
    pub release_id: String,
    pub digest: String,
}

#[derive(Debug, Default)]
pub struct AppPlan {
    pub app_id: String,
    pub applies: Vec<Object>,
    pub deletes: Vec<(Kind, String)>,
    /// Prod: the image must be in this target's registry before the Deployment is applied.
    pub require_digest: Option<String>,
    /// Dev: digests to verify before the releases' objects are applied.
    pub verify_digests: Vec<DigestCheck>,
    /// Prod Deployments removed because the app's newer serving release replaced them.
    /// They leave the app serving, so they do not count toward the removal limit.
    pub replaced: BTreeSet<String>,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub apps: Vec<AppPlan>,
    pub refused: Vec<String>,
    pub notes: Vec<String>,
    pub errors: Vec<String>,
    /// Stamped Deployments the desired list does not name. They are left as they are.
    pub unlisted: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct ConvergeReport {
    pub applied: Vec<String>,
    pub deleted: Vec<String>,
    pub refused: Vec<String>,
    pub notes: Vec<String>,
    pub errors: Vec<String>,
    pub unlisted: Vec<String>,
}

fn keep_release(keep: &mut BTreeSet<(Kind, String)>, name: &str) {
    for kind in Kind::ALL {
        keep.insert((kind, name.to_string()));
    }
    keep.insert((Kind::Ingress, auth_ingress_name(name)));
}

/// The release or app Ingress an object belongs to: its own name, or the app Ingress name
/// for the `/_adb/` Ingress that accompanies it.
fn base_name(name: &str) -> &str {
    name.strip_suffix(AUTH_INGRESS_SUFFIX).unwrap_or(name)
}

/// Both Ingresses for one host, auth first so the sign-in route exists before the app route.
fn ingress_objects(cfg: &ManifestConfig, d: &DesiredDeployment, name: &str) -> [Object; 2] {
    let (app, auth) = build_ingresses(cfg, d, name);
    [Object::Ingress(auth), Object::Ingress(app)]
}

/// Deletes every live object of the app that `in_scope` admits and that is not kept. A
/// NetworkPolicy outlives its pods: it is removed on a later pass, once no pod of that
/// release remains.
fn delete_unkept(
    snap: &Snapshot,
    app_id: &str,
    keep: &BTreeSet<(Kind, String)>,
    in_scope: impl Fn(&str) -> bool,
    plan: &mut AppPlan,
    notes: &mut Vec<String>,
) {
    for (kind, name) in snap.app_objects(app_id) {
        if keep.contains(&(kind, name.clone())) || !in_scope(&name) {
            continue;
        }
        if kind == Kind::NetworkPolicy && !snap.pods_of(&name).is_empty() {
            notes.push(format!(
                "{name}: NetworkPolicy kept until the release's pods are gone"
            ));
            continue;
        }
        plan.deletes.push((kind, name));
    }
}

fn replicas_of(dep: &Deployment) -> i32 {
    dep.spec.as_ref().and_then(|s| s.replicas).unwrap_or(1)
}

/// Revisions stamped on the app's Deployments, by Deployment name. A missing or unreadable
/// stamp is an error: the app is left alone rather than guessed at.
fn app_revisions(snap: &Snapshot, app: &str) -> Result<BTreeMap<String, u64>, String> {
    let mut revisions = BTreeMap::new();
    for (kind, name) in snap.app_objects(app) {
        let (Kind::Deployment, Some(dep)) = (kind, snap.deployment(&name)) else {
            continue;
        };
        match stamped_revision(dep)? {
            Some(revision) => {
                revisions.insert(name, revision);
            }
            None => return Err(format!("{name}: has no revision stamp")),
        }
    }
    Ok(revisions)
}

/// The request carries what is stamped on its release: release, image digest and state.
fn same_content(e: &DesiredDeployment, dep: &Deployment) -> bool {
    let wanted = match e.state {
        DesiredState::Serve => STATE_SERVE,
        DesiredState::Paused => STATE_PAUSED,
        DesiredState::Absent => return false,
    };
    // Deployments stamped before the state annotation existed fall back to their replicas.
    let stamped = annotation(dep, ANN_STATE).unwrap_or(if replicas_of(dep) > 0 {
        STATE_SERVE
    } else {
        STATE_PAUSED
    });
    let release = e.release_number.to_string();
    annotation(dep, stamps::ANN_RELEASE) == Some(release.as_str())
        && annotation(dep, stamps::ANN_RELEASE_ID) == Some(e.release_id.as_str())
        && e.image_digest.is_some()
        && annotation(dep, stamps::ANN_DIGEST) == e.image_digest.as_deref()
        && stamped == wanted
}

/// Whether `e` may change what runs. The floor is the highest revision stamped on any of
/// the app's Deployments, never the answer's own highest revision: a stale answer cannot
/// vouch for itself. A request at an already stamped revision must carry the stamped
/// content.
fn check_floor(
    target: Target,
    e: &DesiredDeployment,
    name: &str,
    revisions: &BTreeMap<String, u64>,
    snap: &Snapshot,
) -> Result<(), String> {
    let max = revisions.values().copied().max().unwrap_or(0);
    if e.revision > max {
        return Ok(());
    }
    let below = || {
        Err(format!(
            "revision {} is below stamped revision {max}",
            e.revision
        ))
    };
    // Prod serves one release per app; a request below the newest stamp is stale even if
    // it matches an older release exactly.
    if e.revision < max && target == Target::Prod {
        return below();
    }
    if revisions.get(name) == Some(&e.revision) {
        return if snap
            .deployment(name)
            .is_some_and(|dep| same_content(e, dep))
        {
            Ok(())
        } else {
            Err(format!(
                "revision {} is already stamped with other content; a change needs a new revision",
                e.revision
            ))
        };
    }
    if e.revision < max {
        return below();
    }
    match target {
        // Pausing or resuming an app gives all of its reviews the same new revision.
        Target::Dev => Ok(()),
        Target::Prod => {
            let holder = revisions
                .iter()
                .find(|(_, r)| **r == max)
                .map(|(n, _)| n.as_str())
                .unwrap_or_default();
            Err(format!(
                "revision {} is already stamped on {holder}",
                e.revision
            ))
        }
    }
}

/// A removal may not be older than the stamp of the release it removes. The API gives a
/// stopped release a new revision, but one that stopped it at the release's own revision
/// is still accepted, so a removal is never blocked by another release's higher stamp.
fn check_removal(
    e: &DesiredDeployment,
    name: &str,
    revisions: &BTreeMap<String, u64>,
) -> Result<(), String> {
    match revisions.get(name) {
        Some(stamped) if e.revision < *stamped => Err(format!(
            "removal at revision {} is below stamped revision {stamped}",
            e.revision
        )),
        _ => Ok(()),
    }
}

fn ingress_hosts(object: &Object) -> Vec<&str> {
    match object {
        Object::Ingress(ingress) => ingress
            .spec
            .iter()
            .flat_map(|s| s.rules.iter().flatten())
            .filter_map(|r| r.host.as_deref())
            .collect(),
        _ => Vec::new(),
    }
}

/// One host, one route. Two routes claiming a host, in the answer or on a live Ingress the
/// answer does not name, would let one app take the other's traffic: every listed app
/// involved is left unchanged.
fn check_hosts(
    cfg: &ManifestConfig,
    by_app: &BTreeMap<String, Vec<&DesiredDeployment>>,
    snap: &Snapshot,
    invalid: &mut BTreeSet<String>,
    errors: &mut Vec<String>,
) {
    let route_of = |e: &DesiredDeployment| match cfg.target {
        Target::Dev => release_name(&e.app_id, e.release_number),
        Target::Prod => app_ingress_name(&e.app_id),
    };
    let mut served = BTreeSet::new();
    let mut claims: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for e in by_app.values().flatten() {
        if e.state == DesiredState::Serve {
            served.insert(route_of(e));
            claims
                .entry(e.host.clone())
                .or_default()
                .insert((e.app_id.clone(), route_of(e)));
        }
    }
    for ((kind, name), object) in &snap.objects {
        let route = base_name(name);
        // A served route is re-applied with its entry's host this pass. Any other live
        // Ingress keeps its host until it is gone, which may be later in this pass.
        if *kind != Kind::Ingress || served.contains(route) {
            continue;
        }
        let app = object.label(stamps::LABEL_APP_ID).unwrap_or_default();
        for host in ingress_hosts(object) {
            if let Some(claimants) = claims.get_mut(host) {
                claimants.insert((app.to_string(), route.to_string()));
            }
        }
    }
    for (host, claimants) in claims {
        if claimants.len() < 2 {
            continue;
        }
        let names: Vec<&str> = claimants.iter().map(|(_, r)| r.as_str()).collect();
        errors.push(format!(
            "host {host} is claimed by {}; one host serves one route",
            names.join(", ")
        ));
        for (app, _) in claimants {
            if by_app.contains_key(&app) {
                invalid.insert(app);
            }
        }
    }
}

/// Plans one pass. Objects are removed only for an explicit `absent` entry, an expired dev
/// review, or (prod) a release the app's accepted newer release replaces: an app or
/// release missing from the answer is left as it is, because after a database restore or
/// an empty answer "missing" means the API forgot, not "remove". Above `max_removals`
/// running Deployments removed in one pass, the pass deletes nothing and fails.
pub fn plan(
    cfg: &ManifestConfig,
    desired: &[DesiredDeployment],
    snap: &Snapshot,
    now: DateTime<Utc>,
    max_removals: usize,
) -> Plan {
    let mut plan = Plan::default();
    let mut by_app: BTreeMap<String, Vec<&DesiredDeployment>> = BTreeMap::new();
    let mut invalid: BTreeSet<String> = BTreeSet::new();
    for d in desired {
        if let Err(e) = validate_desired(d) {
            plan.errors.push(format!("invalid desired record: {e}"));
            invalid.insert(d.app_id.clone());
            continue;
        }
        // An absent entry creates nothing, so its host cannot take any traffic.
        if d.state != DesiredState::Absent && !host_in_domain(&d.host, &cfg.apps_domain) {
            plan.errors.push(format!(
                "{}: host {} is not one label under {}",
                release_name(&d.app_id, d.release_number),
                tail(&d.host, 80),
                cfg.apps_domain
            ));
            invalid.insert(d.app_id.clone());
            continue;
        }
        by_app.entry(d.app_id.clone()).or_default().push(d);
    }
    for (app, entries) in &by_app {
        let mut seen = HashSet::new();
        if entries.iter().any(|e| !seen.insert(e.release_number)) {
            plan.errors
                .push(format!("app {app}: desired list repeats a release number"));
            invalid.insert(app.clone());
        }
    }
    check_hosts(cfg, &by_app, snap, &mut invalid, &mut plan.errors);

    let apps: BTreeSet<String> = by_app.keys().cloned().chain(snap.app_ids()).collect();
    for app in apps {
        if invalid.contains(&app) {
            plan.errors.push(format!(
                "app {}: left unchanged because its desired record is invalid",
                tail(&app, 40)
            ));
            continue;
        }
        let Some(entries) = by_app.get(&app) else {
            plan.unlisted.extend(
                snap.app_objects(&app)
                    .into_iter()
                    .filter(|(kind, _)| *kind == Kind::Deployment)
                    .map(|(_, name)| name),
            );
            continue;
        };
        let revisions = match app_revisions(snap, &app) {
            Ok(r) => r,
            Err(e) => {
                plan.errors.push(format!("app {app}: {e}; left unchanged"));
                continue;
            }
        };
        let mut app_plan = AppPlan {
            app_id: app.clone(),
            ..Default::default()
        };
        match cfg.target {
            Target::Dev => plan_dev(
                cfg,
                &app,
                entries,
                &revisions,
                snap,
                now,
                &mut app_plan,
                &mut plan,
            ),
            Target::Prod => plan_prod(
                cfg,
                &app,
                entries,
                &revisions,
                snap,
                &mut app_plan,
                &mut plan,
            ),
        }
        plan.apps.push(app_plan);
    }

    // Many running apps removed at once is more likely an API fault than intent: keep
    // everything and let a person look.
    let removals: Vec<&str> = plan
        .apps
        .iter()
        .flat_map(|a| {
            a.deletes
                .iter()
                .filter(|(kind, name)| {
                    *kind == Kind::Deployment
                        && !a.replaced.contains(name)
                        && snap.deployment(name).is_some_and(|d| replicas_of(d) >= 1)
                })
                .map(|(_, name)| name.as_str())
        })
        .collect();
    if removals.len() > max_removals {
        let first: Vec<&str> = removals.iter().take(10).copied().collect();
        plan.errors.push(format!(
            "this pass would remove {} running Deployments, above --max-removals-per-pass {max_removals}; nothing was deleted (first: {})",
            removals.len(),
            first.join(", ")
        ));
        for app_plan in &mut plan.apps {
            app_plan.deletes.clear();
        }
    }
    plan
}

#[allow(
    clippy::too_many_arguments,
    reason = "planning takes its inputs explicitly so plan() stays a pure function"
)]
fn plan_dev(
    cfg: &ManifestConfig,
    app: &str,
    entries: &[&DesiredDeployment],
    revisions: &BTreeMap<String, u64>,
    snap: &Snapshot,
    now: DateTime<Utc>,
    app_plan: &mut AppPlan,
    plan: &mut Plan,
) {
    let mut keep = BTreeSet::new();
    let mut listed = BTreeSet::new();
    for e in entries {
        let name = release_name(app, e.release_number);
        listed.insert(name.clone());
        let state = effective_state(e, now, Target::Dev);
        if state == DesiredState::Absent {
            if let Err(why) = check_removal(e, &name, revisions) {
                plan.refused.push(format!("{name}: {why}"));
                keep_release(&mut keep, &name);
            }
            continue;
        }
        if let Err(why) = check_floor(Target::Dev, e, &name, revisions, snap) {
            plan.refused.push(format!("{name}: {why}"));
            keep_release(&mut keep, &name);
            continue;
        }
        let Some(digest) = &e.image_digest else {
            // The API lists a review from the request on, and adds the build only once it
            // has succeeded: until then there is nothing to do, and nothing is wrong.
            if e.build.is_some() {
                plan.notes
                    .push(format!("{name}: waiting for its build to be imported"));
            } else {
                plan.notes
                    .push(format!("{name}: waiting for its build to succeed"));
            }
            keep_release(&mut keep, &name);
            continue;
        };
        let replicas = i32::from(state == DesiredState::Serve);
        let deployment = Object::Deployment(build_deployment(cfg, e, digest, replicas));
        if state == DesiredState::Serve
            && needs_apply(snap.get(Kind::Deployment, &name), &deployment)
        {
            app_plan.verify_digests.push(DigestCheck {
                release: name.clone(),
                release_id: e.release_id.clone(),
                digest: digest.clone(),
            });
        }
        let mut objects = vec![
            Object::NetworkPolicy(build_network_policy(cfg, e)),
            Object::Service(build_service(cfg, e)),
            deployment,
        ];
        if state == DesiredState::Serve {
            objects.extend(ingress_objects(cfg, e, &name));
        }
        for object in objects {
            let key = (object.kind(), object.name().to_string());
            if needs_apply(snap.get(key.0, &key.1), &object) {
                app_plan.applies.push(object);
            }
            keep.insert(key);
        }
    }
    // Only releases the answer names are touched.
    delete_unkept(
        snap,
        app,
        &keep,
        |name| listed.contains(base_name(name)),
        app_plan,
        &mut plan.notes,
    );
    plan.unlisted
        .extend(revisions.keys().filter(|n| !listed.contains(*n)).cloned());
}

/// The release the app Ingress routes to, from its stamp.
fn routed_release(snap: &Snapshot, app: &str) -> Option<String> {
    snap.get(Kind::Ingress, &app_ingress_name(app))
        .and_then(|i| i.annotation(stamps::ANN_RELEASE))
        .and_then(|n| n.parse::<u32>().ok())
        .map(|n| release_name(app, n))
}

fn plan_prod(
    cfg: &ManifestConfig,
    app: &str,
    entries: &[&DesiredDeployment],
    revisions: &BTreeMap<String, u64>,
    snap: &Snapshot,
    app_plan: &mut AppPlan,
    plan: &mut Plan,
) {
    let candidates: Vec<&DesiredDeployment> = entries
        .iter()
        .copied()
        .filter(|e| e.state != DesiredState::Absent)
        .collect();
    let Some(winner) = candidates
        .iter()
        .copied()
        .max_by_key(|e| (e.revision, e.release_number))
    else {
        plan_prod_removal(app, entries, revisions, snap, app_plan, plan);
        return;
    };
    for other in candidates
        .iter()
        .filter(|e| e.release_number != winner.release_number)
    {
        plan.notes.push(format!(
            "{}: superseded on prod by release {}",
            release_name(app, other.release_number),
            winner.release_number
        ));
    }

    let name = release_name(app, winner.release_number);
    if let Err(why) = check_floor(Target::Prod, winner, &name, revisions, snap) {
        plan.refused
            .push(format!("{name}: {why}; what runs is left as is"));
        return;
    }
    let Some(digest) = &winner.image_digest else {
        plan.errors
            .push(format!("{name}: no image digest; prod never builds"));
        return;
    };
    let state = winner.state;
    let deployment = Object::Deployment(build_deployment(
        cfg,
        winner,
        digest,
        i32::from(state == DesiredState::Serve),
    ));
    let deployment_changes = needs_apply(snap.get(Kind::Deployment, &name), &deployment);
    // A pause pulls no image, so it never waits on the registry.
    if deployment_changes && state == DesiredState::Serve {
        app_plan.require_digest = Some(digest.clone());
    }
    let mut keep = BTreeSet::new();
    for object in [
        Object::NetworkPolicy(build_network_policy(cfg, winner)),
        Object::Service(build_service(cfg, winner)),
        deployment,
    ] {
        keep.insert((object.kind(), name.clone()));
        if needs_apply(snap.get(object.kind(), &name), &object) {
            app_plan.applies.push(object);
        }
    }

    if state == DesiredState::Serve {
        let ingress_name = app_ingress_name(app);
        let auth_name = auth_ingress_name(&ingress_name);
        // A Deployment changed in this pass has stale status; decide on the next pass.
        let ready = !deployment_changes && snap.is_ready(&name);
        let previous =
            routed_release(snap, app).filter(|r| *r != name && snap.deployment(r).is_some());
        keep.insert((Kind::Ingress, ingress_name.clone()));
        keep.insert((Kind::Ingress, auth_name));
        match previous {
            Some(previous) if !ready => {
                for kind in [Kind::Deployment, Kind::Service, Kind::NetworkPolicy] {
                    keep.insert((kind, previous.clone()));
                }
                plan.notes
                    .push(format!("{name}: not ready yet; {previous} keeps serving"));
            }
            // Both Ingresses move together: they carry the same release stamp.
            _ => {
                for ingress in ingress_objects(cfg, winner, &ingress_name) {
                    if needs_apply(snap.get(Kind::Ingress, ingress.name()), &ingress) {
                        app_plan.applies.push(ingress);
                    }
                }
            }
        }
    }
    // Every other release of the app is older than the accepted winner (the floor check
    // proved it) and goes once routing no longer needs it.
    delete_unkept(snap, app, &keep, |_| true, app_plan, &mut plan.notes);
    if state == DesiredState::Serve {
        app_plan.replaced = app_plan
            .deletes
            .iter()
            .filter(|(kind, n)| *kind == Kind::Deployment && *n != name)
            .map(|(_, n)| n.clone())
            .collect();
    }
}

/// Prod with only `absent` entries: remove the releases they name, each at or above its own
/// stamp. Routing goes with the release it points at, or once no release is left.
fn plan_prod_removal(
    app: &str,
    entries: &[&DesiredDeployment],
    revisions: &BTreeMap<String, u64>,
    snap: &Snapshot,
    app_plan: &mut AppPlan,
    plan: &mut Plan,
) {
    let mut named = BTreeSet::new();
    let mut removing = BTreeSet::new();
    for e in entries {
        let name = release_name(app, e.release_number);
        named.insert(name.clone());
        match check_removal(e, &name, revisions) {
            Ok(()) => {
                removing.insert(name);
            }
            Err(why) => plan.refused.push(format!("{name}: {why}")),
        }
    }
    let ingress = app_ingress_name(app);
    let drop_routing = revisions.keys().all(|n| removing.contains(n))
        || routed_release(snap, app).is_some_and(|r| removing.contains(&r));
    let keep: BTreeSet<(Kind, String)> = snap
        .app_objects(app)
        .into_iter()
        .filter(|(_, name)| {
            let base = base_name(name);
            if base == ingress {
                !drop_routing
            } else {
                !removing.contains(base)
            }
        })
        .collect();
    delete_unkept(snap, app, &keep, |_| true, app_plan, &mut plan.notes);
    plan.unlisted
        .extend(revisions.keys().filter(|n| !named.contains(*n)).cloned());
}

/// Policy before pods, routing last with the sign-in route ahead of the app route; on
/// removal, routing first (app route, then sign-in, by name) and policy last.
fn apply_rank(object: &Object) -> u8 {
    match object.kind() {
        Kind::NetworkPolicy => 0,
        Kind::Service => 1,
        Kind::Deployment => 2,
        Kind::Ingress if object.name().ends_with(AUTH_INGRESS_SUFFIX) => 3,
        Kind::Ingress => 4,
    }
}

fn delete_rank(kind: Kind) -> u8 {
    match kind {
        Kind::Ingress => 0,
        Kind::Deployment => 1,
        Kind::Service => 2,
        Kind::NetworkPolicy => 3,
    }
}

// ---------------------------------------------------------------------------
// Observe
// ---------------------------------------------------------------------------

fn bounded(message: String) -> String {
    tail(&message, MAX_MESSAGE_CHARS)
}

/// Why a release is failing, from Deployment conditions and pod waiting reasons only.
/// Pod logs and waiting messages are never read.
fn failure_reason(dep: &Deployment, pods: &[&Pod]) -> Option<String> {
    let deadline = dep
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|c| {
            c.iter().any(|c| {
                c.type_ == "Progressing"
                    && c.status == "False"
                    && c.reason.as_deref() == Some("ProgressDeadlineExceeded")
            })
        });
    if deadline {
        return Some("rollout exceeded its progress deadline".into());
    }
    for pod in pods {
        let statuses = pod.status.as_ref().into_iter().flat_map(|s| {
            s.init_container_statuses
                .iter()
                .flatten()
                .chain(s.container_statuses.iter().flatten())
        });
        for status in statuses {
            if let Some(reason) = status
                .state
                .as_ref()
                .and_then(|s| s.waiting.as_ref())
                .and_then(|w| w.reason.as_deref())
            {
                if FAILING_WAIT_REASONS.contains(&reason) {
                    return Some(bounded(format!("container {}: {reason}", status.name)));
                }
            }
        }
    }
    None
}

pub fn classify(snap: &Snapshot, name: &str) -> (ObservedState, Option<String>) {
    let Some(dep) = snap.deployment(name) else {
        return (ObservedState::Unknown, None);
    };
    let replicas = dep.spec.as_ref().and_then(|s| s.replicas).unwrap_or(1);
    if replicas == 0 {
        return (ObservedState::Stopped, None);
    }
    let pods = snap.pods_of(name);
    let status = dep.status.clone().unwrap_or_default();
    let all_up = status.available_replicas.unwrap_or(0) >= replicas
        && status.updated_replicas.unwrap_or(0) >= replicas;
    if let Some(reason) = failure_reason(dep, &[]) {
        return (ObservedState::Failed, Some(reason));
    }
    if all_up && snap.is_ready(name) {
        return (ObservedState::Serving, None);
    }
    if let Some(reason) = failure_reason(dep, &pods) {
        return (ObservedState::Failed, Some(reason));
    }
    (ObservedState::Progressing, None)
}

/// Builds the report from stamps alone, so a freshly restored database can use it.
pub fn observe(snap: &Snapshot) -> ObservedReport {
    let mut deployments = Vec::new();
    for ((kind, name), object) in &snap.objects {
        let (Kind::Deployment, Object::Deployment(dep)) = (kind, object) else {
            continue;
        };
        let field = |key: &str| annotation(dep, key).map(str::to_string);
        let parsed = (|| {
            Some(ObservedDeployment {
                app_id: object.label(stamps::LABEL_APP_ID)?.to_string(),
                release_number: field(stamps::ANN_RELEASE)?.parse().ok()?,
                release_id: field(stamps::ANN_RELEASE_ID)?,
                source_commit: field(stamps::ANN_SOURCE)?,
                revision: field(stamps::ANN_REVISION)?.parse().ok()?,
                state: ObservedState::Unknown,
                image_digest: field(stamps::ANN_DIGEST),
                message: None,
            })
        })();
        let Some(mut observed) = parsed else {
            tracing::warn!(deployment = %name, "managed Deployment has incomplete stamps; not reported");
            continue;
        };
        let (state, message) = classify(snap, name);
        observed.state = state;
        observed.message = message;
        deployments.push(observed);
    }
    ObservedReport { deployments }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

pub struct Converger {
    pub cfg: ManifestConfig,
    pub cluster: Arc<dyn Cluster>,
    pub registry: Arc<dyn Registry>,
    known_digests: Mutex<HashSet<(String, String)>>,
    /// Release ID to the digest this process pushed for it. Kept for the process lifetime:
    /// it is what the API's digest for that release is checked against.
    imported: Mutex<HashMap<String, String>>,
    max_removals: usize,
}

impl Converger {
    pub fn new(
        cfg: ManifestConfig,
        cluster: Arc<dyn Cluster>,
        registry: Arc<dyn Registry>,
    ) -> Self {
        Self {
            cfg,
            cluster,
            registry,
            known_digests: Mutex::new(HashSet::new()),
            imported: Mutex::new(HashMap::new()),
            max_removals: DEFAULT_MAX_REMOVALS_PER_PASS,
        }
    }

    pub fn with_max_removals(mut self, max_removals: usize) -> Self {
        self.max_removals = max_removals;
        self
    }

    fn known(&self, key: &(String, String)) -> bool {
        self.known_digests
            .lock()
            .map(|k| k.contains(key))
            .unwrap_or(false)
    }

    fn remember(&self, key: (String, String)) {
        if let Ok(mut k) = self.known_digests.lock() {
            k.insert(key);
        }
    }

    /// Records the digest this process pushed for a release.
    pub fn record_import(&self, release_id: &str, digest: &str) {
        if let Ok(mut imported) = self.imported.lock() {
            imported.insert(release_id.to_string(), digest.to_string());
        }
    }

    fn imported_digest(&self, release_id: &str) -> Option<String> {
        self.imported
            .lock()
            .ok()
            .and_then(|i| i.get(release_id).cloned())
    }

    /// Dev: the desired digest must be the one this process imported for the release (or,
    /// for an import by an earlier process, the desired record's), and the registry must
    /// hold exactly that digest.
    async fn verify_dev_digest(&self, app_id: &str, check: &DigestCheck) -> Result<()> {
        if let Some(imported) = self.imported_digest(&check.release_id) {
            if imported != check.digest {
                bail!(
                    "desired digest {} is not {imported}, which this deployer imported for the release",
                    check.digest
                );
            }
        }
        let key = (app_id.to_string(), check.digest.clone());
        if self.known(&key) {
            return Ok(());
        }
        if !self.registry.has_digest(app_id, &check.digest).await? {
            bail!("image {} is not in the registry", check.digest);
        }
        self.remember(key);
        Ok(())
    }

    /// Prod: copy the image by digest from the source registry unless already present,
    /// then confirm the digest resolves. Never rebuilds and never retags by name.
    async fn ensure_digest(&self, app_id: &str, digest: &str) -> Result<()> {
        let key = (app_id.to_string(), digest.to_string());
        if self.known(&key) {
            return Ok(());
        }
        if !self.registry.has_digest(app_id, digest).await? {
            tracing::info!(
                app_id,
                digest,
                "copying image by digest into the target registry"
            );
            self.registry.copy_by_digest(app_id, digest).await?;
            if !self.registry.has_digest(app_id, digest).await? {
                bail!("digest is still missing after the copy");
            }
        }
        self.remember(key);
        Ok(())
    }

    pub async fn converge(
        &self,
        desired: &[DesiredDeployment],
        now: DateTime<Utc>,
    ) -> ConvergeReport {
        let snap = match Snapshot::read(self.cluster.as_ref(), self.cfg.target).await {
            Ok(s) => s,
            Err(e) => {
                return ConvergeReport {
                    errors: vec![format!("read cluster state: {e:#}")],
                    ..Default::default()
                }
            }
        };
        let plan = plan(&self.cfg, desired, &snap, now, self.max_removals);
        if !plan.unlisted.is_empty() {
            let first: Vec<&str> = plan.unlisted.iter().take(20).map(String::as_str).collect();
            tracing::warn!(
                count = plan.unlisted.len(),
                deployments = %first.join(", "),
                "stamped Deployments are missing from the desired list; left as they are"
            );
        }
        self.execute(plan, &snap).await
    }

    pub async fn execute(&self, plan: Plan, snap: &Snapshot) -> ConvergeReport {
        let mut report = ConvergeReport {
            refused: plan.refused,
            notes: plan.notes,
            errors: plan.errors,
            unlisted: plan.unlisted,
            ..Default::default()
        };
        for app_plan in plan.apps {
            let AppPlan {
                app_id,
                mut applies,
                mut deletes,
                require_digest,
                verify_digests,
                replaced: _,
            } = app_plan;
            if applies.is_empty() && deletes.is_empty() {
                continue;
            }
            let mut unverified = BTreeSet::new();
            for check in &verify_digests {
                if let Err(e) = self.verify_dev_digest(&app_id, check).await {
                    report
                        .errors
                        .push(format!("{}: {e:#}; not applied", check.release));
                    unverified.insert(check.release.as_str());
                }
            }
            applies.retain(|o| !unverified.contains(base_name(o.name())));
            if let Some(digest) = &require_digest {
                if let Err(e) = self.ensure_digest(&app_id, digest).await {
                    report.errors.push(format!(
                        "app {app_id}: image {digest} is not available in the target registry: {e:#}"
                    ));
                    continue;
                }
            }
            let mut blocked = None;
            for object in &applies {
                if snap.get(object.kind(), object.name()).is_some() {
                    continue;
                }
                match self.cluster.get(object.kind(), object.name()).await {
                    Ok(Some(_)) => {
                        blocked = Some(format!(
                            "{} {} exists without this target's managed labels; refusing to take it over",
                            object.kind(),
                            object.name()
                        ));
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        blocked = Some(format!("check {} {}: {e:#}", object.kind(), object.name()));
                        break;
                    }
                }
            }
            if let Some(reason) = blocked {
                report.errors.push(format!("app {app_id}: {reason}"));
                continue;
            }

            applies.sort_by_key(apply_rank);
            let mut applied_all = true;
            for object in &applies {
                match self.cluster.apply(object).await {
                    Ok(()) => {
                        tracing::info!(kind = %object.kind(), name = object.name(), "applied");
                        report
                            .applied
                            .push(format!("{} {}", object.kind(), object.name()));
                    }
                    Err(e) => {
                        report.errors.push(format!("app {app_id}: {e:#}"));
                        applied_all = false;
                        break;
                    }
                }
            }
            // Removing anything after a failed apply could take down the serving release.
            if !applied_all {
                continue;
            }
            deletes.sort_by(|a, b| (delete_rank(a.0), &a.1).cmp(&(delete_rank(b.0), &b.1)));
            for (kind, name) in deletes {
                match self.cluster.delete(kind, &name).await {
                    Ok(()) => {
                        tracing::info!(kind = %kind, name, "deleted");
                        report.deleted.push(format!("{kind} {name}"));
                    }
                    Err(e) => report.errors.push(format!("app {app_id}: {e:#}")),
                }
            }
        }
        report
    }

    pub async fn observe(&self) -> Result<ObservedReport> {
        let snap = Snapshot::read(self.cluster.as_ref(), self.cfg.target).await?;
        Ok(observe(&snap))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifests::tests::{config, desired, digest};
    use crate::memory::{MemoryCluster, MemoryRegistry};
    use k8s_openapi::api::apps::v1::DeploymentSpec;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    struct Harness {
        cluster: Arc<MemoryCluster>,
        registry: Arc<MemoryRegistry>,
        converger: Converger,
    }

    fn harness(target: Target) -> Harness {
        harness_with_limit(target, DEFAULT_MAX_REMOVALS_PER_PASS)
    }

    fn harness_with_limit(target: Target, max_removals: usize) -> Harness {
        let cluster = Arc::new(MemoryCluster::new());
        let registry = Arc::new(MemoryRegistry::new());
        let converger = Converger::new(config(target), cluster.clone(), registry.clone())
            .with_max_removals(max_removals);
        Harness {
            cluster,
            registry,
            converger,
        }
    }

    impl Harness {
        /// The dev registry holds the image every `desired()` record names.
        fn with_images(self, apps: &[&str]) -> Self {
            for app in apps {
                self.registry.add_image(app, &digest('a'));
            }
            self
        }

        async fn pass(&self, desired: &[DesiredDeployment]) -> ConvergeReport {
            let report = self.converger.converge(desired, Utc::now()).await;
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            report
        }

        async fn observed(&self, name: &str) -> ObservedDeployment {
            let report = self.converger.observe().await.unwrap();
            report
                .deployments
                .into_iter()
                .find(|d| release_name(&d.app_id, d.release_number) == name)
                .unwrap_or_else(|| panic!("{name} not observed"))
        }

        fn ingress_release(&self, ingress: &str) -> Option<String> {
            self.cluster
                .object(Kind::Ingress, ingress)
                .and_then(|i| i.annotation(stamps::ANN_RELEASE).map(str::to_string))
        }

        /// The app Ingress and its `/_adb/` Ingress both stamp `release`.
        fn routes_to(&self, ingress: &str, release: &str) {
            assert_eq!(
                self.ingress_release(ingress).as_deref(),
                Some(release),
                "{ingress}"
            );
            let auth = auth_ingress_name(ingress);
            assert_eq!(
                self.ingress_release(&auth).as_deref(),
                Some(release),
                "{auth}"
            );
        }
    }

    fn with_digest(mut d: DesiredDeployment, fill: char) -> DesiredDeployment {
        d.image_digest = Some(digest(fill));
        d
    }

    fn prod_desired(app: &str, release: u32, revision: u64, fill: char) -> DesiredDeployment {
        let mut d = with_digest(desired(app, release, revision), fill);
        d.host = format!("{app}.apps.example.com");
        d
    }

    #[tokio::test]
    async fn fresh_apply_then_idempotent_pass() {
        let h = harness(Target::Dev).with_images(&["abc"]);
        let d = desired("abc", 1, 1);
        let report = h.pass(std::slice::from_ref(&d)).await;
        assert_eq!(
            report.applied,
            vec![
                "NetworkPolicy app-abc-r1",
                "Service app-abc-r1",
                "Deployment app-abc-r1",
                "Ingress app-abc-r1-adb",
                "Ingress app-abc-r1",
            ]
        );
        assert!(h.cluster.deployment("app-abc-r1").is_some());
        h.routes_to("app-abc-r1", "1");

        h.cluster.clear_writes();
        let again = h.pass(std::slice::from_ref(&d)).await;
        assert!(again.applied.is_empty() && again.deleted.is_empty());
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());

        // Drift in replicas is corrected even though the applied hash matches.
        let mut live = h.cluster.deployment("app-abc-r1").unwrap();
        live.spec.as_mut().unwrap().replicas = Some(0);
        h.cluster.insert(Object::Deployment(live));
        let fixed = h.pass(std::slice::from_ref(&d)).await;
        assert_eq!(fixed.applied, vec!["Deployment app-abc-r1"]);
    }

    #[tokio::test]
    async fn a_lower_revision_is_refused_and_the_higher_one_stays() {
        let h = harness(Target::Prod);
        let r2 = prod_desired("abc", 2, 6, 'b');
        h.registry.add_image("abc", &digest('b'));
        h.pass(std::slice::from_ref(&r2)).await;
        h.cluster.mark_ready("app-abc-r2");
        h.cluster.clear_writes();

        let stale = prod_desired("abc", 1, 5, 'a');
        let report = h.pass(&[stale]).await;
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        assert!(h.cluster.deployment("app-abc-r1").is_none());
        h.routes_to("app-abc", "2");
        let observed = h.observed("app-abc-r2").await;
        assert_eq!(observed.revision, 6);
        assert_eq!(observed.state, ObservedState::Serving);

        // Same release at a lower revision than its own stamp is refused too.
        let mut same = r2.clone();
        same.revision = 4;
        let report = h.pass(&[same]).await;
        assert_eq!(report.refused.len(), 1);
        assert!(h.cluster.writes().is_empty());
    }

    #[tokio::test]
    async fn a_stamped_revision_must_carry_the_stamped_content() {
        let h = harness(Target::Prod);
        h.registry.add_image("abc", &digest('a'));
        h.registry.add_image("abc", &digest('b'));
        let r1 = prod_desired("abc", 1, 3, 'a');
        h.pass(std::slice::from_ref(&r1)).await;
        h.cluster.mark_ready("app-abc-r1");
        h.cluster.clear_writes();
        // The same request again changes nothing and is not refused.
        let report = h.pass(std::slice::from_ref(&r1)).await;
        assert!(report.refused.is_empty(), "{report:?}");

        let other_digest = prod_desired("abc", 1, 3, 'b');
        let mut paused = r1.clone();
        paused.state = DesiredState::Paused;
        let other_release = prod_desired("abc", 2, 3, 'b');
        for stale in [other_digest, paused, other_release] {
            let report = h.pass(std::slice::from_ref(&stale)).await;
            assert_eq!(report.refused.len(), 1, "{stale:?}: {report:?}");
            assert!(
                report.refused[0].contains("revision 3"),
                "{}",
                report.refused[0]
            );
            assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        }
        let dep = h.cluster.deployment("app-abc-r1").unwrap();
        assert_eq!(dep.spec.unwrap().replicas, Some(1));
        h.routes_to("app-abc", "1");
    }

    #[tokio::test]
    async fn each_entry_is_held_to_the_apps_stamped_revision() {
        // Dev: release 2 is stamped at revision 5. An answer that also names release 1 at
        // revision 3, which no longer runs, must not bring it back.
        let h = harness(Target::Dev).with_images(&["abc"]);
        h.pass(&[desired("abc", 2, 5)]).await;
        h.cluster.clear_writes();
        let report = h.pass(&[desired("abc", 1, 3), desired("abc", 2, 5)]).await;
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert!(report.refused[0].starts_with("app-abc-r1"));
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        assert!(h.cluster.deployment("app-abc-r1").is_none());

        // Prod: a stale answer that names the previous release exactly as it was stamped
        // still cannot roll the app back.
        let h = harness(Target::Prod);
        h.registry.add_image("abc", &digest('a'));
        h.registry.add_image("abc", &digest('b'));
        let r1 = prod_desired("abc", 1, 1, 'a');
        h.pass(std::slice::from_ref(&r1)).await;
        h.cluster.mark_ready("app-abc-r1");
        h.pass(&[prod_desired("abc", 2, 2, 'b')]).await;
        h.cluster.clear_writes();
        let report = h.pass(&[r1]).await;
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        assert!(h.cluster.deployment("app-abc-r2").is_some());
    }

    #[tokio::test]
    async fn prod_switch_keeps_the_old_release_until_the_new_one_is_ready() {
        let h = harness(Target::Prod);
        h.registry.add_source_image("abc", &digest('a'));
        h.registry.add_source_image("abc", &digest('b'));
        let r1 = prod_desired("abc", 1, 1, 'a');
        h.pass(std::slice::from_ref(&r1)).await;
        assert_eq!(h.registry.copies(), vec![format!("abc@{}", digest('a'))]);
        h.cluster.mark_ready("app-abc-r1");
        h.routes_to("app-abc", "1");

        let r2 = prod_desired("abc", 2, 2, 'b');
        let report = h.pass(std::slice::from_ref(&r2)).await;
        assert!(report.deleted.is_empty(), "{report:?}");
        assert!(h.cluster.deployment("app-abc-r1").is_some());
        assert!(h.cluster.deployment("app-abc-r2").is_some());
        h.routes_to("app-abc", "1");
        assert_eq!(h.registry.copies().len(), 2);

        // Still not ready: nothing changes.
        h.cluster.clear_writes();
        h.pass(std::slice::from_ref(&r2)).await;
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());

        h.cluster.mark_ready("app-abc-r2");
        let report = h.pass(std::slice::from_ref(&r2)).await;
        assert_eq!(
            report.applied,
            vec!["Ingress app-abc-adb", "Ingress app-abc"]
        );
        h.routes_to("app-abc", "2");
        assert!(h.cluster.deployment("app-abc-r1").is_none());
        assert!(h.cluster.object(Kind::Service, "app-abc-r1").is_none());
        // The old policy goes once no pod of the old release is left.
        h.pass(std::slice::from_ref(&r2)).await;
        assert!(h
            .cluster
            .object(Kind::NetworkPolicy, "app-abc-r1")
            .is_none());
        assert!(h
            .cluster
            .object(Kind::NetworkPolicy, "app-abc-r2")
            .is_some());
        // Prod routes the app host through one pair of Ingresses named after the app.
        assert_eq!(
            h.cluster.names(Kind::Ingress),
            vec!["app-abc", "app-abc-adb"]
        );
    }

    #[tokio::test]
    async fn a_rollout_that_never_becomes_ready_leaves_the_old_release_serving() {
        let h = harness(Target::Prod);
        h.registry.add_image("abc", &digest('a'));
        h.registry.add_image("abc", &digest('b'));
        h.pass(&[prod_desired("abc", 1, 1, 'a')]).await;
        h.cluster.mark_ready("app-abc-r1");

        let r2 = prod_desired("abc", 2, 2, 'b');
        h.pass(std::slice::from_ref(&r2)).await;
        h.cluster.mark_waiting("app-abc-r2", "ImagePullBackOff");
        for _ in 0..3 {
            let report = h.pass(std::slice::from_ref(&r2)).await;
            assert!(report.deleted.is_empty());
        }
        h.routes_to("app-abc", "1");
        assert_eq!(h.observed("app-abc-r1").await.state, ObservedState::Serving);
        let failed = h.observed("app-abc-r2").await;
        assert_eq!(failed.state, ObservedState::Failed);
        let message = failed.message.unwrap();
        assert!(message.contains("ImagePullBackOff"), "{message}");
        assert!(
            !message.contains("details"),
            "waiting messages are not reported"
        );

        h.cluster.mark_deadline_exceeded("app-abc-r2");
        let failed = h.observed("app-abc-r2").await;
        assert!(failed.message.unwrap().contains("progress deadline"));
        assert!(h.cluster.deployment("app-abc-r1").is_some());
    }

    #[tokio::test]
    async fn prod_copy_failure_applies_nothing() {
        let h = harness(Target::Prod);
        h.registry.set_fail_copies(true);
        let report = h
            .converger
            .converge(&[prod_desired("abc", 1, 1, 'a')], Utc::now())
            .await;
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(h.cluster.writes().is_empty());
    }

    #[tokio::test]
    async fn paused_scales_to_zero_and_removes_routing() {
        for target in [Target::Dev, Target::Prod] {
            let h = harness(target);
            h.registry.add_image("abc", &digest('a'));
            let mut d = prod_desired("abc", 1, 1, 'a');
            h.pass(std::slice::from_ref(&d)).await;
            h.cluster.mark_ready("app-abc-r1");
            let routes = match target {
                Target::Dev => vec!["app-abc-r1", "app-abc-r1-adb"],
                Target::Prod => vec!["app-abc", "app-abc-adb"],
            };
            assert_eq!(h.cluster.names(Kind::Ingress), routes);

            d.state = DesiredState::Paused;
            d.revision = 2;
            h.pass(std::slice::from_ref(&d)).await;
            let dep = h.cluster.deployment("app-abc-r1").unwrap();
            assert_eq!(dep.spec.unwrap().replicas, Some(0), "{target:?}");
            assert!(h.cluster.names(Kind::Ingress).is_empty(), "{target:?}");
            assert!(h.cluster.object(Kind::Service, "app-abc-r1").is_some());
            assert!(h
                .cluster
                .object(Kind::NetworkPolicy, "app-abc-r1")
                .is_some());
            assert_eq!(h.observed("app-abc-r1").await.state, ObservedState::Stopped);
        }
    }

    #[tokio::test]
    async fn a_prod_pause_never_waits_on_the_registry() {
        let h = harness(Target::Prod);
        h.registry.set_fail_copies(true);
        let mut d = prod_desired("abc", 1, 1, 'a');
        d.state = DesiredState::Paused;
        h.pass(&[d]).await;
        let dep = h.cluster.deployment("app-abc-r1").unwrap();
        assert_eq!(dep.spec.unwrap().replicas, Some(0));
        assert!(h.registry.copies().is_empty());
        assert!(h.cluster.names(Kind::Ingress).is_empty());
    }

    #[tokio::test]
    async fn absent_and_expired_reviews_are_removed() {
        let h = harness(Target::Dev).with_images(&["abc"]);
        let r1 = desired("abc", 1, 1);
        let r2 = desired("abc", 2, 2);
        let r3 = desired("abc", 3, 3);
        h.pass(&[r1.clone(), r2.clone(), r3.clone()]).await;
        h.cluster.mark_ready("app-abc-r1");
        h.cluster.mark_ready("app-abc-r2");
        assert_eq!(h.cluster.names(Kind::Deployment).len(), 3);

        let mut absent = r1.clone();
        absent.state = DesiredState::Absent;
        absent.revision = 4;
        let mut expired = r2.clone();
        expired.expires_at = Some(Utc::now() - chrono::Duration::minutes(1));
        h.pass(&[absent.clone(), expired.clone(), r3.clone()]).await;
        h.pass(&[absent, expired, r3]).await;
        assert_eq!(h.cluster.names(Kind::Deployment), vec!["app-abc-r3"]);
        for kind in [Kind::Deployment, Kind::Service, Kind::NetworkPolicy] {
            assert_eq!(h.cluster.names(kind), vec!["app-abc-r3"], "{kind}");
        }
        assert_eq!(
            h.cluster.names(Kind::Ingress),
            vec!["app-abc-r3", "app-abc-r3-adb"]
        );
    }

    #[tokio::test]
    async fn expiry_is_not_processed_below_the_releases_stamp() {
        let h = harness(Target::Dev).with_images(&["abc"]);
        h.pass(&[desired("abc", 1, 5), desired("abc", 2, 6)]).await;
        h.cluster.clear_writes();
        // A stale record of release 1 (revision 3, stamped 5) that has expired.
        let mut stale = desired("abc", 1, 3);
        stale.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        let report = h.pass(&[stale, desired("abc", 2, 6)]).await;
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        assert!(h.cluster.deployment("app-abc-r1").is_some());

        // At its own revision the review expires, although release 2 is stamped higher:
        // a removal is held to the stamp of the release it removes, not the app's highest.
        let mut current = desired("abc", 1, 5);
        current.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        let report = h.pass(&[current, desired("abc", 2, 6)]).await;
        assert!(report.refused.is_empty(), "{report:?}");
        assert!(h.cluster.deployment("app-abc-r1").is_none());
        assert!(h.cluster.object(Kind::Ingress, "app-abc-r1-adb").is_none());
        assert!(h.cluster.deployment("app-abc-r2").is_some());
        assert!(h.cluster.object(Kind::Ingress, "app-abc-r2-adb").is_some());
    }

    #[tokio::test]
    async fn prod_absent_removes_the_release_and_its_routing() {
        let h = harness(Target::Prod);
        h.registry.add_image("abc", &digest('a'));
        h.pass(&[prod_desired("abc", 1, 4, 'a')]).await;
        h.cluster.mark_ready("app-abc-r1");
        // Below the release's own stamp the removal is stale.
        let mut stale = prod_desired("abc", 1, 3, 'a');
        stale.state = DesiredState::Absent;
        let report = h.pass(&[stale]).await;
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert!(h.cluster.deployment("app-abc-r1").is_some());
        // At its own revision (the API stops a release without raising it) it goes.
        let mut gone = prod_desired("abc", 1, 4, 'a');
        gone.state = DesiredState::Absent;
        h.pass(std::slice::from_ref(&gone)).await;
        h.pass(std::slice::from_ref(&gone)).await;
        for kind in Kind::ALL {
            assert!(h.cluster.names(kind).is_empty(), "{kind}");
        }
    }

    #[tokio::test]
    async fn prod_ignores_expires_at() {
        let h = harness(Target::Prod);
        h.registry.add_image("abc", &digest('a'));
        let mut d = prod_desired("abc", 1, 1, 'a');
        d.expires_at = Some(Utc::now() - chrono::Duration::hours(1));
        h.pass(std::slice::from_ref(&d)).await;
        h.cluster.mark_ready("app-abc-r1");
        let report = h.pass(std::slice::from_ref(&d)).await;
        assert!(report.deleted.is_empty(), "{report:?}");
        assert!(h.cluster.deployment("app-abc-r1").is_some());
        h.routes_to("app-abc", "1");
    }

    #[tokio::test]
    async fn dev_serves_several_reviews_and_leaves_unlisted_releases_running() {
        let h = harness(Target::Dev).with_images(&["abc", "xyz"]);
        h.pass(&[
            desired("abc", 1, 1),
            desired("abc", 2, 2),
            desired("xyz", 1, 1),
        ])
        .await;
        assert_eq!(h.cluster.names(Kind::Ingress).len(), 6);
        // The older review keeps serving alongside the newer one.
        h.cluster.clear_writes();
        h.pass(&[
            desired("abc", 1, 1),
            desired("abc", 2, 2),
            desired("xyz", 1, 1),
        ])
        .await;
        assert!(h.cluster.writes().is_empty());
        // An app or release missing from the answer is reported and left running.
        let report = h.pass(&[desired("abc", 2, 2)]).await;
        assert_eq!(report.unlisted, vec!["app-abc-r1", "app-xyz-r1"]);
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        assert_eq!(h.converger.observe().await.unwrap().deployments.len(), 3);
        // An explicit absent entry removes it.
        let mut gone = desired("xyz", 1, 2);
        gone.state = DesiredState::Absent;
        let report = h.pass(&[desired("abc", 2, 2), gone]).await;
        assert_eq!(report.unlisted, vec!["app-abc-r1"]);
        assert!(h.cluster.deployment("app-xyz-r1").is_none());
        assert!(h.cluster.object(Kind::Ingress, "app-xyz-r1").is_none());
        assert!(h.cluster.object(Kind::Ingress, "app-xyz-r1-adb").is_none());
        assert!(h.cluster.deployment("app-abc-r1").is_some());
    }

    #[tokio::test]
    async fn an_empty_or_partial_answer_removes_nothing() {
        for target in [Target::Dev, Target::Prod] {
            let h = harness(target);
            for app in ["aa", "bb"] {
                h.registry.add_image(app, &digest('a'));
                h.registry.add_image(app, &digest('a'));
            }
            let all = [prod_desired("aa", 1, 1, 'a'), prod_desired("bb", 1, 1, 'a')];
            h.pass(&all).await;
            h.cluster.mark_ready("app-aa-r1");
            h.cluster.clear_writes();

            for answer in [&[][..], &all[..1]] {
                let report = h.pass(answer).await;
                assert!(report.deleted.is_empty(), "{target:?}: {report:?}");
                assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
                assert!(!report.unlisted.is_empty());
                assert_eq!(h.converger.observe().await.unwrap().deployments.len(), 2);
            }
        }
    }

    #[tokio::test]
    async fn dev_applies_only_a_digest_the_registry_holds() {
        let h = harness(Target::Dev);
        let d = desired("abc", 1, 1);
        let report = h
            .converger
            .converge(std::slice::from_ref(&d), Utc::now())
            .await;
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(report.errors[0].contains("not in the registry"));
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        h.registry.add_image("abc", &digest('a'));
        h.pass(&[d]).await;
        assert!(h.cluster.deployment("app-abc-r1").is_some());
    }

    #[tokio::test]
    async fn dev_refuses_a_digest_other_than_the_one_it_imported() {
        let h = harness(Target::Dev).with_images(&["abc"]);
        h.registry.add_image("abc", &digest('b'));
        let d = desired("abc", 1, 1);
        // This process pushed `b` for the release; the answer names `a`.
        h.converger.record_import(&d.release_id, &digest('b'));
        let report = h
            .converger
            .converge(std::slice::from_ref(&d), Utc::now())
            .await;
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(
            report.errors[0].contains("imported"),
            "{}",
            report.errors[0]
        );
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        // Another release of the same app is unaffected.
        let other = desired("abc", 2, 2);
        let report = h.converger.converge(&[d.clone(), other], Utc::now()).await;
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(h.cluster.deployment("app-abc-r2").is_some());
        assert!(h.cluster.deployment("app-abc-r1").is_none());
        // With the digest it imported, the release is applied (at a revision above the
        // one release 2 now holds).
        h.converger.record_import(&d.release_id, &digest('a'));
        h.pass(&[desired("abc", 1, 3), desired("abc", 2, 2)]).await;
        assert!(h.cluster.deployment("app-abc-r1").is_some());
    }

    #[tokio::test]
    async fn hosts_must_be_one_label_under_the_apps_domain_and_unclaimed() {
        let h = harness(Target::Dev).with_images(&["abc", "xyz", "old"]);
        for host in [
            "abc.example.com",
            "x.abc.apps.example.com",
            "apps.example.com",
        ] {
            let mut d = desired("abc", 1, 1);
            d.host = host.into();
            let report = h.converger.converge(&[d], Utc::now()).await;
            assert!(
                report
                    .errors
                    .iter()
                    .any(|e| e.contains("not one label under")),
                "{host}: {report:?}"
            );
            assert!(h.cluster.writes().is_empty());
        }
        // Two apps claiming one host: neither is applied.
        let mut thief = desired("xyz", 1, 1);
        thief.host = desired("abc", 1, 1).host;
        let report = h
            .converger
            .converge(&[desired("abc", 1, 1), thief.clone()], Utc::now())
            .await;
        assert!(
            report.errors.iter().any(|e| e.contains("claimed by")),
            "{report:?}"
        );
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());

        // An unlisted app still holds its host on a live Ingress: nobody else gets it.
        let mut old = desired("old", 1, 1);
        old.host = "shared.apps.example.com".into();
        h.pass(&[old]).await;
        h.cluster.clear_writes();
        let mut claimant = desired("abc", 1, 1);
        claimant.host = "shared.apps.example.com".into();
        let report = h.converger.converge(&[claimant], Utc::now()).await;
        assert!(
            report.errors.iter().any(|e| e.contains("claimed by")),
            "{report:?}"
        );
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
    }

    #[tokio::test]
    async fn pending_import_keeps_existing_objects_and_applies_nothing() {
        let h = harness(Target::Dev);
        let mut d = desired("abc", 1, 1);
        d.image_digest = None;
        d.build = Some(crate::artifacts::tests::build_ref(&d.release_id));
        let report = h.pass(&[d]).await;
        assert_eq!(report.notes.len(), 1);
        assert!(h.cluster.writes().is_empty());
    }

    #[tokio::test]
    async fn a_review_whose_build_is_still_running_is_not_a_failure() {
        let h = harness(Target::Dev);
        let mut d = desired("abc", 1, 1);
        d.image_digest = None;
        d.build = None;
        let report = h.pass(&[d]).await;
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(report
            .notes
            .iter()
            .any(|n| n.contains("waiting for its build")));
        assert!(h.cluster.writes().is_empty());
    }

    fn serving_apps(apps: &[&str]) -> Vec<DesiredDeployment> {
        apps.iter().map(|app| desired(app, 1, 1)).collect()
    }

    fn absent(app: &str, revision: u64) -> DesiredDeployment {
        let mut d = desired(app, 1, revision);
        d.state = DesiredState::Absent;
        d
    }

    #[tokio::test]
    async fn the_removal_guard_counts_every_running_deployment_explicit_ones_included() {
        let apps = ["aa", "bb", "cc", "dd"];
        let h = harness_with_limit(Target::Dev, 2).with_images(&apps);
        h.pass(&serving_apps(&apps)).await;
        // Ready or not, a Deployment with a replica counts.
        h.cluster.mark_ready("app-aa-r1");
        h.cluster.clear_writes();

        // Three explicit removals (one an expired review) are above the limit of two.
        let mut expired = desired("cc", 1, 1);
        expired.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        let answer = [
            absent("aa", 2),
            absent("bb", 2),
            expired,
            desired("dd", 1, 1),
        ];
        let report = h.converger.converge(&answer, Utc::now()).await;
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(
            report.errors[0].contains("remove 3 running Deployments"),
            "{}",
            report.errors[0]
        );
        assert!(report.deleted.is_empty());
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());
        assert_eq!(h.converger.observe().await.unwrap().deployments.len(), 4);

        // Two are within it.
        let report = h.pass(&[absent("aa", 2), absent("bb", 2)]).await;
        assert!(!report.deleted.is_empty());
        assert_eq!(
            h.cluster.names(Kind::Deployment),
            vec!["app-cc-r1", "app-dd-r1"]
        );
    }

    #[tokio::test]
    async fn paused_deployments_and_prod_replacements_do_not_count() {
        // A paused Deployment runs nothing, so removing it does not count.
        let h = harness_with_limit(Target::Dev, 0).with_images(&["aa"]);
        let mut paused = desired("aa", 1, 1);
        paused.state = DesiredState::Paused;
        h.pass(&[paused]).await;
        h.pass(&[absent("aa", 2)]).await;
        assert!(h.cluster.names(Kind::Deployment).is_empty());

        // On prod the old release goes once the new one serves: the app keeps running.
        let h = harness_with_limit(Target::Prod, 0);
        h.registry.add_image("abc", &digest('a'));
        h.registry.add_image("abc", &digest('b'));
        h.pass(&[prod_desired("abc", 1, 1, 'a')]).await;
        h.cluster.mark_ready("app-abc-r1");
        let r2 = prod_desired("abc", 2, 2, 'b');
        h.pass(std::slice::from_ref(&r2)).await;
        h.cluster.mark_ready("app-abc-r2");
        h.pass(std::slice::from_ref(&r2)).await;
        assert_eq!(h.cluster.names(Kind::Deployment), vec!["app-abc-r2"]);
        h.routes_to("app-abc", "2");

        // Removing the app explicitly does count.
        let mut gone = prod_desired("abc", 2, 3, 'b');
        gone.state = DesiredState::Absent;
        let report = h.converger.converge(&[gone], Utc::now()).await;
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(h.cluster.deployment("app-abc-r2").is_some());
    }

    fn unmanaged(name: &str) -> Object {
        Object::Deployment(Deployment {
            metadata: ObjectMeta {
                name: Some(name.into()),
                labels: Some(crate::manifests::Labels::from([(
                    "app".to_string(),
                    "something-else".to_string(),
                )])),
                ..Default::default()
            },
            spec: Some(DeploymentSpec::default()),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn unmanaged_objects_are_untouched() {
        let h = harness(Target::Dev).with_images(&["abc"]);
        h.cluster.insert(unmanaged("other-team-app"));
        // Same name as a release, but not ours: never taken over.
        h.cluster.insert(unmanaged("app-abc-r1"));
        // Managed by the prod deployer: not this target's.
        let mut prod_dep = build_deployment(
            &config(Target::Prod),
            &desired("zzz", 1, 1),
            &digest('a'),
            1,
        );
        prod_dep.metadata.name = Some("app-zzz-r1".into());
        h.cluster.insert(Object::Deployment(prod_dep.clone()));

        let report = h
            .converger
            .converge(&[desired("abc", 1, 1)], Utc::now())
            .await;
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(report.errors[0].contains("refusing to take it over"));
        assert!(h.cluster.writes().is_empty(), "{:?}", h.cluster.writes());

        // An empty desired list touches nothing at all.
        h.pass(&[]).await;
        assert!(h.cluster.writes().is_empty());
        assert_eq!(
            h.cluster.object(Kind::Deployment, "app-abc-r1"),
            Some(unmanaged("app-abc-r1"))
        );
        assert!(h.cluster.deployment("other-team-app").is_some());
        assert_eq!(h.cluster.deployment("app-zzz-r1"), Some(prod_dep));
    }

    #[tokio::test]
    async fn unreadable_cluster_state_changes_nothing() {
        let h = harness(Target::Dev).with_images(&["abc"]);
        h.pass(&[desired("abc", 1, 1)]).await;
        h.cluster.clear_writes();
        h.cluster.set_fail_reads(true);
        let report = h.converger.converge(&[], Utc::now()).await;
        assert_eq!(report.errors.len(), 1);
        assert!(h.cluster.writes().is_empty());
        assert!(h.converger.observe().await.is_err());
    }

    #[tokio::test]
    async fn invalid_records_leave_their_app_alone() {
        let h = harness(Target::Dev).with_images(&["abc"]);
        h.pass(&[desired("abc", 1, 1)]).await;
        h.cluster.clear_writes();
        let mut bad = desired("abc", 2, 2);
        bad.host = "Not A Host".into();
        let report = h.converger.converge(&[bad], Utc::now()).await;
        assert!(!report.errors.is_empty());
        assert!(h.cluster.writes().is_empty());
        let dup = [desired("abc", 1, 1), desired("abc", 1, 2)];
        let report = h.converger.converge(&dup, Utc::now()).await;
        assert!(!report.errors.is_empty());
        assert!(h.cluster.writes().is_empty());
    }

    #[tokio::test]
    async fn observe_reports_from_stamps_including_unexpected_releases() {
        let h = harness(Target::Dev);
        // A Deployment the API no longer knows about, e.g. after a database restore.
        let d = desired("abc", 7, 42);
        let dep = build_deployment(&config(Target::Dev), &d, &digest('c'), 1);
        h.cluster.insert(Object::Deployment(dep));
        h.cluster.mark_ready("app-abc-r7");
        let report = h.converger.observe().await.unwrap();
        assert_eq!(report.deployments.len(), 1);
        let o = &report.deployments[0];
        assert_eq!(o.app_id, "abc");
        assert_eq!(o.release_number, 7);
        assert_eq!(o.release_id, d.release_id);
        assert_eq!(o.source_commit, d.source_commit);
        assert_eq!(o.revision, 42);
        assert_eq!(o.image_digest.as_deref(), Some(digest('c').as_str()));
        assert_eq!(o.state, ObservedState::Serving);
    }
}
