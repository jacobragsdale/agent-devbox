use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;

use agent_devbox_protocol::{workspace_ssh_principal, DataTier, EnvSpec, WorkspaceRuntimeStatus};
use async_trait::async_trait;
use k8s_openapi::api::apps::v1::{StatefulSet, StatefulSetSpec};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, EmptyDirVolumeSource, EnvVar, PersistentVolumeClaim,
    PersistentVolumeClaimSpec, Pod, PodSecurityContext, PodSpec, PodTemplateSpec,
    ResourceRequirements, SeccompProfile, Secret, SecretVolumeSource, SecurityContext, Volume,
    VolumeMount, VolumeResourceRequirements,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use kube::api::{Api, DeleteParams, Patch, PatchParams};
use serde_json::json;
use thiserror::Error;
use tokio::sync::RwLock;

use crate::store::WorkspaceRecord;

pub const POD_SSH_PORT: u16 = 2222;

#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("kubernetes error: {0}")]
    Kube(#[from] kube::Error),
    #[error("runtime error: {0}")]
    Other(String),
}

#[derive(Debug, Clone)]
pub struct RuntimeInspect {
    pub status: WorkspaceRuntimeStatus,
    pub pod_addr: Option<SocketAddr>,
    pub detail: Option<String>,
}

/// Abstracts Kubernetes `StatefulSet` + `PVC` + per-workspace `Secret` orchestration.
#[async_trait]
pub trait WorkspaceRuntime: Send + Sync {
    /// Creates or scales `StatefulSet` to `replicas: 1` with PVC and per-workspace Secret.
    ///
    /// If `host_private_key` is empty (waking an existing stopped workspace), the runtime
    /// preserves the previously stored host private key while updating
    /// `authorized_principals` for the new generation and `workspace_token`.
    async fn ensure_running(
        &self,
        ws: &WorkspaceRecord,
        env: &EnvSpec,
        host_private_key: &str,
        ssh_user_ca_pubkey: &str,
        workspace_token: &str,
    ) -> Result<RuntimeInspect, RuntimeError>;

    /// Scales `StatefulSet` to `replicas: 0` while preserving the PVC and host key Secret.
    async fn scale_to_zero(&self, ws: &WorkspaceRecord) -> Result<(), RuntimeError>;

    async fn drain(&self, ws: &WorkspaceRecord) -> Result<(), RuntimeError> {
        self.scale_to_zero(ws).await
    }

    /// Deletes `StatefulSet`, `Secret`, and `PVC`.
    async fn delete_workspace(&self, ws: &WorkspaceRecord) -> Result<(), RuntimeError>;

    /// Inspects live pod status and TCP endpoint (`<pod_ip>:2222`).
    async fn inspect_status(&self, ws: &WorkspaceRecord) -> Result<RuntimeInspect, RuntimeError>;
}

pub fn statefulset_name(workspace_id: &str) -> String {
    format!("ws-{workspace_id}")
}

pub fn pvc_name(workspace_id: &str) -> String {
    format!("work-ws-{workspace_id}")
}

pub fn secret_name(workspace_id: &str) -> String {
    format!("ws-{workspace_id}-ssh")
}

fn workspace_labels(ws: &WorkspaceRecord) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    labels.insert(
        "app.kubernetes.io/name".to_string(),
        "agent-devbox-workspace".to_string(),
    );
    labels.insert(
        "app.kubernetes.io/instance".to_string(),
        statefulset_name(&ws.id),
    );
    labels.insert("agent-devbox/workspace-id".to_string(), ws.id.clone());
    labels.insert("agent-devbox/owner-id".to_string(), ws.owner_id.clone());
    labels.insert(
        "agent-devbox/env-sbu".to_string(),
        ws.env_id.clone().replace('/', "-"),
    );
    labels
}

/// Builds the per-workspace Secret containing host private key, User CA pubkey,
/// single-principal `authorized_principals`, and scoped pod workspace token.
pub fn build_ssh_secret(
    ws: &WorkspaceRecord,
    host_private_key: &str,
    ssh_user_ca_pubkey: &str,
    workspace_token: &str,
) -> Secret {
    let principal = workspace_ssh_principal(&ws.id, ws.generation);
    let mut string_data = BTreeMap::new();
    if !host_private_key.is_empty() {
        string_data.insert("host_key".to_string(), host_private_key.to_string());
    }
    string_data.insert("user_ca.pub".to_string(), format!("{ssh_user_ca_pubkey}\n"));
    string_data.insert(
        "authorized_principals".to_string(),
        format!("{principal}\n"),
    );
    string_data.insert("workspace_token".to_string(), workspace_token.to_string());

    Secret {
        metadata: ObjectMeta {
            name: Some(secret_name(&ws.id)),
            namespace: Some(ws.namespace.clone()),
            labels: Some(workspace_labels(ws)),
            ..Default::default()
        },
        string_data: Some(string_data),
        ..Default::default()
    }
}

/// Builds the persistent `/work` PVC for a workspace.
/// PORT: Confirm single-zone or ZRS `StorageClass` name with AKS cloud team.
pub fn build_pvc(
    ws: &WorkspaceRecord,
    env: &EnvSpec,
    storage_class: Option<&str>,
    rwo_pod: bool,
) -> PersistentVolumeClaim {
    let mut requests = BTreeMap::new();
    requests.insert(
        "storage".to_string(),
        Quantity(format!("{}Gi", env.runtime.disk_gb)),
    );

    PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(pvc_name(&ws.id)),
            namespace: Some(ws.namespace.clone()),
            labels: Some(workspace_labels(ws)),
            ..Default::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            storage_class_name: storage_class.map(str::to_owned),
            access_modes: Some(vec![if rwo_pod {
                "ReadWriteOncePod"
            } else {
                "ReadWriteOnce"
            }
            .to_string()]),
            resources: Some(VolumeResourceRequirements {
                requests: Some(requests),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Builds the hardened `StatefulSet` matching PodSecurity `restricted` and plan §6.
pub fn build_statefulset(
    ws: &WorkspaceRecord,
    env: &EnvSpec,
    pod_init_image: &str,
    api_internal_url: &str,
) -> StatefulSet {
    let sts_name = statefulset_name(&ws.id);
    let labels = workspace_labels(ws);
    let mut selector_labels = BTreeMap::new();
    selector_labels.insert("agent-devbox/workspace-id".to_string(), ws.id.clone());

    let bin_mount = |read_only| VolumeMount {
        name: "bin".into(),
        mount_path: "/opt/agent-devbox/bin".into(),
        read_only: Some(read_only),
        ..Default::default()
    };
    let mut volumes = vec![
        Volume {
            name: "bin".into(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        },
        Volume {
            name: "work".to_string(),
            persistent_volume_claim: Some(
                k8s_openapi::api::core::v1::PersistentVolumeClaimVolumeSource {
                    claim_name: pvc_name(&ws.id),
                    read_only: Some(false),
                },
            ),
            ..Default::default()
        },
        Volume {
            name: "skills".to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        },
        Volume {
            name: "runtime".to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        },
        Volume {
            name: "ssh-config".to_string(),
            secret: Some(SecretVolumeSource {
                secret_name: Some(secret_name(&ws.id)),
                default_mode: Some(0o400),
                ..Default::default()
            }),
            ..Default::default()
        },
    ];

    let mut main_mounts = vec![
        bin_mount(true),
        VolumeMount {
            name: "work".to_string(),
            mount_path: "/work".to_string(),
            ..Default::default()
        },
        VolumeMount {
            name: "skills".to_string(),
            mount_path: "/opt/agent-devbox/skills".to_string(),
            read_only: Some(true),
            ..Default::default()
        },
        VolumeMount {
            name: "runtime".to_string(),
            mount_path: "/opt/agent-devbox/runtime".to_string(),
            read_only: Some(true),
            ..Default::default()
        },
        VolumeMount {
            name: "ssh-config".to_string(),
            mount_path: "/run/agent-devbox/ssh".to_string(),
            read_only: Some(true),
            ..Default::default()
        },
    ];

    // Tier B (Legacy): mount ESO secrets read-only under /run/secrets/sbu/<ref>.
    if env.data.tier == DataTier::ServiceAccount {
        for sref in &env.data.secret_refs {
            let vol_name = format!("sbu-secret-{sref}");
            volumes.push(Volume {
                name: vol_name.clone(),
                secret: Some(SecretVolumeSource {
                    secret_name: Some(sref.clone()),
                    default_mode: Some(0o440),
                    ..Default::default()
                }),
                ..Default::default()
            });
            main_mounts.push(VolumeMount {
                name: vol_name,
                mount_path: format!("/run/secrets/sbu/{sref}"),
                read_only: Some(true),
                ..Default::default()
            });
        }
    }

    let container_security = SecurityContext {
        run_as_non_root: Some(true),
        run_as_user: Some(1000),
        allow_privilege_escalation: Some(false),
        capabilities: Some(Capabilities {
            drop: Some(vec!["ALL".to_string()]),
            ..Default::default()
        }),
        seccomp_profile: Some(SeccompProfile {
            type_: "RuntimeDefault".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut init_args = vec![
        "init".to_string(),
        "--workspace-id".to_string(),
        ws.id.clone(),
        "--generation".to_string(),
        ws.generation.to_string(),
        "--work-dir".to_string(),
        "/work".to_string(),
        "--runtime-dir".to_string(),
        "/opt/agent-devbox/runtime".to_string(),
        "--skills-dir".to_string(),
        "/opt/agent-devbox/skills".to_string(),
        "--host-key-path".to_string(),
        "/run/agent-devbox/ssh/host_key".to_string(),
        "--user-ca-pubkey-path".to_string(),
        "/run/agent-devbox/ssh/user_ca.pub".to_string(),
        "--api-url".to_string(),
        api_internal_url.to_string(),
        "--token-file".to_string(),
        "/run/agent-devbox/ssh/workspace_token".to_string(),
    ];
    for skill in &env.skills.install {
        init_args.push("--skill".to_string());
        init_args.push(format!("{}={}", skill.id, skill.digest));
    }

    let init_container = Container {
        name: "init".to_string(),
        image: Some(pod_init_image.to_string()),
        args: Some(init_args),
        volume_mounts: Some(vec![
            bin_mount(false),
            VolumeMount {
                name: "skills".to_string(),
                mount_path: "/opt/agent-devbox/skills".to_string(),
                read_only: Some(false),
                ..Default::default()
            },
            VolumeMount {
                name: "runtime".to_string(),
                mount_path: "/opt/agent-devbox/runtime".to_string(),
                read_only: Some(false),
                ..Default::default()
            },
            VolumeMount {
                name: "ssh-config".to_string(),
                mount_path: "/run/agent-devbox/ssh".to_string(),
                read_only: Some(true),
                ..Default::default()
            },
            VolumeMount {
                name: "work".to_string(),
                mount_path: "/work".to_string(),
                ..Default::default()
            },
        ]),
        security_context: Some(container_security.clone()),
        ..Default::default()
    };

    let mut res_map = BTreeMap::new();
    res_map.insert("cpu".to_string(), Quantity(env.runtime.cpu.clone()));
    res_map.insert("memory".to_string(), Quantity(env.runtime.memory.clone()));

    let main_container = Container {
        name: "devbox".to_string(),
        image: Some(ws.pinned_digest.clone()),
        ports: Some(vec![ContainerPort {
            name: Some("ssh".to_string()),
            container_port: i32::from(POD_SSH_PORT),
            protocol: Some("TCP".to_string()),
            ..Default::default()
        }]),
        env: Some(vec![
            EnvVar {
                name: "HOME".to_string(),
                value: Some("/work/.home".to_string()),
                ..Default::default()
            },
            EnvVar {
                name: "AGENT_DEVBOX_WORKSPACE_ID".to_string(),
                value: Some(ws.id.clone()),
                ..Default::default()
            },
            EnvVar {
                name: "AGENT_DEVBOX_POD_API_URL".to_string(),
                value: Some(api_internal_url.to_string()),
                ..Default::default()
            },
            EnvVar {
                name: "AGENT_DEVBOX_POD_TOKEN_FILE".to_string(),
                value: Some("/run/agent-devbox/ssh/workspace_token".to_string()),
                ..Default::default()
            },
        ]),
        resources: Some(ResourceRequirements {
            requests: Some(res_map.clone()),
            limits: Some(res_map),
            ..Default::default()
        }),
        volume_mounts: Some(main_mounts),
        security_context: Some(container_security),
        ..Default::default()
    };

    // Workload identity uses an audience-specific projection, never the Kubernetes API token.
    let automount_sa = false;

    StatefulSet {
        metadata: ObjectMeta {
            name: Some(sts_name.clone()),
            namespace: Some(ws.namespace.clone()),
            labels: Some(labels.clone()),
            ..Default::default()
        },
        spec: Some(StatefulSetSpec {
            replicas: Some(1),
            service_name: sts_name,
            selector: LabelSelector {
                match_labels: Some(selector_labels),
                ..Default::default()
            },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    annotations: Some(BTreeMap::from([(
                        "agent-devbox/generation".to_string(),
                        ws.generation.to_string(),
                    )])),
                    labels: Some(labels),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    automount_service_account_token: Some(automount_sa),
                    service_account_name: env.data.workload_identity_sa.clone(),
                    security_context: Some(PodSecurityContext {
                        run_as_non_root: Some(true),
                        run_as_user: Some(1000),
                        fs_group: Some(1000),
                        seccomp_profile: Some(SeccompProfile {
                            type_: "RuntimeDefault".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    init_containers: Some(vec![init_container]),
                    containers: vec![main_container],
                    volumes: Some(volumes),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Real Kubernetes runtime using `kube::Client`.
#[derive(Clone)]
pub struct KubeRuntime {
    client: kube::Client,
    pod_init_image: String,
    api_internal_url: String,
    storage_class: Option<String>,
    rwo_pod: bool,
}

impl KubeRuntime {
    pub fn with_storage(mut self, class: Option<String>, rwo_pod: bool) -> Self {
        self.storage_class = class;
        self.rwo_pod = rwo_pod;
        self
    }

    pub async fn try_default(
        pod_init_image: String,
        api_internal_url: String,
    ) -> Result<Self, RuntimeError> {
        let client = kube::Client::try_default().await?;
        Ok(Self {
            client,
            pod_init_image,
            api_internal_url,
            storage_class: None,
            rwo_pod: false,
        })
    }

    pub fn from_client(
        client: kube::Client,
        pod_init_image: String,
        api_internal_url: String,
    ) -> Self {
        Self {
            client,
            pod_init_image,
            api_internal_url,
            storage_class: None,
            rwo_pod: false,
        }
    }
}

#[async_trait]
impl WorkspaceRuntime for KubeRuntime {
    async fn drain(&self, ws: &WorkspaceRecord) -> Result<(), RuntimeError> {
        self.scale_to_zero(ws).await?;
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &ws.namespace);
        let name = format!("{}-0", statefulset_name(&ws.id));
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while pods.get_opt(&name).await?.is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            Ok(())
        })
        .await
        .map_err(|_| RuntimeError::Other("old pod did not terminate".into()))?
    }

    async fn ensure_running(
        &self,
        ws: &WorkspaceRecord,
        env: &EnvSpec,
        host_private_key: &str,
        ssh_user_ca_pubkey: &str,
        workspace_token: &str,
    ) -> Result<RuntimeInspect, RuntimeError> {
        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &ws.namespace);
        let pvcs: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &ws.namespace);
        let stss: Api<StatefulSet> = Api::namespaced(self.client.clone(), &ws.namespace);

        let patch_params = PatchParams::apply("agent-devbox-api").force();

        // 1. Secret (host key + user CA pub + single authorized principal + workspace token)
        let secret = build_ssh_secret(ws, host_private_key, ssh_user_ca_pubkey, workspace_token);
        if host_private_key.is_empty() {
            // Merge-patch so existing `host_key` stays untouched on wake.
            let patch = json!({ "stringData": secret.string_data });
            secrets
                .patch(
                    &secret_name(&ws.id),
                    &PatchParams::default(),
                    &Patch::Merge(&patch),
                )
                .await?;
        } else {
            secrets
                .patch(&secret_name(&ws.id), &patch_params, &Patch::Apply(&secret))
                .await?;
        }

        // Existing claims keep their storage class, capacity and access mode.
        if pvcs.get_opt(&pvc_name(&ws.id)).await?.is_none() {
            let pvc = build_pvc(ws, env, self.storage_class.as_deref(), self.rwo_pod);
            pvcs.create(&Default::default(), &pvc).await?;
        }

        // 3. StatefulSet (replicas: 1)
        let sts = build_statefulset(ws, env, &self.pod_init_image, &self.api_internal_url);
        stss.patch(
            &statefulset_name(&ws.id),
            &patch_params,
            &Patch::Apply(&sts),
        )
        .await?;

        self.inspect_status(ws).await
    }

    async fn scale_to_zero(&self, ws: &WorkspaceRecord) -> Result<(), RuntimeError> {
        let stss: Api<StatefulSet> = Api::namespaced(self.client.clone(), &ws.namespace);
        let patch = json!({ "spec": { "replicas": 0 } });
        ignore_404(
            stss.patch(
                &statefulset_name(&ws.id),
                &PatchParams::default(),
                &Patch::Merge(&patch),
            )
            .await,
        )
    }

    async fn delete_workspace(&self, ws: &WorkspaceRecord) -> Result<(), RuntimeError> {
        let dp = DeleteParams::default();
        let stss: Api<StatefulSet> = Api::namespaced(self.client.clone(), &ws.namespace);
        let secrets: Api<Secret> = Api::namespaced(self.client.clone(), &ws.namespace);
        let pvcs: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), &ws.namespace);

        ignore_404(stss.delete(&statefulset_name(&ws.id), &dp).await)?;
        ignore_404(secrets.delete(&secret_name(&ws.id), &dp).await)?;
        ignore_404(pvcs.delete(&pvc_name(&ws.id), &dp).await)?;
        Ok(())
    }

    async fn inspect_status(&self, ws: &WorkspaceRecord) -> Result<RuntimeInspect, RuntimeError> {
        let stss: Api<StatefulSet> = Api::namespaced(self.client.clone(), &ws.namespace);
        let sts = match stss.get_opt(&statefulset_name(&ws.id)).await? {
            Some(s) => s,
            None => {
                return Ok(RuntimeInspect {
                    status: WorkspaceRuntimeStatus::Stopped,
                    pod_addr: None,
                    detail: Some("statefulset not found".to_string()),
                });
            }
        };

        let desired = sts.spec.as_ref().and_then(|s| s.replicas).unwrap_or(0);
        let ready = sts
            .status
            .as_ref()
            .and_then(|s| s.ready_replicas)
            .unwrap_or(0);

        if desired == 0 {
            return Ok(RuntimeInspect {
                status: if ready > 0 {
                    WorkspaceRuntimeStatus::Stopping
                } else {
                    WorkspaceRuntimeStatus::Stopped
                },
                pod_addr: None,
                detail: None,
            });
        }

        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &ws.namespace);
        let pod_name = format!("{}-0", statefulset_name(&ws.id));
        let generation = ws.generation.to_string();
        let pod = pods.get_opt(&pod_name).await?.filter(|p| {
            p.metadata.deletion_timestamp.is_none()
                && p.metadata
                    .annotations
                    .as_ref()
                    .and_then(|m| m.get("agent-devbox/generation"))
                    == Some(&generation)
        });
        let pod_ip = pod
            .as_ref()
            .and_then(|p| p.status.as_ref())
            .and_then(|s| s.pod_ip.as_deref());
        let pod_addr = pod_ip.and_then(|ip| format!("{ip}:{POD_SSH_PORT}").parse().ok());

        let status = if ready >= 1 && pod_addr.is_some() {
            WorkspaceRuntimeStatus::Running
        } else {
            let phase = pod
                .as_ref()
                .and_then(|p| p.status.as_ref())
                .and_then(|s| s.phase.as_deref());
            match phase {
                Some("Failed") => WorkspaceRuntimeStatus::Failed,
                _ => WorkspaceRuntimeStatus::Pending,
            }
        };

        Ok(RuntimeInspect {
            status,
            pod_addr,
            detail: None,
        })
    }
}

fn ignore_404<T>(res: Result<T, kube::Error>) -> Result<(), RuntimeError> {
    match res {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(ae)) if ae.code == 404 => Ok(()),
        Err(e) => Err(RuntimeError::Kube(e)),
    }
}

/// A [`MemoryRuntime`] call that tests can make fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeCall {
    Start,
    Stop,
    Delete,
}

/// In-memory runtime for local development and end-to-end tunnel tests.
#[derive(Clone, Default)]
pub struct MemoryRuntime {
    inner: Arc<RwLock<HashMap<String, MemoryWorkspaceState>>>,
    failing: Arc<std::sync::Mutex<Vec<RuntimeCall>>>,
    /// Where a started workspace's token is written, as the kube runtime's Secret mounts it
    /// at `/run/agent-devbox/ssh/workspace_token`. Lab processes only (`--dev-auth`).
    token_dir: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone)]
pub struct MemoryWorkspaceState {
    pub status: WorkspaceRuntimeStatus,
    pub pod_addr: Option<SocketAddr>,
    pub host_private_key: String,
    pub ssh_user_ca_pubkey: String,
    pub workspace_token: String,
    pub authorized_principal: String,
    pub generation: u64,
    pub scale_to_zero_calls: u32,
    pub delete_calls: u32,
}

impl MemoryRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes `<dir>/<workspace-id>/workspace_token` (owner-only) on every start, so a
    /// real `workspace-ctl` outside any pod can reach the pod API in a lab.
    pub fn with_token_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.token_dir = Some(dir);
        self
    }

    fn write_token(&self, workspace_id: &str, token: &str) -> Result<(), RuntimeError> {
        let Some(root) = &self.token_dir else {
            return Ok(());
        };
        let fail = |e: std::io::Error| RuntimeError::Other(format!("workspace token file: {e}"));
        let dir = root.join(workspace_id);
        std::fs::create_dir_all(&dir).map_err(fail)?;
        let tmp = dir.join("workspace_token.tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp).map_err(fail)?;
        std::io::Write::write_all(&mut file, token.as_bytes()).map_err(fail)?;
        std::fs::rename(&tmp, dir.join("workspace_token")).map_err(fail)
    }

    /// Binds a real local TCP endpoint (e.g. mock SSH server) for a workspace.
    pub async fn set_pod_addr(&self, workspace_id: &str, addr: SocketAddr) {
        let mut map = self.inner.write().await;
        if let Some(st) = map.get_mut(workspace_id) {
            st.pod_addr = Some(addr);
        } else {
            map.insert(
                workspace_id.to_string(),
                MemoryWorkspaceState {
                    status: WorkspaceRuntimeStatus::Running,
                    pod_addr: Some(addr),
                    host_private_key: String::new(),
                    ssh_user_ca_pubkey: String::new(),
                    workspace_token: String::new(),
                    authorized_principal: String::new(),
                    generation: 1,
                    scale_to_zero_calls: 0,
                    delete_calls: 0,
                },
            );
        }
    }

    pub async fn get_state(&self, workspace_id: &str) -> Option<MemoryWorkspaceState> {
        self.inner.read().await.get(workspace_id).cloned()
    }

    pub async fn set_status(&self, workspace_id: &str, status: WorkspaceRuntimeStatus) {
        if let Some(st) = self.inner.write().await.get_mut(workspace_id) {
            st.status = status;
        }
    }

    /// The calls that fail from now on, as a cluster that refuses them would.
    pub fn set_failing(&self, calls: &[RuntimeCall]) {
        *self.failing.lock().unwrap_or_else(|e| e.into_inner()) = calls.to_vec();
    }

    fn check(&self, call: RuntimeCall) -> Result<(), RuntimeError> {
        let failing = self.failing.lock().unwrap_or_else(|e| e.into_inner());
        if failing.contains(&call) {
            return Err(RuntimeError::Other(format!("injected {call:?} failure")));
        }
        Ok(())
    }

    /// Forgets a workspace, as a cluster whose objects were removed by hand would.
    pub async fn lose(&self, workspace_id: &str) {
        self.inner.write().await.remove(workspace_id);
    }
}

#[async_trait]
impl WorkspaceRuntime for MemoryRuntime {
    async fn ensure_running(
        &self,
        ws: &WorkspaceRecord,
        _env: &EnvSpec,
        host_private_key: &str,
        ssh_user_ca_pubkey: &str,
        workspace_token: &str,
    ) -> Result<RuntimeInspect, RuntimeError> {
        self.check(RuntimeCall::Start)?;
        self.write_token(&ws.id, workspace_token)?;
        let mut map = self.inner.write().await;
        let principal = workspace_ssh_principal(&ws.id, ws.generation);
        let entry = map
            .entry(ws.id.clone())
            .or_insert_with(|| MemoryWorkspaceState {
                status: WorkspaceRuntimeStatus::Running,
                pod_addr: Some(SocketAddr::from(([127, 0, 0, 1], POD_SSH_PORT))),
                host_private_key: String::new(),
                ssh_user_ca_pubkey: String::new(),
                workspace_token: String::new(),
                authorized_principal: String::new(),
                generation: ws.generation,
                scale_to_zero_calls: 0,
                delete_calls: 0,
            });
        entry.status = WorkspaceRuntimeStatus::Running;
        if !host_private_key.is_empty() {
            entry.host_private_key = host_private_key.to_string();
        }
        entry.ssh_user_ca_pubkey = ssh_user_ca_pubkey.to_string();
        entry.workspace_token = workspace_token.to_string();
        entry.authorized_principal = principal;
        entry.generation = ws.generation;

        Ok(RuntimeInspect {
            status: entry.status,
            pod_addr: entry.pod_addr,
            detail: None,
        })
    }

    async fn scale_to_zero(&self, ws: &WorkspaceRecord) -> Result<(), RuntimeError> {
        self.check(RuntimeCall::Stop)?;
        let mut map = self.inner.write().await;
        if let Some(entry) = map.get_mut(&ws.id) {
            entry.status = WorkspaceRuntimeStatus::Stopped;
            entry.scale_to_zero_calls += 1;
        }
        Ok(())
    }

    async fn delete_workspace(&self, ws: &WorkspaceRecord) -> Result<(), RuntimeError> {
        self.check(RuntimeCall::Delete)?;
        let mut map = self.inner.write().await;
        if let Some(entry) = map.get_mut(&ws.id) {
            entry.status = WorkspaceRuntimeStatus::Stopped;
            entry.delete_calls += 1;
        }
        Ok(())
    }

    async fn inspect_status(&self, ws: &WorkspaceRecord) -> Result<RuntimeInspect, RuntimeError> {
        let map = self.inner.read().await;
        let Some(entry) = map.get(&ws.id) else {
            return Ok(RuntimeInspect {
                status: WorkspaceRuntimeStatus::Stopped,
                pod_addr: None,
                detail: None,
            });
        };
        Ok(RuntimeInspect {
            status: entry.status,
            pod_addr: if entry.status == WorkspaceRuntimeStatus::Running {
                entry.pod_addr
            } else {
                None
            },
            detail: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_devbox_protocol::Catalog;
    use chrono::Utc;

    fn sample_env(tier_b: bool) -> EnvSpec {
        let data_block = if tier_b {
            r#"
[env.data]
tier = "service_account"
classification = "restricted_ro"
read_only = true
owner = "risk-data@contoso.com"
attestation = "Read-only Risk UAT account."
secret_refs = ["risk-dev-oracle-ro"]
"#
        } else {
            r#"
[env.data]
tier = "api"
classification = "internal_dev"
read_only = true
owner = "fi-data@contoso.com"
attestation = "Read-only FI dev API."
workload_identity_sa = "adb-fi-data-reader"
"#
        };
        let toml = format!(
            r#"
[[env]]
id = "fi/python-data"
sbu = "fi"
namespace = "adb-sbu-fi"
name = "FI Python"
description = "Test env"
image = "contoso.azurecr.io/devbox-envs/fi-python@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
owners = ["fi@contoso.com"]

[env.access]
directory = "ad"
required_groups = [{{ id = "11111111-1111-1111-1111-111111111111", name = "sg-fi-dev-data" }}]
request_url = "https://access.contoso.internal/request/sg-fi-dev-data"
request_instructions = "Request access"

{data_block}

[env.runtime]
cpu = "2"
memory = "4Gi"
disk_gb = 20
default_lease_minutes = 120
max_lease_minutes = 480
"#
        );
        Catalog::from_toml_str(&toml).unwrap().envs.remove(0)
    }

    fn sample_ws() -> WorkspaceRecord {
        WorkspaceRecord {
            id: "01j9x7k2ab12".to_string(),
            slug: "bonds".to_string(),
            owner_id: "owner-1".to_string(),
            owner_upn: "bob@contoso.com".to_string(),
            env_id: "fi/python-data".to_string(),
            namespace: "adb-sbu-fi".to_string(),
            pinned_digest: "contoso.azurecr.io/devbox-envs/fi-python@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            repo_provider_id: None,
            repo_url: None,
            generation: 2,
            desired_state: agent_devbox_protocol::WorkspaceDesiredState::Running,
            started_at: Some(Utc::now()),
            stop_at: Some(Utc::now()),
            hard_end: Some(Utc::now()),
            created_at: Utc::now(),
            app_id: None,
            disk_state: None,
            held_until: None,
            held_reason: None,
            held_at: None,
        }
    }

    #[test]
    fn statefulset_enforces_restricted_pod_security_and_tier_b_mounts() {
        let ws = sample_ws();
        let env = sample_env(true);
        let sts = build_statefulset(
            &ws,
            &env,
            "contoso.azurecr.io/agent-devbox/pod-init:v1",
            "http://agent-devbox-api:8080",
        );
        let pod_spec = sts.spec.unwrap().template.spec.unwrap();
        assert_eq!(pod_spec.automount_service_account_token, Some(false));

        let pod_sc = pod_spec.security_context.unwrap();
        assert_eq!(pod_sc.run_as_non_root, Some(true));
        assert_eq!(pod_sc.run_as_user, Some(1000));
        assert_eq!(pod_sc.fs_group, Some(1000));
        assert_eq!(pod_sc.seccomp_profile.unwrap().type_, "RuntimeDefault");

        let main = &pod_spec.containers[0];
        let main_sc = main.security_context.as_ref().unwrap();
        assert_eq!(main_sc.allow_privilege_escalation, Some(false));
        assert_eq!(
            main_sc
                .capabilities
                .as_ref()
                .unwrap()
                .drop
                .as_ref()
                .unwrap(),
            &vec!["ALL".to_string()]
        );

        for (container, ro) in [
            (main, true),
            (&pod_spec.init_containers.as_ref().unwrap()[0], false),
        ] {
            assert!(container
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .any(|m| m.name == "bin"
                    && m.mount_path == "/opt/agent-devbox/bin"
                    && m.read_only == Some(ro)));
        }
        assert!(pod_spec
            .volumes
            .unwrap()
            .iter()
            .any(|v| v.name == "bin" && v.empty_dir.is_some()));
        let mounts = main.volume_mounts.as_ref().unwrap();
        let skills = mounts
            .iter()
            .find(|m| m.mount_path == "/opt/agent-devbox/skills")
            .unwrap();
        assert_eq!(skills.read_only, Some(true));
        let sbu_secret = mounts
            .iter()
            .find(|m| m.mount_path == "/run/secrets/sbu/risk-dev-oracle-ro")
            .unwrap();
        assert_eq!(sbu_secret.read_only, Some(true));

        let secret = build_ssh_secret(&ws, "priv", "pub", "tok");
        assert_eq!(
            secret
                .string_data
                .unwrap()
                .get("authorized_principals")
                .unwrap(),
            "ws-01j9x7k2ab12-g2\n"
        );
    }

    #[test]
    fn pvc_access_and_class() {
        for (class, rwo, mode) in [
            (None, false, "ReadWriteOnce"),
            (Some("zrs"), true, "ReadWriteOncePod"),
        ] {
            let spec = build_pvc(&sample_ws(), &sample_env(false), class, rwo)
                .spec
                .unwrap();
            assert_eq!(spec.storage_class_name.as_deref(), class);
            assert_eq!(spec.access_modes.unwrap(), vec![mode]);
        }
    }
    #[test]
    fn tier_a_enables_workload_identity_sa() {
        let ws = sample_ws();
        let env = sample_env(false);
        let sts = build_statefulset(
            &ws,
            &env,
            "contoso.azurecr.io/agent-devbox/pod-init:v1",
            "http://agent-devbox-api:8080",
        );
        let pod_spec = sts.spec.unwrap().template.spec.unwrap();
        assert_eq!(pod_spec.automount_service_account_token, Some(false));
        assert_eq!(
            pod_spec.service_account_name.as_deref(),
            Some("adb-fi-data-reader")
        );
    }

    #[tokio::test]
    async fn memory_runtime_writes_the_token_where_a_lab_helper_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let ws = sample_ws();
        let env = sample_env(false);
        MemoryRuntime::new()
            .ensure_running(&ws, &env, "", "ca", "token-one")
            .await
            .unwrap();
        let rt = MemoryRuntime::new().with_token_dir(dir.path().to_path_buf());
        rt.ensure_running(&ws, &env, "", "ca", "token-two")
            .await
            .unwrap();
        let path = dir.path().join(&ws.id).join("workspace_token");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "token-two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        rt.ensure_running(&ws, &env, "", "ca", "token-three")
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "token-three");
    }
}
