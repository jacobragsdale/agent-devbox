use clap::Parser;
use tracing_subscriber::EnvFilter;

use agent_devbox_server::config::{CliArgs, ServerConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,agent_devbox_server=debug"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .json()
        .init();

    let args = CliArgs::parse();
    let cfg = ServerConfig::from_args(args)?;
    agent_devbox_server::run(cfg).await
}
