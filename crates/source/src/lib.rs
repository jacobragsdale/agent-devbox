//! Managed application source: where saved drafts live and where builds run.
//!
//! The control plane talks to a [`SourceHost`]. GitHub is the work target; the
//! in-memory and local hosts exist so every save, restore and release path can be
//! tested, and killed half-way, without GitHub.
//!
//! Nothing in this crate decides who may do what. A host stores source and starts
//! builds. Approval, audience and release state live in PostgreSQL.

pub mod config;
pub mod github;
pub mod host;
pub mod local;
pub mod memory;
pub mod objects;
mod tree_cache;
pub mod validate;

#[cfg(test)]
mod conformance;
#[cfg(test)]
mod github_fake;

pub use config::{build_host, GitHubConfig, SourceConfig};
pub use github::GitHubHost;
pub use host::*;
pub use local::LocalHost;
pub use memory::MemoryHost;
pub use validate::{validate_save, SavePolicy, SaveVerdict};
