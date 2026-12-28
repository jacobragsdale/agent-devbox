//! In-memory `Cluster` and `Registry` for the tests. They model only what the converge logic
//! reads: labels, annotations, generation, resource version, Deployment status and pod
//! readiness.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{bail, Result};
use async_trait::async_trait;
use k8s_openapi::api::apps::v1::{Deployment, DeploymentCondition, DeploymentStatus};
use k8s_openapi::api::core::v1::{
    ContainerState, ContainerStateWaiting, ContainerStatus, Pod, PodCondition, PodStatus,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

use crate::cluster::{labels_match, Cluster, Kind, Object};
use crate::manifests::{Labels, LABEL_INSTANCE};
use crate::registry::Registry;

#[derive(Default)]
struct ClusterState {
    objects: BTreeMap<(Kind, String), Object>,
    pods: BTreeMap<String, Pod>,
    writes: Vec<String>,
    version: u64,
    fail_reads: bool,
    fail_apply: Option<String>,
}

#[derive(Default)]
pub struct MemoryCluster {
    state: Mutex<ClusterState>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl MemoryCluster {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seeds an object without counting a write.
    pub fn insert(&self, object: Object) {
        let mut state = lock(&self.state);
        state
            .objects
            .insert((object.kind(), object.name().to_string()), object);
    }

    /// Applies that changed something, and deletes.
    pub fn writes(&self) -> Vec<String> {
        lock(&self.state).writes.clone()
    }

    pub fn clear_writes(&self) {
        lock(&self.state).writes.clear();
    }

    pub fn set_fail_reads(&self, fail: bool) {
        lock(&self.state).fail_reads = fail;
    }

    /// Refuses to apply the Deployment `name`, as a full quota does.
    pub fn set_fail_apply(&self, name: Option<&str>) {
        lock(&self.state).fail_apply = name.map(str::to_string);
    }

    pub fn object(&self, kind: Kind, name: &str) -> Option<Object> {
        lock(&self.state)
            .objects
            .get(&(kind, name.to_string()))
            .cloned()
    }

    pub fn names(&self, kind: Kind) -> Vec<String> {
        lock(&self.state)
            .objects
            .keys()
            .filter(|(k, _)| *k == kind)
            .map(|(_, n)| n.clone())
            .collect()
    }

    pub fn deployment(&self, name: &str) -> Option<Deployment> {
        match self.object(Kind::Deployment, name) {
            Some(Object::Deployment(d)) => Some(d),
            _ => None,
        }
    }

    /// The rollout finished: every replica is available and its pod is Ready.
    pub fn mark_ready(&self, name: &str) {
        self.set_rollout(name, true, None);
    }

    /// The pod is stuck with a container waiting `reason` (`ImagePullBackOff`, ...).
    pub fn mark_waiting(&self, name: &str, reason: &str) {
        self.set_rollout(name, false, Some(reason));
    }

    pub fn mark_deadline_exceeded(&self, name: &str) {
        let mut state = lock(&self.state);
        if let Some(Object::Deployment(d)) =
            state.objects.get_mut(&(Kind::Deployment, name.to_string()))
        {
            let status = d.status.get_or_insert_with(Default::default);
            status.conditions = Some(vec![DeploymentCondition {
                type_: "Progressing".into(),
                status: "False".into(),
                reason: Some("ProgressDeadlineExceeded".into()),
                ..Default::default()
            }]);
        }
    }

    fn set_rollout(&self, name: &str, ready: bool, waiting: Option<&str>) {
        let mut state = lock(&self.state);
        let Some(Object::Deployment(d)) =
            state.objects.get_mut(&(Kind::Deployment, name.to_string()))
        else {
            return;
        };
        let replicas = d.spec.as_ref().and_then(|s| s.replicas).unwrap_or(1);
        let up = if ready { replicas } else { 0 };
        d.status = Some(DeploymentStatus {
            observed_generation: d.metadata.generation,
            replicas: Some(replicas),
            available_replicas: Some(up),
            ready_replicas: Some(up),
            updated_replicas: Some(replicas),
            ..Default::default()
        });
        let labels = d
            .spec
            .as_ref()
            .and_then(|s| s.template.metadata.as_ref())
            .and_then(|m| m.labels.clone());
        let pod = Pod {
            metadata: ObjectMeta {
                name: Some(format!("{name}-pod")),
                labels,
                ..Default::default()
            },
            status: Some(PodStatus {
                phase: Some("Running".into()),
                conditions: Some(vec![PodCondition {
                    type_: "Ready".into(),
                    status: if ready { "True" } else { "False" }.into(),
                    ..Default::default()
                }]),
                container_statuses: Some(vec![ContainerStatus {
                    name: "app".into(),
                    ready,
                    state: waiting.map(|reason| ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some(reason.into()),
                            message: Some("details that must not be reported".into()),
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        state.pods.insert(format!("{name}-pod"), pod);
    }
}

/// `object` without what the server owns.
fn manifest(object: &Object) -> Object {
    let mut object = object.clone();
    object.meta_mut().generation = None;
    object.meta_mut().resource_version = None;
    if let Object::Deployment(d) = &mut object {
        d.status = None;
    }
    object
}

fn without_metadata(object: &Object) -> Object {
    let mut object = manifest(object);
    *object.meta_mut() = ObjectMeta::default();
    object
}

#[async_trait]
impl Cluster for MemoryCluster {
    async fn list(&self, kind: Kind, selector: &Labels) -> Result<Vec<Object>> {
        let state = lock(&self.state);
        if state.fail_reads {
            bail!("memory cluster: reads disabled");
        }
        Ok(state
            .objects
            .iter()
            .filter(|((k, _), o)| *k == kind && labels_match(o.meta().labels.as_ref(), selector))
            .map(|(_, o)| o.clone())
            .collect())
    }

    async fn get(&self, kind: Kind, name: &str) -> Result<Option<Object>> {
        let state = lock(&self.state);
        if state.fail_reads {
            bail!("memory cluster: reads disabled");
        }
        Ok(state.objects.get(&(kind, name.to_string())).cloned())
    }

    async fn apply(&self, object: &Object) -> Result<Option<String>> {
        let mut state = lock(&self.state);
        let key = (object.kind(), object.name().to_string());
        if key.0 == Kind::Deployment && state.fail_apply.as_ref() == Some(&key.1) {
            bail!("apply {}: exceeded quota", key.1);
        }
        let existing = state.objects.get(&key).cloned();
        if let Some(existing) = &existing {
            if manifest(existing) == manifest(object) {
                return Ok(existing.meta().resource_version.clone());
            }
        }
        state.writes.push(format!("apply {} {}", key.0, key.1));
        state.version += 1;
        let version = Some(state.version.to_string());
        let mut next = object.clone();
        next.meta_mut().resource_version = version.clone();
        next.meta_mut().generation = Some(1);
        if let Some(existing) = existing {
            let generation = existing.meta().generation.unwrap_or(1);
            let changed = without_metadata(&existing) != without_metadata(object);
            next.meta_mut().generation = Some(generation + i64::from(changed));
            if let (Object::Deployment(prev), Object::Deployment(new)) = (existing, &mut next) {
                new.status = prev.status.filter(|_| !changed);
            }
        }
        let scaled_to_zero = matches!(&next, Object::Deployment(d)
            if d.spec.as_ref().and_then(|s| s.replicas) == Some(0));
        if scaled_to_zero {
            let name = key.1.clone();
            state.pods.retain(|_, p| {
                p.metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(LABEL_INSTANCE))
                    != Some(&name)
            });
        }
        state.objects.insert(key, next);
        Ok(version)
    }

    async fn delete(&self, kind: Kind, name: &str) -> Result<()> {
        let mut state = lock(&self.state);
        state.writes.push(format!("delete {kind} {name}"));
        state.objects.remove(&(kind, name.to_string()));
        if kind == Kind::Deployment {
            state.pods.retain(|_, p| {
                p.metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(LABEL_INSTANCE))
                    .map(String::as_str)
                    != Some(name)
            });
        }
        Ok(())
    }

    async fn pods(&self, selector: &Labels) -> Result<Vec<Pod>> {
        let state = lock(&self.state);
        if state.fail_reads {
            bail!("memory cluster: reads disabled");
        }
        Ok(state
            .pods
            .values()
            .filter(|p| labels_match(p.metadata.labels.as_ref(), selector))
            .cloned()
            .collect())
    }
}

#[derive(Default)]
struct RegistryState {
    images: BTreeSet<(String, String)>,
    pushes: Vec<String>,
    copies: Vec<String>,
    unreachable: bool,
}

/// Fake registry. The digest of an imported archive is the SHA-256 of the whole archive.
#[derive(Default)]
pub struct MemoryRegistry {
    state: Mutex<RegistryState>,
    /// Held by a test to keep pushes and copies from finishing.
    pub transfers: tokio::sync::Mutex<()>,
}

impl MemoryRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_image(&self, app_id: &str, digest: &str) {
        lock(&self.state)
            .images
            .insert((app_id.into(), digest.into()));
    }

    /// Every call fails, as when the registry or the network is down.
    pub fn set_unreachable(&self, unreachable: bool) {
        lock(&self.state).unreachable = unreachable;
    }

    pub fn pushes(&self) -> Vec<String> {
        lock(&self.state).pushes.clone()
    }

    pub fn copies(&self) -> Vec<String> {
        lock(&self.state).copies.clone()
    }

    fn reach(&self) -> Result<std::sync::MutexGuard<'_, RegistryState>> {
        let state = lock(&self.state);
        if state.unreachable {
            bail!("memory registry: connection refused");
        }
        Ok(state)
    }
}

#[async_trait]
impl Registry for MemoryRegistry {
    async fn import_archive(
        &self,
        archive: &Path,
        app_id: &str,
        release_number: u32,
    ) -> Result<String> {
        let _transfer = self.transfers.lock().await;
        let digest = format!("sha256:{}", crate::artifacts::sha256_file(archive)?);
        let mut state = self.reach()?;
        state.pushes.push(format!("{app_id}:r{release_number}"));
        state.images.insert((app_id.into(), digest.clone()));
        Ok(digest)
    }

    async fn pull(&self, _reference: &str, dir: &Path) -> Result<()> {
        drop(self.reach()?);
        crate::image::tests::write_base(dir)
    }

    async fn copy_by_digest(&self, app_id: &str, digest: &str) -> Result<()> {
        let _transfer = self.transfers.lock().await;
        let mut state = self.reach()?;
        state.copies.push(format!("{app_id}@{digest}"));
        state.images.insert((app_id.into(), digest.into()));
        Ok(())
    }

    async fn has_digest(&self, app_id: &str, digest: &str) -> Result<bool> {
        let state = self.reach()?;
        Ok(state.images.contains(&(app_id.into(), digest.into())))
    }
}
