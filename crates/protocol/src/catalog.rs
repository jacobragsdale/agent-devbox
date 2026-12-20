use std::collections::HashSet;
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CatalogError {
    #[error("failed to parse envs.toml: {0}")]
    Parse(String),
    #[error("catalog validation failed:\n{}", .0.join("\n"))]
    Validation(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(default, rename = "env")]
    pub envs: Vec<EnvSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvSpec {
    pub id: String,
    pub sbu: String,
    pub namespace: String,
    pub name: String,
    pub description: String,
    pub image: String,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub owners: Vec<String>,
    pub access: AccessSpec,
    pub data: DataSpec,
    #[serde(default)]
    pub skills: SkillsSpec,
    #[serde(default)]
    pub egress: EgressSpec,
    pub runtime: RuntimeSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryKind {
    Ad,
    Entra,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRef {
    /// Stable directory object identifier (`objectGUID` for AD or Entra Object ID).
    pub id: String,
    /// Human-readable group name for display only.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessSpec {
    pub directory: DirectoryKind,
    pub required_groups: Vec<GroupRef>,
    pub request_url: String,
    pub request_instructions: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataTier {
    /// Tier A (Gold): SBU Data API / Query Service (zero DB creds in pod).
    Api,
    /// Tier B (Legacy): Scoped read-only dev/UAT/replica service account via Key Vault/ESO.
    ServiceAccount,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataClassification {
    Synthetic,
    InternalDev,
    RestrictedRo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSpec {
    pub tier: DataTier,
    pub classification: DataClassification,
    pub read_only: bool,
    pub owner: String,
    pub attestation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload_identity_sa: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_refs: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsSpec {
    #[serde(default)]
    pub install: Vec<SkillRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRef {
    /// `<namespace>/<name>`, e.g. `official/agent-devbox-workspace` or `fi/fi-datasets`.
    pub id: String,
    /// Pinned archive digest (`sha256:<64 hex chars>`).
    pub digest: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressSpec {
    #[serde(default)]
    pub internal_pypi: bool,
    #[serde(default)]
    pub allowed_cidrs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSpec {
    pub cpu: String,
    pub memory: String,
    pub disk_gb: u32,
    pub default_lease_minutes: u32,
    pub max_lease_minutes: u32,
}

impl Catalog {
    pub fn from_toml_str(raw: &str) -> Result<Self, CatalogError> {
        let catalog: Catalog =
            toml::from_str(raw).map_err(|e| CatalogError::Parse(e.to_string()))?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn get(&self, id: &str) -> Option<&EnvSpec> {
        self.envs.iter().find(|e| e.id == id)
    }

    pub fn validate(&self) -> Result<(), CatalogError> {
        let mut errors = Vec::new();
        let mut seen_ids = HashSet::new();

        if self.envs.is_empty() {
            errors.push("catalog must define at least one [[env]] entry".to_string());
        }

        for (idx, env) in self.envs.iter().enumerate() {
            let prefix = if env.id.is_empty() {
                format!("env[{idx}]")
            } else {
                format!("env `{}`", env.id)
            };

            if !seen_ids.insert(env.id.clone()) {
                errors.push(format!("{prefix}: duplicate env id"));
            }

            if !is_valid_slug(&env.sbu) {
                errors.push(format!(
                    "{prefix}: invalid sbu `{}` (expected lowercase alphanumeric + hyphens)",
                    env.sbu
                ));
            }

            let expected_prefix = format!("{}/", env.sbu);
            if !env.id.starts_with(&expected_prefix)
                || !is_valid_slug(env.id.trim_start_matches(&expected_prefix))
            {
                errors.push(format!(
                    "{prefix}: id must be `<sbu>/<name>` matching sbu `{}`",
                    env.sbu
                ));
            }

            let expected_ns = format!("adb-sbu-{}", env.sbu);
            if env.namespace != expected_ns {
                errors.push(format!(
                    "{prefix}: namespace `{}` must equal `{expected_ns}`",
                    env.namespace
                ));
            }

            if env.name.trim().is_empty() || env.description.trim().is_empty() {
                errors.push(format!("{prefix}: name and description are required"));
            }

            if env.owners.is_empty() {
                errors.push(format!("{prefix}: at least one owner is required"));
            }

            if !is_pinned_image_digest(&env.image) {
                errors.push(format!(
                    "{prefix}: image `{}` must be pinned by `@sha256:<64 lowercase hex>`",
                    env.image
                ));
            }

            // Access validation
            if env.access.required_groups.is_empty() {
                errors.push(format!(
                    "{prefix}: access.required_groups must list at least one security group"
                ));
            }
            for grp in &env.access.required_groups {
                if grp.id.trim().is_empty() || grp.name.trim().is_empty() {
                    errors.push(format!(
                        "{prefix}: each required group must specify both stable `id` and `name`"
                    ));
                } else if grp.id == grp.name {
                    errors.push(format!(
                        "{prefix}: group `{}` uses its display name as `id`; provide a stable object GUID/OID",
                        grp.name
                    ));
                }
            }
            if !env.access.request_url.starts_with("https://") {
                errors.push(format!(
                    "{prefix}: access.request_url must be an https:// URL"
                ));
            }
            if env.access.request_instructions.trim().is_empty() {
                errors.push(format!(
                    "{prefix}: access.request_instructions must not be empty"
                ));
            }

            // Data attestation validation
            if !env.data.read_only {
                errors.push(format!(
                    "{prefix}: data.read_only must be true (prod write credentials are forbidden in devboxes)"
                ));
            }
            if env.data.owner.trim().is_empty() || env.data.attestation.trim().is_empty() {
                errors.push(format!(
                    "{prefix}: data.owner and data.attestation are required"
                ));
            }
            match env.data.tier {
                DataTier::Api => {
                    if !env.data.secret_refs.is_empty() {
                        errors.push(format!(
                            "{prefix}: Tier A (`api`) environments must not declare `data.secret_refs`"
                        ));
                    }
                }
                DataTier::ServiceAccount => {
                    if env.data.secret_refs.is_empty() {
                        errors.push(format!(
                            "{prefix}: Tier B (`service_account`) environments must declare at least one `data.secret_refs` entry"
                        ));
                    }
                    for sref in &env.data.secret_refs {
                        if !is_valid_slug(sref) {
                            errors.push(format!(
                                "{prefix}: invalid secret_ref `{sref}` (expected Kubernetes resource slug)"
                            ));
                        }
                    }
                }
            }

            // Skill validation: prevent confused-deputy cross-SBU skill installation
            for skill in &env.skills.install {
                match skill.id.split_once('/') {
                    Some((ns, name)) if is_valid_slug(ns) && is_valid_slug(name) => {
                        if ns != "official" && ns != env.sbu {
                            errors.push(format!(
                                "{prefix}: skill `{}` outside allowed namespaces (`official` or `{}`)",
                                skill.id, env.sbu
                            ));
                        }
                    }
                    _ => errors.push(format!(
                        "{prefix}: invalid skill id `{}` (expected `<ns>/<name>`)",
                        skill.id
                    )),
                }
                if !is_sha256_prefixed(&skill.digest) {
                    errors.push(format!(
                        "{prefix}: skill `{}` digest must be `sha256:<64 lowercase hex>`",
                        skill.id
                    ));
                }
            }

            // Egress CIDR validation + IMDS rejection
            for cidr in &env.egress.allowed_cidrs {
                if let Err(reason) = validate_egress_cidr(cidr) {
                    errors.push(format!("{prefix}: invalid egress CIDR `{cidr}`: {reason}"));
                }
            }

            // Runtime validation
            if env.runtime.cpu.trim().is_empty() || env.runtime.memory.trim().is_empty() {
                errors.push(format!("{prefix}: runtime.cpu and runtime.memory required"));
            }
            if env.runtime.disk_gb == 0 || env.runtime.disk_gb > 512 {
                errors.push(format!(
                    "{prefix}: runtime.disk_gb must be between 1 and 512"
                ));
            }
            if env.runtime.default_lease_minutes == 0
                || env.runtime.max_lease_minutes == 0
                || env.runtime.default_lease_minutes > env.runtime.max_lease_minutes
                || env.runtime.max_lease_minutes > 24 * 60
            {
                errors.push(format!(
                    "{prefix}: invalid lease bounds (0 < default <= max <= 1440)"
                ));
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(CatalogError::Validation(errors))
        }
    }
}

pub fn is_valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn is_sha256_prefixed(s: &str) -> bool {
    let Some(hex_part) = s.strip_prefix("sha256:") else {
        return false;
    };
    hex_part.len() == 64
        && hex_part
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_pinned_image_digest(image: &str) -> bool {
    let Some((repo, digest)) = image.split_once("@sha256:") else {
        return false;
    };
    !repo.is_empty()
        && !repo.contains(char::is_whitespace)
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_egress_cidr(cidr: &str) -> Result<(), &'static str> {
    let (ip_str, prefix_str) = cidr
        .split_once('/')
        .ok_or("must be IPv4 CIDR `a.b.c.d/len`")?;
    let ip: Ipv4Addr = ip_str.parse().map_err(|_| "invalid IPv4 address")?;
    let prefix: u32 = prefix_str.parse().map_err(|_| "invalid prefix length")?;
    if prefix == 0 || prefix > 32 {
        return Err("prefix length must be 1..=32 (0.0.0.0/0 is forbidden)");
    }
    // Reject link-local / cloud IMDS (169.254.0.0/16) overlap.
    let imds = u32::from(Ipv4Addr::new(169, 254, 169, 254));
    let ip_u32 = u32::from(ip);
    let mask = if prefix == 32 {
        u32::MAX
    } else {
        u32::MAX << (32 - prefix)
    };
    if (ip_u32 & mask) == (imds & mask) {
        return Err("CIDR overlaps cloud IMDS 169.254.169.254");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TOML: &str = r#"
[[env]]
id = "fi/python-data"
sbu = "fi"
namespace = "adb-sbu-fi"
name = "Fixed Income Python Data"
description = "Python 3.12 with uv and FI data API client."
image = "contoso.azurecr.io/devbox-envs/fi-python@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
packages = ["fi-core", "fi-datasets"]
owners = ["fi-platform@contoso.com"]

[env.access]
directory = "ad"
required_groups = [
  { id = "11111111-1111-1111-1111-111111111111", name = "sg-fi-dev-data" }
]
request_url = "https://access.contoso.internal/request/sg-fi-dev-data"
request_instructions = "Request sg-fi-dev-data."

[env.data]
tier = "api"
classification = "internal_dev"
read_only = true
owner = "fi-data@contoso.com"
attestation = "Read-only FI dev dataset catalog."
workload_identity_sa = "adb-fi-data-reader"

[env.skills]
install = [
  { id = "official/agent-devbox-workspace", digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" },
  { id = "fi/fi-datasets", digest = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" }
]

[env.egress]
internal_pypi = true
allowed_cidrs = ["10.20.40.0/24"]

[env.runtime]
cpu = "2"
memory = "4Gi"
disk_gb = 20
default_lease_minutes = 120
max_lease_minutes = 480
"#;

    #[test]
    fn valid_catalog_parses() {
        let cat = Catalog::from_toml_str(SAMPLE_TOML).unwrap();
        assert_eq!(cat.envs.len(), 1);
        assert!(cat.get("fi/python-data").is_some());
    }

    #[test]
    fn rejects_cross_sbu_skill_and_imds_cidr() {
        let bad = SAMPLE_TOML
            .replace("fi/fi-datasets", "risk/secret-skill")
            .replace("10.20.40.0/24", "169.254.0.0/16");
        let err = Catalog::from_toml_str(&bad).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("outside allowed namespaces"));
        assert!(msg.contains("IMDS"));
    }

    #[test]
    fn rejects_mutable_image_and_writable_data() {
        let bad = SAMPLE_TOML
            .replace(
                "@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                ":latest",
            )
            .replace("read_only = true", "read_only = false");
        let err = Catalog::from_toml_str(&bad).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("@sha256:"));
        assert!(msg.contains("read_only must be true"));
    }
}
