//! `agent-devbox-deployer`: one narrowly authorized process per target cluster.
//!
//! It asks the management API what should run, applies fixed manifests in one namespace and
//! reports what it observes. It holds that namespace's rights and that target's registry
//! push access; the API holds neither. It has no inbound port.

pub mod api;
pub mod artifacts;
pub mod cluster;
pub mod config;
pub mod converge;
pub mod image;
pub mod manifests;
#[cfg(test)]
mod memory;
pub mod pod_build;
pub mod preview;
pub mod registry;
pub mod runner;

pub use runner::run;
