//! Control plane (`--role api`) and WebSocket SSH tunnel relay (`--role tunnel`)
//! for `agent-devbox`.

pub mod api_routes;
pub mod apps;
pub mod auth;
pub mod config;
pub mod error;
pub mod reconciler;
pub mod runtime;
pub mod skills;
pub mod ssh_ca;
pub mod store;
pub mod tunnel;

use std::sync::Arc;
use std::time::Duration;

use agent_devbox_protocol::Catalog;
use axum::routing::get;
use axum::Router;
use tower_http::trace::TraceLayer;

use crate::api_routes::{api_router, ApiState};
use crate::apps::secrets::SecretSource;
use crate::apps::templates::TemplateSet;
use crate::apps::{AppSettings, AppStore};
use crate::auth::{CachedDirectoryClient, DirectoryClient, StaticDevDirectory};
use crate::config::{Role, RuntimeKind, ServerConfig};
use crate::reconciler::spawn_background_tasks;
use crate::runtime::{KubeRuntime, MemoryRuntime, WorkspaceRuntime};
use crate::skills::{AgentPluginsHttpFetcher, SkillCache, SkillFetcher};
use crate::ssh_ca::SshCa;
use crate::store::Store;
use crate::tunnel::{tunnel_router, TunnelState};

// The path only: a query string can hold a sign-in code.
fn request_span(req: &axum::extract::Request) -> tracing::Span {
    tracing::debug_span!("request", method = %req.method(), path = req.uri().path())
}

fn tunnel_state(cfg: &ServerConfig) -> TunnelState {
    TunnelState::new(
        cfg.ticket_secret.clone(),
        cfg.internal_secret.clone(),
        cfg.args.api_internal_url.clone(),
        Duration::from_secs(cfg.args.heartbeat_interval_secs),
    )
}

pub async fn build_router_and_tasks(
    cfg: &ServerConfig,
) -> anyhow::Result<(Router, Vec<tokio::task::JoinHandle<()>>)> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args = &cfg.args;
    let mut tasks = Vec::new();
    let router = match args.role {
        Role::Tunnel => tunnel_router(tunnel_state(cfg))
            .route(agent_devbox_protocol::routes::HEALTHZ, get(tunnel::healthz)),
        Role::Api | Role::All => {
            let catalog_path = args
                .catalog
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("--catalog is required for api/all role"))?;
            let catalog_raw = tokio::fs::read_to_string(catalog_path).await?;
            let catalog = Arc::new(Catalog::from_toml_str(&catalog_raw)?);

            let database_url = args
                .database_url
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("--database-url is required for api/all role"))?;
            let store = Store::connect_and_migrate(database_url).await?;
            let apps = AppStore::from_pool(store.pool().clone());

            if cfg.source == agent_devbox_source::SourceConfig::Memory && !args.dev_auth {
                tracing::warn!("--source memory keeps app source in memory; it is lost on restart");
            }
            let source = agent_devbox_source::build_host(&cfg.source)
                .await
                .map_err(|e| anyhow::anyhow!("source host: {e}"))?;
            let templates = TemplateSet::load(&args.apps.templates_dir)?;
            match templates.problem() {
                Some(problem) => tracing::warn!("{problem}; creating an app will fail"),
                None => tracing::info!(
                    templates = templates.list().count(),
                    dir = %args.apps.templates_dir.display(),
                    "app templates loaded"
                ),
            }

            let directory: Arc<dyn DirectoryClient> = if args.dev_auth {
                tracing::warn!(
                    "--dev-auth enabled: X-Dev-User/X-Dev-Groups and StaticDevDirectory active"
                );
                Arc::new(CachedDirectoryClient::with_default_ttl(Arc::new(
                    StaticDevDirectory::seeded(),
                )))
            } else {
                auth::configured(&args.directory)?
            };

            let runtime: Arc<dyn WorkspaceRuntime> = match cfg.runtime {
                RuntimeKind::Kube => Arc::new(
                    KubeRuntime::try_default(
                        args.pod_init_image.clone(),
                        args.api_internal_url.clone(),
                    )
                    .await?
                    .with_storage(args.storage_class.clone(), args.rwo_pod),
                ),
                RuntimeKind::Memory => Arc::new(match &args.memory_runtime_dir {
                    Some(dir) => MemoryRuntime::new().with_token_dir(dir.clone()),
                    None => MemoryRuntime::new(),
                }),
            };

            let ssh_ca = Arc::new(match &args.ssh_ca_key_path {
                Some(path) => SshCa::from_file(path)?,
                None => {
                    if !args.dev_auth {
                        tracing::warn!(
                            "PORT: ADB_SSH_CA_KEY_PATH not set; generating ephemeral ed25519 User CA"
                        );
                    }
                    SshCa::generate()?
                }
            });

            let fetcher: Option<Arc<dyn SkillFetcher>> =
                args.skill_fetcher_url.as_ref().map(|url| {
                    Arc::new(
                        AgentPluginsHttpFetcher::new(url)
                            .with_token_file(args.skill_fetcher_token_file.clone()),
                    ) as Arc<dyn SkillFetcher>
                });
            let skills = Arc::new(SkillCache::new(fetcher));

            let apps_args = &args.apps;
            let secret_file =
                |path: &Option<std::path::PathBuf>| path.as_ref().map(SecretSource::file);
            let api_state = ApiState {
                catalog,
                store,
                directory,
                runtime,
                ssh_ca,
                skills,
                jwt_secret: cfg.jwt_secret.clone(),
                ticket_secret: cfg.ticket_secret.clone(),
                internal_secret: cfg.internal_secret.clone(),
                dev_auth: args.dev_auth,
                tunnel_public_ws_url: args.tunnel_public_ws_url.clone(),
                tunnel_internal_url: args.tunnel_internal_url.clone(),
                max_running_per_user: args.max_running_per_user,
                max_total_per_user: args.max_total_per_user,
                heartbeat_extension_minutes: args.heartbeat_extension_minutes,
                http_client: reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()?,
                apps,
                source,
                templates: Arc::new(templates),
                app_settings: AppSettings {
                    portal_url: apps_args.portal_url.clone(),
                    admin_group: apps_args.admin_group.clone(),
                    approver_group: apps_args.approver_group.clone(),
                    audience_directory: apps_args.audience_directory.into(),
                    apps_prod_domain: apps_args.apps_prod_domain.clone(),
                    apps_dev_domain: apps_args.apps_dev_domain.clone(),
                    deployer_token_dev: secret_file(&apps_args.deployer_token_dev_file),
                    deployer_token_prod: secret_file(&apps_args.deployer_token_prod_file),
                    gateway_secret: secret_file(&apps_args.gateway_secret_file),
                },
            };
            tasks = spawn_background_tasks(
                api_state.clone(),
                Duration::from_secs(args.reconcile_interval_secs),
                Duration::from_secs(args.revocation_sweep_interval_secs),
            );
            let mut router = api_router(api_state);
            if args.role == Role::All {
                router = router.merge(tunnel_router(tunnel_state(cfg)));
            }
            router
        }
    };
    Ok((
        router.layer(TraceLayer::new_for_http().make_span_with(request_span)),
        tasks,
    ))
}

pub async fn run(cfg: ServerConfig) -> anyhow::Result<()> {
    let (router, tasks) = build_router_and_tasks(&cfg).await?;
    let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
    tracing::info!(role = ?cfg.args.role, listen = %cfg.listen, "agent-devbox-server listening");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    for task in tasks {
        task.abort();
    }
    Ok(())
}

/// Ctrl-C, or the SIGTERM Kubernetes sends before it kills the pod.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            tracing::info!("shutdown signal received");
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutdown signal received");
}
