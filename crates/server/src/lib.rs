//! Control plane for `agent-devbox`: the API, the portal and the app gateway check.

pub mod api_routes;
pub mod apps;
pub mod auth;
pub mod config;
pub mod error;
pub mod store;

use std::sync::Arc;
use std::time::Duration;

use agent_devbox_protocol::Catalog;
use axum::Router;
use tower_http::trace::TraceLayer;

use crate::api_routes::{api_router, ApiState};
use crate::apps::secrets::SecretSource;
use crate::apps::templates::TemplateSet;
use crate::apps::{AppSettings, AppStore};
use crate::auth::{CachedDirectoryClient, DirectoryClient, StaticDevDirectory};
use crate::config::ServerConfig;
use crate::store::Store;

// The path only: a query string can hold a sign-in code.
fn request_span(req: &axum::extract::Request) -> tracing::Span {
    tracing::debug_span!("request", method = %req.method(), path = req.uri().path())
}

pub async fn build_router_and_tasks(
    cfg: &ServerConfig,
) -> anyhow::Result<(Router, tokio::task::JoinHandle<()>)> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args = &cfg.args;
    let catalog_raw = tokio::fs::read_to_string(&args.catalog).await?;
    let catalog = Arc::new(Catalog::from_toml_str(&catalog_raw)?);

    let store = Store::connect_and_migrate(&args.database_url).await?;
    let apps = AppStore::from_pool(store.pool().clone());

    if cfg.source == agent_devbox_source::SourceConfig::Memory && !args.dev_auth {
        tracing::warn!("--source memory keeps app source in memory; it is lost on restart");
    }
    let source = agent_devbox_source::build_host(&cfg.source)
        .await
        .map_err(|e| anyhow::anyhow!("source host: {e}"))?;
    let apps_args = &args.apps;
    let templates = TemplateSet::load(&apps_args.templates_dir)?;
    match templates.problem() {
        Some(problem) => tracing::warn!("{problem}; creating an app will fail"),
        None => tracing::info!(
            templates = templates.list().count(),
            dir = %apps_args.templates_dir.display(),
            "app templates loaded"
        ),
    }

    let directory: Arc<dyn DirectoryClient> = if args.dev_auth {
        tracing::warn!("--dev-auth enabled: X-Dev-User/X-Dev-Groups and StaticDevDirectory active");
        Arc::new(CachedDirectoryClient::with_default_ttl(Arc::new(
            StaticDevDirectory::seeded(),
        )))
    } else {
        auth::configured(&args.directory)?
    };

    let secret_file = |path: &Option<std::path::PathBuf>| path.as_ref().map(SecretSource::file);
    let state = ApiState {
        catalog,
        store,
        directory,
        jwt_secret: cfg.jwt_secret.clone(),
        dev_auth: args.dev_auth,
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
            builds: apps_args.builds,
        },
    };
    let maintenance = apps::maintenance::spawn(
        state.clone(),
        Duration::from_secs(args.reconcile_interval_secs),
    );
    let router = api_router(state).layer(TraceLayer::new_for_http().make_span_with(request_span));
    Ok((router, maintenance))
}

pub async fn run(cfg: ServerConfig) -> anyhow::Result<()> {
    let (router, maintenance) = build_router_and_tasks(&cfg).await?;
    let listener = tokio::net::TcpListener::bind(cfg.args.listen).await?;
    tracing::info!(listen = %cfg.args.listen, "agent-devbox-server listening");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    maintenance.abort();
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
