//! Library entrypoint for `agent-devbox` CLI.

pub mod apps;
pub mod args;
pub mod client;
pub mod commands;
pub mod config;
pub mod doctor;
mod editor;
pub mod error;
pub mod explain;
pub mod ids;
pub mod lines;
pub mod mcp;
pub mod ops;
pub mod output;
pub mod proxy;
pub mod session;
pub mod ssh;
#[cfg(windows)]
#[allow(unsafe_code)]
mod sspi;
pub mod workspace;

use std::ffi::OsString;

use agent_devbox_protocol::ExitCode;
use clap::Parser;

use crate::args::Cli;
use crate::commands::dispatch;

/// Ensures the process-level rustls crypto provider is installed (idempotent).
#[allow(deprecated)]
pub fn init_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Parses CLI arguments and executes the command, returning the stable `ExitCode`.
pub async fn run_from_args<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    init_tls_provider();
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() {
                ExitCode::Usage
            } else {
                ExitCode::Ok
            };
        }
    };
    dispatch(cli).await
}
