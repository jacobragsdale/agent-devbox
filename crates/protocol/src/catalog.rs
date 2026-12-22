use std::collections::HashSet;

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

/// A business unit's area: who may build apps in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvSpec {
    pub id: String,
    pub sbu: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub owners: Vec<String>,
    pub access: AccessSpec,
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

            if env.name.trim().is_empty() || env.description.trim().is_empty() {
                errors.push(format!("{prefix}: name and description are required"));
            }

            if env.owners.is_empty() {
                errors.push(format!("{prefix}: at least one owner is required"));
            }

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

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TOML: &str = r#"
[[env]]
id = "fi/analytics"
sbu = "fi"
name = "Fixed Income"
description = "Small apps for Fixed Income."
owners = ["fi-platform@contoso.com"]

[env.access]
directory = "ad"
required_groups = [
  { id = "11111111-1111-1111-1111-111111111111", name = "sg-fi-apps" }
]
request_url = "https://access.contoso.internal/request/sg-fi-apps"
request_instructions = "Request sg-fi-apps."
"#;

    #[test]
    fn valid_catalog_parses() {
        let cat = Catalog::from_toml_str(SAMPLE_TOML).unwrap();
        assert_eq!(cat.envs.len(), 1);
        assert!(cat.get("fi/analytics").is_some());
    }

    #[test]
    fn rejects_an_id_outside_its_sbu_and_a_group_named_by_its_display_name() {
        let bad = SAMPLE_TOML
            .replace("id = \"fi/analytics\"", "id = \"risk/analytics\"")
            .replace("11111111-1111-1111-1111-111111111111", "sg-fi-apps");
        let msg = Catalog::from_toml_str(&bad).unwrap_err().to_string();
        assert!(msg.contains("matching sbu `fi`"));
        assert!(msg.contains("stable object GUID/OID"));
    }
}
