//! Fixed manifests for one app release. App code supplies nothing here: every field comes
//! from the desired record, which the API validated, and from deployer flags.

use std::collections::BTreeMap;

use agent_devbox_protocol::{stamps, DesiredDeployment, Target};
use k8s_openapi::api::apps::v1::{Deployment, DeploymentSpec};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerPort, EmptyDirVolumeSource, HTTPGetAction,
    LocalObjectReference, PodSecurityContext, PodSpec, PodTemplateSpec, Probe,
    ResourceRequirements, SeccompProfile, SecurityContext, Service, ServicePort, ServiceSpec,
    Volume, VolumeMount,
};
use k8s_openapi::api::networking::v1::{
    HTTPIngressPath, HTTPIngressRuleValue, Ingress, IngressBackend, IngressRule,
    IngressServiceBackend, IngressSpec, IngressTLS, NetworkPolicy, NetworkPolicyIngressRule,
    NetworkPolicyPeer, NetworkPolicyPort, NetworkPolicySpec, ServiceBackendPort,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde::Serialize;
use sha2::{Digest, Sha256};

pub type Labels = BTreeMap<String, String>;

pub const FIELD_MANAGER: &str = "agent-devbox-deployer";
/// Port every app template listens on.
pub const APP_PORT: i32 = 8000;
pub const SERVICE_PORT: i32 = 80;
pub const APP_UID: i64 = 10001;
pub const TMP_SIZE_LIMIT: &str = "64Mi";
pub const PROGRESS_DEADLINE_SECS: i32 = 300;
/// Prefix of the sign-in callback routes the API serves on every app origin.
pub const ADB_PATH_PREFIX: &str = "/_adb/";
/// Suffix of the Ingress for `/_adb/`. App IDs are alphanumeric, so no app Ingress or
/// release name ends with it.
pub const AUTH_INGRESS_SUFFIX: &str = "-adb";

/// Standard label naming one release's objects; selectors use it with the target label.
pub const LABEL_INSTANCE: &str = "app.kubernetes.io/instance";
pub const LABEL_MANAGED_BY: &str = "app.kubernetes.io/managed-by";
/// SHA-256 of the manifest as last applied, so an unchanged pass writes nothing.
pub const ANN_APPLIED: &str = "agent-devbox.io/applied-sha256";
/// `serve` or `paused`: the requested state stamped with the revision, so a request at an
/// already stamped revision can be compared without trusting live replicas.
pub const ANN_STATE: &str = "agent-devbox.io/desired-state";
pub const STATE_SERVE: &str = "serve";
pub const STATE_PAUSED: &str = "paused";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resources {
    pub cpu_request: String,
    pub memory_request: String,
    pub cpu_limit: String,
    pub memory_limit: String,
    pub ephemeral_storage: String,
}

impl Default for Resources {
    fn default() -> Self {
        Self {
            cpu_request: "100m".into(),
            memory_request: "128Mi".into(),
            cpu_limit: "500m".into(),
            memory_limit: "384Mi".into(),
            ephemeral_storage: "128Mi".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ManifestConfig {
    pub target: Target,
    pub namespace: String,
    pub registry: String,
    pub resources: Resources,
    pub image_pull_secrets: Vec<String>,
    pub gateway_namespace: String,
    /// Pod label of the gateway inside its namespace. Required: without it every pod of
    /// the gateway namespace could reach app pods.
    pub gateway_pod_label: (String, String),
    /// Every app host is exactly one label under this domain.
    pub apps_domain: String,
    pub ingress_class: Option<String>,
    /// Annotations of the app Ingress (`/`) only.
    pub ingress_annotations: BTreeMap<String, String>,
    /// Annotations of the `/_adb/` Ingress only.
    pub auth_ingress_annotations: BTreeMap<String, String>,
    pub auth_service_name: String,
    pub auth_service_port: u16,
    pub tls_secret: Option<String>,
}

/// Name of every object of one release: `app-<app_id>-r<release_number>`.
pub fn release_name(app_id: &str, release_number: u32) -> String {
    format!("app-{app_id}-r{release_number}")
}

/// Production routes one host per app, so its Ingress is named after the app and switched
/// from release to release in place. Two Ingresses for one host would conflict.
pub fn app_ingress_name(app_id: &str) -> String {
    format!("app-{app_id}")
}

/// Image repository derives from the app ID and nothing else.
pub fn image_repository(registry: &str, app_id: &str) -> String {
    format!("{registry}/{app_id}")
}

pub fn image_ref(registry: &str, app_id: &str, digest: &str) -> String {
    format!("{}@{digest}", image_repository(registry, app_id))
}

/// Selector for everything this deployer manages on its target.
pub fn managed_selector(target: Target) -> Labels {
    Labels::from([
        (stamps::LABEL_MANAGED.to_string(), "true".to_string()),
        (
            stamps::LABEL_TARGET.to_string(),
            target.as_str().to_string(),
        ),
    ])
}

fn app_labels(target: Target, app_id: &str) -> Labels {
    let mut labels = managed_selector(target);
    labels.insert(stamps::LABEL_APP_ID.into(), app_id.into());
    labels.insert(LABEL_MANAGED_BY.into(), FIELD_MANAGER.into());
    labels
}

fn release_labels(target: Target, app_id: &str, name: &str) -> Labels {
    let mut labels = app_labels(target, app_id);
    labels.insert(LABEL_INSTANCE.into(), name.into());
    labels
}

/// Pod selector of one release. Immutable on a Deployment, so it never changes shape.
pub fn pod_selector(target: Target, name: &str) -> Labels {
    Labels::from([
        (LABEL_INSTANCE.to_string(), name.to_string()),
        (
            stamps::LABEL_TARGET.to_string(),
            target.as_str().to_string(),
        ),
    ])
}

// ---------------------------------------------------------------------------
// Validation of desired records
// ---------------------------------------------------------------------------

pub fn is_dns_label(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 63
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !raw.starts_with('-')
        && !raw.ends_with('-')
}

pub fn is_hostname(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 253 && raw.split('.').all(is_dns_label)
}

/// `host` is `<label>.<domain>` for a single DNS label: no deeper names, not the domain
/// itself, nothing outside it.
pub fn host_in_domain(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .and_then(|rest| rest.strip_suffix('.'))
        .is_some_and(is_dns_label)
}

/// App IDs go into object names, label values and the image repository.
pub fn is_app_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 40
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Release IDs name a directory under `--artifact-dir`.
pub fn is_release_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn is_image_digest(raw: &str) -> bool {
    raw.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn is_plain_text(raw: &str, max: usize) -> bool {
    raw.len() <= max && !raw.chars().any(char::is_control)
}

/// Rejects a record that could not be turned into safe object names, labels or image refs.
pub fn validate_desired(d: &DesiredDeployment) -> Result<(), String> {
    if !is_app_id(&d.app_id) {
        return Err("app_id must be 1-40 lowercase letters and digits".into());
    }
    if d.release_number == 0 {
        return Err(format!("app {}: release_number must be positive", d.app_id));
    }
    let ctx = release_name(&d.app_id, d.release_number);
    if !is_release_id(&d.release_id) {
        return Err(format!("{ctx}: release_id has unsupported characters"));
    }
    if !is_hostname(&d.host) {
        return Err(format!("{ctx}: host is not a lowercase DNS name"));
    }
    if let Some(digest) = &d.image_digest {
        if !is_image_digest(digest) {
            return Err(format!("{ctx}: image_digest is not sha256:<64 hex>"));
        }
    }
    for (field, value) in [
        ("slug", &d.slug),
        ("source_commit", &d.source_commit),
        ("template_version", &d.template_version),
    ] {
        if !is_plain_text(value, 200) {
            return Err(format!(
                "{ctx}: {field} is too long or has control characters"
            ));
        }
    }
    if let Some(build) = &d.build {
        if build.release_id != d.release_id {
            return Err(format!("{ctx}: build.release_id differs from release_id"));
        }
        if build.artifact_name.is_empty() || !is_plain_text(&build.artifact_name, 256) {
            return Err(format!("{ctx}: build.artifact_name is empty or invalid"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Builders
// ---------------------------------------------------------------------------

fn quantity(raw: &str) -> Quantity {
    Quantity(raw.to_string())
}

fn stamp_annotations(
    d: &DesiredDeployment,
    digest: &str,
    replicas: i32,
) -> BTreeMap<String, String> {
    let state = if replicas > 0 {
        STATE_SERVE
    } else {
        STATE_PAUSED
    };
    BTreeMap::from([
        (ANN_STATE.into(), state.to_string()),
        (stamps::ANN_RELEASE.into(), d.release_number.to_string()),
        (stamps::ANN_RELEASE_ID.into(), d.release_id.clone()),
        (stamps::ANN_SOURCE.into(), d.source_commit.clone()),
        (stamps::ANN_DIGEST.into(), digest.to_string()),
        (stamps::ANN_REVISION.into(), d.revision.to_string()),
        (stamps::ANN_REPO_ID.into(), d.repo_id.to_string()),
        (stamps::ANN_SLUG.into(), d.slug.clone()),
        (stamps::ANN_HOST.into(), d.host.clone()),
    ])
}

fn health_probe(initial_delay: i32, period: i32) -> Probe {
    Probe {
        http_get: Some(HTTPGetAction {
            path: Some("/healthz".into()),
            port: IntOrString::Int(APP_PORT),
            scheme: Some("HTTP".into()),
            ..Default::default()
        }),
        initial_delay_seconds: Some(initial_delay),
        period_seconds: Some(period),
        timeout_seconds: Some(2),
        failure_threshold: Some(3),
        ..Default::default()
    }
}

/// The app Deployment. `replicas` is 1 to serve and 0 when paused.
pub fn build_deployment(
    cfg: &ManifestConfig,
    d: &DesiredDeployment,
    digest: &str,
    replicas: i32,
) -> Deployment {
    let name = release_name(&d.app_id, d.release_number);
    let labels = release_labels(cfg.target, &d.app_id, &name);
    let r = &cfg.resources;
    let requests = BTreeMap::from([
        ("cpu".to_string(), quantity(&r.cpu_request)),
        ("memory".to_string(), quantity(&r.memory_request)),
        (
            "ephemeral-storage".to_string(),
            quantity(&r.ephemeral_storage),
        ),
    ]);
    let limits = BTreeMap::from([
        ("cpu".to_string(), quantity(&r.cpu_limit)),
        ("memory".to_string(), quantity(&r.memory_limit)),
        (
            "ephemeral-storage".to_string(),
            quantity(&r.ephemeral_storage),
        ),
    ]);
    let seccomp = SeccompProfile {
        type_: "RuntimeDefault".into(),
        ..Default::default()
    };
    let container = Container {
        name: "app".into(),
        image: Some(image_ref(&cfg.registry, &d.app_id, digest)),
        image_pull_policy: Some("IfNotPresent".into()),
        ports: Some(vec![ContainerPort {
            name: Some("http".into()),
            container_port: APP_PORT,
            protocol: Some("TCP".into()),
            ..Default::default()
        }]),
        resources: Some(ResourceRequirements {
            requests: Some(requests),
            limits: Some(limits),
            ..Default::default()
        }),
        readiness_probe: Some(health_probe(2, 5)),
        liveness_probe: Some(health_probe(10, 10)),
        volume_mounts: Some(vec![VolumeMount {
            name: "tmp".into(),
            mount_path: "/tmp".into(),
            ..Default::default()
        }]),
        security_context: Some(SecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(APP_UID),
            run_as_group: Some(APP_UID),
            allow_privilege_escalation: Some(false),
            privileged: Some(false),
            read_only_root_filesystem: Some(true),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".into()]),
                ..Default::default()
            }),
            seccomp_profile: Some(seccomp.clone()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let pull_secrets = (!cfg.image_pull_secrets.is_empty()).then(|| {
        cfg.image_pull_secrets
            .iter()
            .map(|name| LocalObjectReference { name: name.clone() })
            .collect()
    });

    let mut deployment = Deployment {
        metadata: ObjectMeta {
            name: Some(name.clone()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(labels.clone()),
            annotations: Some(stamp_annotations(d, digest, replicas)),
            ..Default::default()
        },
        spec: Some(DeploymentSpec {
            replicas: Some(replicas),
            revision_history_limit: Some(2),
            progress_deadline_seconds: Some(PROGRESS_DEADLINE_SECS),
            selector: LabelSelector {
                match_labels: Some(pod_selector(cfg.target, &name)),
                ..Default::default()
            },
            template: PodTemplateSpec {
                // Stamps stay off the pod template: a revision bump must not restart pods.
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    automount_service_account_token: Some(false),
                    enable_service_links: Some(false),
                    image_pull_secrets: pull_secrets,
                    security_context: Some(PodSecurityContext {
                        run_as_non_root: Some(true),
                        run_as_user: Some(APP_UID),
                        run_as_group: Some(APP_UID),
                        fs_group: Some(APP_UID),
                        seccomp_profile: Some(seccomp),
                        ..Default::default()
                    }),
                    containers: vec![container],
                    volumes: Some(vec![Volume {
                        name: "tmp".into(),
                        empty_dir: Some(EmptyDirVolumeSource {
                            size_limit: Some(quantity(TMP_SIZE_LIMIT)),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    };
    let hash = applied_hash(&deployment);
    insert_applied(&mut deployment.metadata, hash);
    deployment
}

pub fn build_service(cfg: &ManifestConfig, d: &DesiredDeployment) -> Service {
    let name = release_name(&d.app_id, d.release_number);
    let mut service = Service {
        metadata: ObjectMeta {
            name: Some(name.clone()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(release_labels(cfg.target, &d.app_id, &name)),
            annotations: Some(release_annotation(d)),
            ..Default::default()
        },
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".into()),
            selector: Some(pod_selector(cfg.target, &name)),
            ports: Some(vec![ServicePort {
                name: Some("http".into()),
                port: SERVICE_PORT,
                target_port: Some(IntOrString::Int(APP_PORT)),
                protocol: Some("TCP".into()),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let hash = applied_hash(&service);
    insert_applied(&mut service.metadata, hash);
    service
}

/// Deny all egress (DNS included) and admit only the gateway on the app port.
pub fn build_network_policy(cfg: &ManifestConfig, d: &DesiredDeployment) -> NetworkPolicy {
    let name = release_name(&d.app_id, d.release_number);
    let gateway = NetworkPolicyPeer {
        namespace_selector: Some(LabelSelector {
            match_labels: Some(Labels::from([(
                "kubernetes.io/metadata.name".to_string(),
                cfg.gateway_namespace.clone(),
            )])),
            ..Default::default()
        }),
        pod_selector: Some(LabelSelector {
            match_labels: Some(Labels::from([(
                cfg.gateway_pod_label.0.clone(),
                cfg.gateway_pod_label.1.clone(),
            )])),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut policy = NetworkPolicy {
        metadata: ObjectMeta {
            name: Some(name.clone()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(release_labels(cfg.target, &d.app_id, &name)),
            annotations: Some(release_annotation(d)),
            ..Default::default()
        },
        spec: Some(NetworkPolicySpec {
            pod_selector: LabelSelector {
                match_labels: Some(pod_selector(cfg.target, &name)),
                ..Default::default()
            },
            policy_types: Some(vec!["Ingress".into(), "Egress".into()]),
            ingress: Some(vec![NetworkPolicyIngressRule {
                from: Some(vec![gateway]),
                ports: Some(vec![NetworkPolicyPort {
                    port: Some(IntOrString::Int(APP_PORT)),
                    protocol: Some("TCP".into()),
                    ..Default::default()
                }]),
            }]),
            egress: None,
        }),
    };
    let hash = applied_hash(&policy);
    insert_applied(&mut policy.metadata, hash);
    policy
}

/// Name of the Ingress that carries `/_adb/` next to the app Ingress `app_ingress`.
pub fn auth_ingress_name(app_ingress: &str) -> String {
    format!("{app_ingress}{AUTH_INGRESS_SUFFIX}")
}

/// The two Ingresses for `d.host`, as `(app, auth)`. `name` is the release name on dev and
/// [`app_ingress_name`] on prod; the auth Ingress is named [`auth_ingress_name`] of it.
///
/// They are separate objects because the gateway's annotations (forward auth, replacing the
/// upstream `Cookie`, dropping `Set-Cookie`) would break the sign-in callback on `/_adb/`.
/// Both carry the same stamps, so they are switched and removed together.
pub fn build_ingresses(
    cfg: &ManifestConfig,
    d: &DesiredDeployment,
    name: &str,
) -> (Ingress, Ingress) {
    let service = release_name(&d.app_id, d.release_number);
    let app = build_ingress(
        cfg,
        d,
        name,
        "/",
        (&service, SERVICE_PORT),
        &cfg.ingress_annotations,
    );
    let auth = build_ingress(
        cfg,
        d,
        &auth_ingress_name(name),
        ADB_PATH_PREFIX,
        (&cfg.auth_service_name, i32::from(cfg.auth_service_port)),
        &cfg.auth_ingress_annotations,
    );
    (app, auth)
}

fn build_ingress(
    cfg: &ManifestConfig,
    d: &DesiredDeployment,
    name: &str,
    path: &str,
    (backend_service, backend_port): (&str, i32),
    extra_annotations: &BTreeMap<String, String>,
) -> Ingress {
    let release = release_name(&d.app_id, d.release_number);
    let mut annotations = extra_annotations.clone();
    annotations.extend(release_annotation(d));
    annotations.insert(stamps::ANN_HOST.into(), d.host.clone());
    let mut labels = app_labels(cfg.target, &d.app_id);
    if name == release || name == auth_ingress_name(&release) {
        labels.insert(LABEL_INSTANCE.into(), release);
    }
    let mut ingress = Ingress {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(labels),
            annotations: Some(annotations),
            ..Default::default()
        },
        spec: Some(IngressSpec {
            ingress_class_name: cfg.ingress_class.clone(),
            tls: cfg.tls_secret.as_ref().map(|secret| {
                vec![IngressTLS {
                    hosts: Some(vec![d.host.clone()]),
                    secret_name: Some(secret.clone()),
                }]
            }),
            rules: Some(vec![IngressRule {
                host: Some(d.host.clone()),
                http: Some(HTTPIngressRuleValue {
                    paths: vec![HTTPIngressPath {
                        path: Some(path.into()),
                        path_type: "Prefix".into(),
                        backend: IngressBackend {
                            service: Some(IngressServiceBackend {
                                name: backend_service.to_string(),
                                port: Some(ServiceBackendPort {
                                    number: Some(backend_port),
                                    ..Default::default()
                                }),
                            }),
                            ..Default::default()
                        },
                    }],
                }),
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let hash = applied_hash(&ingress);
    insert_applied(&mut ingress.metadata, hash);
    ingress
}

fn release_annotation(d: &DesiredDeployment) -> BTreeMap<String, String> {
    BTreeMap::from([(
        stamps::ANN_RELEASE.to_string(),
        d.release_number.to_string(),
    )])
}

/// SHA-256 over the serialized manifest. Serialization is deterministic: struct fields in
/// declaration order and `BTreeMap` keys sorted.
pub fn applied_hash<T: Serialize>(object: &T) -> String {
    let bytes = serde_json::to_vec(object).unwrap_or_default();
    hex::encode(Sha256::digest(bytes))
}

fn insert_applied(meta: &mut ObjectMeta, hash: String) {
    meta.annotations
        .get_or_insert_with(BTreeMap::new)
        .insert(ANN_APPLIED.into(), hash);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn digest(fill: char) -> String {
        format!("sha256:{}", fill.to_string().repeat(64))
    }

    pub(crate) fn config(target: Target) -> ManifestConfig {
        ManifestConfig {
            target,
            namespace: format!("adb-apps-{}", target.as_str()),
            registry: "registry.example.com/apps".into(),
            resources: Resources::default(),
            image_pull_secrets: vec![],
            gateway_namespace: "traefik".into(),
            gateway_pod_label: ("app.kubernetes.io/name".into(), "traefik".into()),
            apps_domain: "apps.example.com".into(),
            ingress_class: Some("traefik".into()),
            ingress_annotations: BTreeMap::from([(
                "traefik.ingress.kubernetes.io/router.middlewares".to_string(),
                "adb-forward-auth@kubernetescrd".to_string(),
            )]),
            auth_ingress_annotations: BTreeMap::from([(
                "traefik.ingress.kubernetes.io/router.middlewares".to_string(),
                "adb-callback-headers@kubernetescrd".to_string(),
            )]),
            auth_service_name: "adb-api".into(),
            auth_service_port: 8080,
            tls_secret: Some("apps-wildcard-tls".into()),
        }
    }

    pub(crate) fn desired(app_id: &str, release: u32, revision: u64) -> DesiredDeployment {
        DesiredDeployment {
            app_id: app_id.into(),
            slug: format!("{app_id}-slug"),
            release_number: release,
            release_id: format!("rel-{app_id}-{release}"),
            source_commit: "0123456789abcdef0123456789abcdef01234567".into(),
            repo_id: 4242,
            template_version: "react-fastapi@1".into(),
            revision,
            state: agent_devbox_protocol::DesiredState::Serve,
            host: format!("{app_id}-r{release}.apps.example.com"),
            image_digest: Some(digest('a')),
            build: None,
            expires_at: None,
        }
    }

    #[test]
    fn deployment_is_contained_and_stamped() {
        let cfg = config(Target::Prod);
        let d = desired("abc123def456", 3, 7);
        let dep = build_deployment(&cfg, &d, &digest('a'), 1);
        assert_eq!(dep.metadata.name.as_deref(), Some("app-abc123def456-r3"));

        let ann = dep.metadata.annotations.as_ref().unwrap();
        for (key, value) in [
            (stamps::ANN_RELEASE, "3".to_string()),
            (stamps::ANN_RELEASE_ID, d.release_id.clone()),
            (stamps::ANN_SOURCE, d.source_commit.clone()),
            (stamps::ANN_DIGEST, digest('a')),
            (stamps::ANN_REVISION, "7".to_string()),
            (stamps::ANN_REPO_ID, "4242".to_string()),
            (stamps::ANN_SLUG, d.slug.clone()),
            (stamps::ANN_HOST, d.host.clone()),
        ] {
            assert_eq!(ann.get(key), Some(&value), "{key}");
        }
        assert!(ann.contains_key(ANN_APPLIED));
        let labels = dep.metadata.labels.as_ref().unwrap();
        assert_eq!(labels[stamps::LABEL_MANAGED], "true");
        assert_eq!(labels[stamps::LABEL_APP_ID], "abc123def456");
        assert_eq!(labels[stamps::LABEL_TARGET], "prod");

        let spec = dep.spec.as_ref().unwrap();
        assert_eq!(spec.replicas, Some(1));
        let template = &spec.template;
        let tlabels = template.metadata.as_ref().unwrap().labels.as_ref().unwrap();
        assert_eq!(tlabels[stamps::LABEL_MANAGED], "true");
        assert_eq!(tlabels[stamps::LABEL_APP_ID], "abc123def456");
        assert_eq!(tlabels[stamps::LABEL_TARGET], "prod");
        assert!(template.metadata.as_ref().unwrap().annotations.is_none());

        let pod = template.spec.as_ref().unwrap();
        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.enable_service_links, Some(false));
        assert!(pod.service_account_name.is_none());
        assert!(pod.image_pull_secrets.is_none());
        assert!(pod.init_containers.is_none());
        let pod_sc = pod.security_context.as_ref().unwrap();
        assert_eq!(pod_sc.run_as_non_root, Some(true));
        assert_eq!(pod_sc.run_as_user, Some(10001));
        assert_eq!(
            pod_sc.seccomp_profile.as_ref().unwrap().type_,
            "RuntimeDefault"
        );

        // Only a bounded emptyDir; no secrets, config maps, projected tokens or host paths.
        let volumes = pod.volumes.as_ref().unwrap();
        assert_eq!(volumes.len(), 1);
        let tmp = &volumes[0];
        assert_eq!(
            tmp.empty_dir.as_ref().unwrap().size_limit,
            Some(Quantity("64Mi".into()))
        );
        assert!(tmp.secret.is_none() && tmp.projected.is_none() && tmp.host_path.is_none());

        assert_eq!(pod.containers.len(), 1);
        let c = &pod.containers[0];
        assert_eq!(
            c.image.as_deref(),
            Some(format!("registry.example.com/apps/abc123def456@{}", digest('a')).as_str())
        );
        assert!(c.env.is_none() && c.env_from.is_none());
        assert!(c.command.is_none() && c.args.is_none());
        assert_eq!(c.ports.as_ref().unwrap()[0].container_port, 8000);
        let mounts = c.volume_mounts.as_ref().unwrap();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].mount_path, "/tmp");
        let sc = c.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.run_as_user, Some(10001));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
        assert_eq!(sc.read_only_root_filesystem, Some(true));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );
        assert!(sc.capabilities.as_ref().unwrap().add.is_none());
        assert_eq!(sc.seccomp_profile.as_ref().unwrap().type_, "RuntimeDefault");
        for probe in [&c.readiness_probe, &c.liveness_probe] {
            let get = probe.as_ref().unwrap().http_get.as_ref().unwrap();
            assert_eq!(get.path.as_deref(), Some("/healthz"));
            assert_eq!(get.port, IntOrString::Int(8000));
        }
        let res = c.resources.as_ref().unwrap();
        assert_eq!(
            res.requests.as_ref().unwrap()["cpu"],
            Quantity("100m".into())
        );
        assert_eq!(
            res.requests.as_ref().unwrap()["memory"],
            Quantity("128Mi".into())
        );
        assert_eq!(res.limits.as_ref().unwrap()["cpu"], Quantity("500m".into()));
        assert_eq!(
            res.limits.as_ref().unwrap()["memory"],
            Quantity("384Mi".into())
        );
        assert_eq!(
            res.limits.as_ref().unwrap()["ephemeral-storage"],
            Quantity("128Mi".into())
        );

        let json = serde_json::to_string(&dep).unwrap();
        assert!(!json.contains("secretKeyRef") && !json.contains("\"secret\""));

        let paused = build_deployment(&cfg, &d, &digest('a'), 0);
        assert_eq!(paused.spec.unwrap().replicas, Some(0));
    }

    #[test]
    fn pull_secrets_come_only_from_flags() {
        let mut cfg = config(Target::Dev);
        cfg.image_pull_secrets = vec!["apps-pull".into()];
        let dep = build_deployment(&cfg, &desired("abc", 1, 1), &digest('b'), 1);
        let pod = dep.spec.unwrap().template.spec.unwrap();
        assert_eq!(pod.image_pull_secrets.unwrap()[0].name, "apps-pull");
    }

    #[test]
    fn hosts_are_one_label_under_the_apps_domain() {
        let domain = "apps.example.com";
        for ok in [
            "abc.apps.example.com",
            "abc-r1.apps.example.com",
            "x.apps.example.com",
        ] {
            assert!(host_in_domain(ok, domain), "{ok}");
        }
        for bad in [
            "apps.example.com",
            ".apps.example.com",
            "a.b.apps.example.com",
            "abcapps.example.com",
            "abc.apps.example.com.evil.test",
            "abc.example.com",
            "ABC.apps.example.com",
            "-x.apps.example.com",
            "devbox.example.com",
        ] {
            assert!(!host_in_domain(bad, domain), "{bad}");
        }
    }

    #[test]
    fn network_policy_denies_egress_and_admits_only_the_gateway() {
        let cfg = config(Target::Dev);
        let np = build_network_policy(&cfg, &desired("abc", 2, 1));
        let spec = np.spec.unwrap();
        assert_eq!(
            spec.policy_types,
            Some(vec!["Ingress".to_string(), "Egress".to_string()])
        );
        assert!(spec.egress.unwrap_or_default().is_empty());
        assert_eq!(
            spec.pod_selector.match_labels.unwrap()[LABEL_INSTANCE],
            "app-abc-r2"
        );
        let ingress = spec.ingress.unwrap();
        assert_eq!(ingress.len(), 1);
        let from = ingress[0].from.as_ref().unwrap();
        assert_eq!(from.len(), 1);
        let peer = &from[0];
        assert!(peer.ip_block.is_none());
        assert_eq!(
            peer.namespace_selector
                .as_ref()
                .unwrap()
                .match_labels
                .as_ref()
                .unwrap()["kubernetes.io/metadata.name"],
            "traefik"
        );
        assert_eq!(
            peer.pod_selector
                .as_ref()
                .unwrap()
                .match_labels
                .as_ref()
                .unwrap()["app.kubernetes.io/name"],
            "traefik"
        );
        let ports = ingress[0].ports.as_ref().unwrap();
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].port, Some(IntOrString::Int(8000)));
    }

    #[test]
    fn service_targets_the_app_port() {
        let svc = build_service(&config(Target::Dev), &desired("abc", 2, 1));
        let spec = svc.spec.unwrap();
        assert_eq!(spec.type_.as_deref(), Some("ClusterIP"));
        let port = &spec.ports.unwrap()[0];
        assert_eq!(port.port, 80);
        assert_eq!(port.target_port, Some(IntOrString::Int(8000)));
        assert_eq!(spec.selector.unwrap()[LABEL_INSTANCE], "app-abc-r2");
    }

    #[test]
    fn app_and_sign_in_routes_are_separate_ingresses_with_separate_annotations() {
        let mut cfg = config(Target::Dev);
        cfg.ingress_annotations.insert(
            "nginx.ingress.kubernetes.io/auth-url".into(),
            "https://devbox.example.com/gateway/v1/authz".into(),
        );
        cfg.auth_ingress_annotations
            .insert("example.com/callback-only".into(), "yes".into());
        let d = desired("abc", 2, 1);
        let (app, auth) = build_ingresses(&cfg, &d, &release_name("abc", 2));
        assert_eq!(app.metadata.name.as_deref(), Some("app-abc-r2"));
        assert_eq!(auth.metadata.name.as_deref(), Some("app-abc-r2-adb"));

        // Each carries only its own flag's annotations, plus the deployer's stamps.
        let app_ann = app.metadata.annotations.as_ref().unwrap();
        assert_eq!(
            app_ann["traefik.ingress.kubernetes.io/router.middlewares"],
            "adb-forward-auth@kubernetescrd"
        );
        assert!(app_ann.contains_key("nginx.ingress.kubernetes.io/auth-url"));
        assert!(!app_ann.contains_key("example.com/callback-only"));
        let auth_ann = auth.metadata.annotations.as_ref().unwrap();
        assert_eq!(
            auth_ann["traefik.ingress.kubernetes.io/router.middlewares"],
            "adb-callback-headers@kubernetescrd"
        );
        assert_eq!(auth_ann["example.com/callback-only"], "yes");
        assert!(!auth_ann.contains_key("nginx.ingress.kubernetes.io/auth-url"));
        for ingress in [&app, &auth] {
            let ann = ingress.metadata.annotations.as_ref().unwrap();
            assert_eq!(ann[stamps::ANN_RELEASE], "2");
            assert_eq!(ann[stamps::ANN_HOST], d.host);
            assert!(ann.contains_key(ANN_APPLIED));
            let labels = ingress.metadata.labels.as_ref().unwrap();
            assert_eq!(labels[stamps::LABEL_MANAGED], "true");
            assert_eq!(labels[stamps::LABEL_APP_ID], "abc");
            assert_eq!(labels[stamps::LABEL_TARGET], "dev");
            assert_eq!(labels[LABEL_INSTANCE], "app-abc-r2");

            let spec = ingress.spec.as_ref().unwrap();
            assert_eq!(spec.ingress_class_name.as_deref(), Some("traefik"));
            let tls = &spec.tls.as_ref().unwrap()[0];
            assert_eq!(tls.secret_name.as_deref(), Some("apps-wildcard-tls"));
            assert_eq!(tls.hosts.as_ref().unwrap(), &vec![d.host.clone()]);
            let rules = spec.rules.as_ref().unwrap();
            assert_eq!(rules.len(), 1);
            assert_eq!(rules[0].host.as_deref(), Some(d.host.as_str()));
            assert_eq!(rules[0].http.as_ref().unwrap().paths.len(), 1);
        }

        let path = |i: &Ingress| {
            i.spec.as_ref().unwrap().rules.as_ref().unwrap()[0]
                .http
                .as_ref()
                .unwrap()
                .paths[0]
                .clone()
        };
        let root = path(&app);
        assert_eq!(root.path.as_deref(), Some("/"));
        assert_eq!(root.path_type, "Prefix");
        let root_svc = root.backend.service.unwrap();
        assert_eq!(root_svc.name, "app-abc-r2");
        assert_eq!(root_svc.port.unwrap().number, Some(80));
        let adb = path(&auth);
        assert_eq!(adb.path.as_deref(), Some("/_adb/"));
        assert_eq!(adb.path_type, "Prefix");
        let adb_svc = adb.backend.service.unwrap();
        assert_eq!(adb_svc.name, "adb-api");
        assert_eq!(adb_svc.port.unwrap().number, Some(8080));

        // Prod names both after the app; the release appears only in the stamps.
        let (app, auth) = build_ingresses(&config(Target::Prod), &d, &app_ingress_name("abc"));
        assert_eq!(app.metadata.name.as_deref(), Some("app-abc"));
        assert_eq!(auth.metadata.name.as_deref(), Some("app-abc-adb"));
        assert!(!app
            .metadata
            .labels
            .as_ref()
            .unwrap()
            .contains_key(LABEL_INSTANCE));
    }

    #[test]
    fn applied_hash_tracks_content() {
        let cfg = config(Target::Dev);
        let a = build_deployment(&cfg, &desired("abc", 1, 1), &digest('a'), 1);
        let b = build_deployment(&cfg, &desired("abc", 1, 1), &digest('a'), 1);
        let c = build_deployment(&cfg, &desired("abc", 1, 2), &digest('a'), 1);
        let hash = |d: &Deployment| d.metadata.annotations.as_ref().unwrap()[ANN_APPLIED].clone();
        assert_eq!(hash(&a), hash(&b));
        assert_ne!(hash(&a), hash(&c));
    }

    #[test]
    fn validation_rejects_unsafe_records() {
        assert!(validate_desired(&desired("abc123def456", 1, 1)).is_ok());
        let mut cases = Vec::new();
        let mut d = desired("abc", 1, 1);
        d.app_id = "../etc".into();
        cases.push(d);
        let mut d = desired("abc", 1, 1);
        d.app_id = "ABC".into();
        cases.push(d);
        let mut d = desired("abc", 1, 1);
        d.release_number = 0;
        cases.push(d);
        let mut d = desired("abc", 1, 1);
        d.host = "evil.example.com/path".into();
        cases.push(d);
        let mut d = desired("abc", 1, 1);
        d.image_digest = Some("latest".into());
        cases.push(d);
        let mut d = desired("abc", 1, 1);
        d.release_id = "../../x".into();
        cases.push(d);
        let mut d = desired("abc", 1, 1);
        d.build = Some(agent_devbox_protocol::BuildRef {
            release_id: "other".into(),
            run_id: 1,
            run_attempt: 1,
            artifact_name: "build".into(),
        });
        cases.push(d);
        for case in cases {
            assert!(validate_desired(&case).is_err(), "{case:?}");
        }
    }
}
