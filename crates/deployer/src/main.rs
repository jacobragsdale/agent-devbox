//! `agent-devbox-deployer`: one narrowly authorized process per target cluster.
//!
//! It asks the API what should run, applies fixed manifests and reports what it observes.
//! The API never holds this target's cluster or registry credentials.

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use agent_devbox_deployer::config::Args;

#[tokio::main]
async fn main() -> ExitCode {
    // Logs go to stderr so `--dry-run` output on stdout stays machine-readable.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .json()
        .init();
    // Same provider as the server; kube and reqwest share the process default.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let settings = match Args::parse().into_settings() {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!("agent-devbox-deployer: {e:#}");
            return ExitCode::from(2);
        }
    };
    match agent_devbox_deployer::run(settings).await {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "deployer failed");
            ExitCode::from(1)
        }
    }
}
