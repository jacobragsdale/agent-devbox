//! Control plane (`--role api`) and WebSocket SSH tunnel relay (`--role tunnel`)
//! for `agent-devbox`.

pub mod api_routes;
pub mod apps;
pub mod auth;
pub mod config;
pub mod error;
pub mod git_proxy;
pub mod reconciler;
pub mod runtime;
pub mod skills;
pub mod ssh_ca;
pub mod store;
pub mod tunnel;

use std::sync::Arc;
use std::time::Duration;

use agent_devbox_protocol::Catalog;
use axum::Router;
use tower_http::trace::TraceLayer;

use crate::api_routes::{api_router, ApiState};
use crate::apps::secrets::SecretSource;
use crate::apps::templates::TemplateSet;
use crate::apps::{AppSettings, AppStore, MemoryAppStore, PgAppStore};
use crate::auth::{CachedDirectoryClient, DirectoryClient, StaticDevDirectory};
use crate::config::{Role, RuntimeKind, ServerConfig};
use crate::reconciler::spawn_background_tasks;
use crate::runtime::{KubeRuntime, MemoryRuntime, WorkspaceRuntime};
use crate::skills::{AgentPluginsHttpFetcher, SkillCache, SkillFetcher};
use crate::ssh_ca::SshCa;
use crate::store::{MemoryStore, PgStore, Store};
use crate::tunnel::{tunnel_router, tunnel_sub_router, TunnelState};

// WebSocket query strings contain a short-lived bearer ticket.
fn request_span(req: &axum::extract::Request) -> tracing::Span {
    tracing::debug_span!("request", method = %req.method(), path = req.uri().path())
}

pub async fn build_router_and_tasks(
    cfg: &ServerConfig,
) -> anyhow::Result<(Router, Vec<tokio::task::JoinHandle<()>>)> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    match cfg.role {
        Role::Tunnel => {
            let tunnel_state = TunnelState::new(
                cfg.jwt_secret.clone(),
                cfg.internal_secret.clone(),
                cfg.api_internal_url.clone(),
                Duration::from_secs(cfg.heartbeat_interval_secs),
            );
            Ok((
                tunnel_router(tunnel_state)
                    .layer(TraceLayer::new_for_http().make_span_with(request_span)),
                Vec::new(),
            ))
        }
        Role::Api | Role::All => {
            let catalog_path = cfg
                .catalog
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("--catalog is required for api/all role"))?;
            let catalog_raw = tokio::fs::read_to_string(catalog_path).await?;
            let catalog = Arc::new(Catalog::from_toml_str(&catalog_raw)?);

            let (store, apps): (Arc<dyn Store>, Arc<dyn AppStore>) = match &cfg.database_url {
                Some(url) => {
                    let pg = PgStore::connect_and_migrate(url).await?;
                    let apps = PgAppStore::from_pool(pg.pool().clone());
                    (Arc::new(pg), Arc::new(apps))
                }
                None => {
                    tracing::warn!("ADB_DATABASE_URL not set; using in-memory store");
                    (
                        Arc::new(MemoryStore::new()),
                        Arc::new(MemoryAppStore::new()),
                    )
                }
            };

            if cfg.source == agent_devbox_source::SourceConfig::Memory && !cfg.dev_auth {
                tracing::warn!("--source memory keeps app source in memory; it is lost on restart");
            }
            let source = agent_devbox_source::build_host(&cfg.source)
                .await
                .map_err(|e| anyhow::anyhow!("source host: {e}"))?;
            let templates = TemplateSet::load(&cfg.templates_dir)?;
            match templates.problem() {
                Some(problem) => tracing::warn!("{problem}; creating an app will fail"),
                None => tracing::info!(
                    templates = templates.list().count(),
                    dir = %cfg.templates_dir.display(),
                    "app templates loaded"
                ),
            }

            let directory: Arc<dyn DirectoryClient> = if cfg.dev_auth {
                tracing::warn!(
                    "--dev-auth enabled: X-Dev-User/X-Dev-Groups and StaticDevDirectory active"
                );
                Arc::new(CachedDirectoryClient::with_default_ttl(Arc::new(
                    StaticDevDirectory::seeded(),
                )))
            } else {
                auth::configured(&cfg.directory)?
            };

            let runtime: Arc<dyn WorkspaceRuntime> = match cfg.runtime {
                RuntimeKind::Kube => Arc::new(
                    KubeRuntime::try_default(
                        cfg.pod_init_image.clone(),
                        cfg.api_internal_url.clone(),
                    )
                    .await?
                    .with_storage(cfg.storage_class.clone(), cfg.rwo_pod),
                ),
                RuntimeKind::Memory => Arc::new(match &cfg.memory_runtime_dir {
                    Some(dir) => MemoryRuntime::new().with_token_dir(dir.clone()),
                    None => MemoryRuntime::new(),
                }),
            };

            let ssh_ca = Arc::new(match &cfg.ssh_ca_key_path {
                Some(path) => SshCa::from_file(path)?,
                None => {
                    if !cfg.dev_auth {
                        tracing::warn!(
                            "PORT: ADB_SSH_CA_KEY_PATH not set; generating ephemeral ed25519 User CA"
                        );
                    }
                    SshCa::generate()?
                }
            });

            let fetcher: Option<Arc<dyn SkillFetcher>> =
                cfg.skill_fetcher_url.as_ref().map(|url| {
                    Arc::new(
                        AgentPluginsHttpFetcher::new(url)
                            .with_token_file(cfg.skill_fetcher_token_file.clone()),
                    ) as Arc<dyn SkillFetcher>
                });
            let skills = Arc::new(SkillCache::new(fetcher));

            let mut api_state = ApiState {
                catalog,
                store,
                directory,
                runtime,
                ssh_ca,
                skills,
                jwt_secret: cfg.jwt_secret.clone(),
                internal_secret: cfg.internal_secret.clone(),
                dev_auth: cfg.dev_auth,
                tunnel_public_ws_url: cfg.tunnel_public_ws_url.clone(),
                tunnel_internal_url: cfg.tunnel_internal_url.clone(),
                max_running_per_user: cfg.max_running_per_user,
                max_total_per_user: cfg.max_total_per_user,
                heartbeat_extension_minutes: cfg.heartbeat_extension_minutes,
                git_upstream_base_url: cfg.git_upstream_base_url.clone(),
                git_upstream_token: cfg.git_upstream_token.clone(),
                http_client: reqwest::Client::new(),
                in_process_tunnel: None,
                apps,
                source,
                templates: Arc::new(templates),
                app_settings: AppSettings {
                    portal_url: cfg.portal_url.clone(),
                    admin_group: cfg.admin_group.clone(),
                    approver_group: cfg.approver_group.clone(),
                    audience_directory: cfg.audience_directory,
                    apps_prod_domain: cfg.apps_prod_domain.clone(),
                    apps_dev_domain: cfg.apps_dev_domain.clone(),
                    deployer_token_dev: cfg
                        .deployer_token_dev_file
                        .as_ref()
                        .map(SecretSource::file),
                    deployer_token_prod: cfg
                        .deployer_token_prod_file
                        .as_ref()
                        .map(SecretSource::file),
                    gateway_secret: cfg.gateway_secret_file.as_ref().map(SecretSource::file),
                    gateway_unauthenticated: cfg.gateway_unauthenticated,
                },
            };

            let router = if cfg.role == Role::All {
                let tunnel_state = TunnelState::new(
                    cfg.jwt_secret.clone(),
                    cfg.internal_secret.clone(),
                    cfg.api_internal_url.clone(),
                    Duration::from_secs(cfg.heartbeat_interval_secs),
                )
                .with_in_process_heartbeat(Arc::new(api_state.clone()));
                api_state.in_process_tunnel = Some(tunnel_state.clone());

                api_router(api_state.clone()).merge(tunnel_sub_router(tunnel_state))
            } else {
                api_router(api_state.clone())
            };

            let (rec_h, rev_h) = spawn_background_tasks(
                api_state,
                Duration::from_secs(cfg.reconcile_interval_secs),
                Duration::from_secs(cfg.revocation_sweep_interval_secs),
            );

            Ok((
                router.layer(TraceLayer::new_for_http().make_span_with(request_span)),
                vec![rec_h, rev_h],
            ))
        }
    }
}

pub async fn run(cfg: ServerConfig) -> anyhow::Result<()> {
    let (router, tasks) = build_router_and_tasks(&cfg).await?;
    let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
    tracing::info!(role = ?cfg.role, listen = %cfg.listen, "agent-devbox-server listening");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    for task in tasks {
        task.abort();
    }
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutdown signal received");
}
