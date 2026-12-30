use clap::Parser;
use tracing_subscriber::EnvFilter;

use perch_server::config::{CliArgs, ServerConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,perch_server=debug"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .json()
        .init();

    let args = CliArgs::parse();
    let cfg = ServerConfig::from_args(args)?;
    perch_server::run(cfg).await
}
