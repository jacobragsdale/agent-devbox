//! Project templates an app starts from.
//!
//! Layout: `<dir>/<name>/template.toml` (`id`, `version`, `description`, `frozen`,
//! `managed`), the project files under `<dir>/<name>/project/`, and documentation for the
//! builder's agent under `<dir>/<name>/reference/`. Templates are keyed by `(id, version)`, so
//! several versions of one template can sit side by side and an older app keeps validating
//! against its own version while that version is on disk.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use agent_devbox_protocol::{is_valid_project_path, FrozenFile, SAVE_IGNORED_DIRS};
use agent_devbox_source::validate::sha256_hex;
use agent_devbox_source::CommitFile;
use anyhow::{bail, Context};
use serde::Deserialize;

pub const TEMPLATE_MANIFEST: &str = "template.toml";
pub const TEMPLATE_PROJECT_DIR: &str = "project";
pub const TEMPLATE_REFERENCE_DIR: &str = "reference";
/// Template used when a create request names none.
pub const DEFAULT_TEMPLATE: &str = "dashboard";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    id: String,
    version: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    frozen: Vec<String>,
    #[serde(default)]
    managed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateFile {
    pub path: String,
    pub executable: bool,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    pub id: String,
    pub version: String,
    pub description: String,
    /// Frozen dependency files with the SHA-256 of their bytes on disk. Computed once per
    /// template version, never per app.
    pub frozen: Vec<FrozenFile>,
    /// Every path the platform keeps, the frozen files included, sorted. A builder's folder
    /// does not hold them.
    pub managed: Vec<String>,
    pub files: Vec<TemplateFile>,
    /// Documentation shown beside the app's files. Paths are relative to `reference/`.
    pub reference: Vec<TemplateFile>,
}

/// Values substituted for `{{app_name}}`, `{{app_slug}}` and `{{app_purpose}}`.
#[derive(Debug, Clone, Copy)]
pub struct TemplateVars<'a> {
    pub name: &'a str,
    pub slug: &'a str,
    pub purpose: &'a str,
}

impl Template {
    pub fn frozen_paths(&self) -> Vec<String> {
        self.frozen.iter().map(|f| f.path.clone()).collect()
    }

    fn is_frozen(&self, path: &str) -> bool {
        self.frozen.iter().any(|f| f.path == path)
    }

    /// The project tree for a new app. Frozen files and files that are not UTF-8 are
    /// copied byte for byte. In `.json` and `.toml` files the values are escaped as
    /// string contents, so a quote in a purpose cannot break a manifest.
    pub fn render(&self, vars: TemplateVars<'_>) -> Vec<CommitFile> {
        self.files
            .iter()
            .map(|file| {
                let content = match std::str::from_utf8(&file.content) {
                    Ok(text) if !self.is_frozen(&file.path) => {
                        let escape = file.path.ends_with(".json") || file.path.ends_with(".toml");
                        substitute(text, vars, escape).into_bytes()
                    }
                    _ => file.content.clone(),
                };
                CommitFile {
                    path: file.path.clone(),
                    executable: file.executable,
                    content,
                }
            })
            .collect()
    }
}

fn escape_string_contents(value: &str) -> String {
    let quoted = serde_json::to_string(value).unwrap_or_default();
    quoted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or_default()
        .to_string()
}

fn substitute(text: &str, vars: TemplateVars<'_>, escape: bool) -> String {
    let value = |raw: &str| {
        if escape {
            escape_string_contents(raw)
        } else {
            raw.to_string()
        }
    };
    text.replace("{{app_name}}", &value(vars.name))
        .replace("{{app_slug}}", &value(vars.slug))
        .replace("{{app_purpose}}", &value(vars.purpose))
}

/// Orders versions by dot-separated parts, numerically where both parts are numbers.
fn version_key(version: &str) -> Vec<(u64, String)> {
    version
        .split(['.', '-', '+'])
        .map(|part| match part.parse::<u64>() {
            Ok(n) => (n, String::new()),
            Err(_) => (0, part.to_string()),
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct TemplateSet {
    templates: BTreeMap<(String, String), Arc<Template>>,
    /// Why no app can be created, when nothing was loaded.
    problem: Option<String>,
}

impl TemplateSet {
    pub fn empty(problem: impl Into<String>) -> Self {
        Self {
            templates: BTreeMap::new(),
            problem: Some(problem.into()),
        }
    }

    pub fn from_templates(templates: impl IntoIterator<Item = Template>) -> Self {
        let mut set = Self::default();
        for t in templates {
            set.templates
                .insert((t.id.clone(), t.version.clone()), Arc::new(t));
        }
        set
    }

    /// Loads every template under `dir`. A missing directory gives an empty set, so a
    /// server that never creates an app needs none; a malformed template is an error.
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        if !dir.is_dir() {
            return Ok(Self::empty(format!(
                "no templates are installed (templates directory `{}` not found)",
                dir.display()
            )));
        }
        let mut templates = BTreeMap::new();
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .with_context(|| format!("reading templates directory `{}`", dir.display()))?
            .collect::<Result<_, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let root = entry.path();
            if !root.join(TEMPLATE_MANIFEST).is_file() {
                continue;
            }
            let template = load_one(&root)
                .with_context(|| format!("loading template `{}`", root.display()))?;
            let key = (template.id.clone(), template.version.clone());
            if templates.contains_key(&key) {
                bail!(
                    "template `{}` version `{}` is defined twice",
                    template.id,
                    template.version
                );
            }
            templates.insert(key, Arc::new(template));
        }
        let problem = templates.is_empty().then(|| {
            format!(
                "no templates are installed (none found under `{}`)",
                dir.display()
            )
        });
        Ok(Self { templates, problem })
    }

    pub fn is_empty(&self) -> bool {
        self.templates.is_empty()
    }

    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    pub fn get(&self, id: &str, version: &str) -> Option<Arc<Template>> {
        self.templates
            .get(&(id.to_string(), version.to_string()))
            .cloned()
    }

    /// The newest loaded version of `id`.
    pub fn latest(&self, id: &str) -> Option<Arc<Template>> {
        self.templates
            .values()
            .filter(|t| t.id == id)
            .max_by(|a, b| version_key(&a.version).cmp(&version_key(&b.version)))
            .cloned()
    }

    pub fn list(&self) -> impl Iterator<Item = &Arc<Template>> {
        self.templates.values()
    }
}

fn load_one(root: &Path) -> anyhow::Result<Template> {
    let raw = std::fs::read_to_string(root.join(TEMPLATE_MANIFEST))?;
    let manifest: Manifest = toml::from_str(&raw)?;
    if manifest.id.trim().is_empty() || manifest.version.trim().is_empty() {
        bail!("`id` and `version` are required");
    }
    let project = root.join(TEMPLATE_PROJECT_DIR);
    if !project.is_dir() {
        bail!("missing `{TEMPLATE_PROJECT_DIR}/` directory");
    }
    let files = read_tree(&project)?;
    let reference = root.join(TEMPLATE_REFERENCE_DIR);
    let reference = if reference.is_dir() {
        read_tree(&reference)?
    } else {
        Vec::new()
    };
    let mut frozen = Vec::new();
    for path in &manifest.frozen {
        let file = files
            .iter()
            .find(|f| &f.path == path)
            .ok_or_else(|| anyhow::anyhow!("frozen file `{path}` is not in the project"))?;
        frozen.push(FrozenFile {
            path: path.clone(),
            sha256: sha256_hex(&file.content),
        });
    }
    if let Some(path) = manifest
        .managed
        .iter()
        .find(|path| !files.iter().any(|f| &f.path == *path))
    {
        bail!("managed file `{path}` is not in the project");
    }
    let mut managed = manifest.managed;
    managed.extend(manifest.frozen);
    managed.sort();
    managed.dedup();
    Ok(Template {
        id: manifest.id,
        version: manifest.version,
        description: manifest.description,
        frozen,
        managed,
        files,
        reference,
    })
}

/// Every plain file under `root`, sorted by path.
fn read_tree(root: &Path) -> anyhow::Result<Vec<TemplateFile>> {
    let mut files = Vec::new();
    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            !(e.depth() > 0
                && e.file_type().is_dir()
                && e.file_name()
                    .to_str()
                    .is_some_and(|n| SAVE_IGNORED_DIRS.contains(&n)))
        });
    for entry in walker {
        let entry = entry?;
        let ft = entry.file_type();
        if ft.is_dir() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)?
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if ft.is_symlink() {
            bail!("`{rel}` is a symbolic link; templates hold plain files only");
        }
        if !is_valid_project_path(&rel) {
            bail!("`{rel}` is not a valid project path");
        }
        let content = std::fs::read(entry.path())?;
        files.push(TemplateFile {
            executable: is_executable(&entry.metadata()?),
            path: rel,
            content,
        });
    }
    Ok(files)
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_numerically() {
        let set = TemplateSet::from_templates(["1.9.0", "1.10.0", "1.2.0"].map(|v| Template {
            id: "dashboard".into(),
            version: v.into(),
            description: String::new(),
            frozen: vec![],
            managed: vec![],
            files: vec![],
            reference: vec![],
        }));
        assert_eq!(set.latest("dashboard").unwrap().version, "1.10.0");
        assert!(set.latest("other").is_none());
    }

    #[test]
    fn manifests_get_escaped_values_and_frozen_files_stay_byte_identical() {
        let t = Template {
            id: "t".into(),
            version: "1".into(),
            description: String::new(),
            frozen: vec![FrozenFile {
                path: "lock.json".into(),
                sha256: sha256_hex(b"{{app_name}}"),
            }],
            managed: vec!["lock.json".into()],
            reference: vec![],
            files: vec![
                TemplateFile {
                    path: "package.json".into(),
                    executable: false,
                    content: br#"{"name": "{{app_slug}}", "description": "{{app_purpose}}"}"#
                        .to_vec(),
                },
                TemplateFile {
                    path: "lock.json".into(),
                    executable: false,
                    content: b"{{app_name}}".to_vec(),
                },
                TemplateFile {
                    path: "PROJECT.md".into(),
                    executable: false,
                    content: b"# {{app_name}}\n{{app_purpose}}\n".to_vec(),
                },
            ],
        };
        let out = t.render(TemplateVars {
            name: "Ops \"board\"",
            slug: "ops-board",
            purpose: "Track \"milestones\"",
        });
        let text = |p: &str| {
            String::from_utf8(out.iter().find(|f| f.path == p).unwrap().content.clone()).unwrap()
        };
        let pkg: serde_json::Value = serde_json::from_str(&text("package.json")).unwrap();
        assert_eq!(pkg["description"], "Track \"milestones\"");
        assert_eq!(text("lock.json"), "{{app_name}}");
        assert_eq!(
            text("PROJECT.md"),
            "# Ops \"board\"\nTrack \"milestones\"\n"
        );
    }
}
