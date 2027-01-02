//! Port of the upstream `server/hosting.ts`: reads the bundled hosting-guide catalog
//! (`docs/hosting/catalog.json` plus the guide markdown files) and serves summaries and
//! full guides to the UI.
//!
//! Personal `.hosting/` overrides (an upstream add-on) are not ported yet; only the
//! bundled shared catalog is served.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::Manager;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostingGuideSummary {
    pub id: String,
    pub title: String,
    pub description: String,
    pub category: String,
    pub order: i64,
    pub projects: Vec<ProjectRef>,
    pub providers: Vec<String>,
    pub cost: String,
    pub private: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostingCatalog {
    pub guides: Vec<HostingGuideSummary>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostingGuide {
    #[serde(flatten)]
    pub summary: HostingGuideSummary,
    pub content: String,
}

/// A catalog entry plus where its guide file lives (not serialized to the UI).
struct Entry {
    summary: HostingGuideSummary,
    file: String,
    directory: PathBuf,
}

const MAX_BYTES: u64 = 2 * 1024 * 1024;

fn invalid() -> String {
    "Invalid catalog entry".to_string()
}

/// `/^[a-z0-9]+(?:-[a-z0-9]+)*$/` — lowercase alphanumeric segments joined by single dashes.
fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.split('-').all(|part| {
            !part.is_empty() && part.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

fn parse_entry(
    value: &serde_json::Value,
    directory: &Path,
) -> Result<Entry, String> {
    let obj = value.as_object().ok_or_else(invalid)?;
    let required_str = |key: &str| {
        obj.get(key)
            .and_then(|value| value.as_str())
            .filter(|text| !text.is_empty())
            .map(|text| text.to_string())
            .ok_or_else(invalid)
    };

    let id = required_str("id")?;
    if !is_valid_id(&id) {
        return Err(invalid());
    }
    let title = required_str("title")?;
    let description = required_str("description")?;
    let category = required_str("category")?;
    let cost = required_str("cost")?;
    let file = required_str("file")?;
    if !file.to_lowercase().ends_with(".md") {
        return Err(invalid());
    }
    let order = obj
        .get("order")
        .and_then(|value| value.as_f64())
        .filter(|number| number.is_finite())
        .map(|number| number as i64)
        .ok_or_else(invalid)?;

    let providers = obj
        .get("providers")
        .and_then(|value| value.as_array())
        .ok_or_else(invalid)?;
    let mut provider_list = Vec::with_capacity(providers.len());
    for provider in providers {
        provider_list.push(provider.as_str().ok_or_else(invalid)?.to_string());
    }

    let project_values = obj
        .get("projects")
        .and_then(|value| value.as_array())
        .ok_or_else(invalid)?;
    let mut projects = Vec::with_capacity(project_values.len());
    for project in project_values {
        projects.push(ProjectRef {
            id: project.get("id").and_then(|v| v.as_str()).ok_or_else(invalid)?.to_string(),
            name: project
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(invalid)?
                .to_string(),
        });
    }

    Ok(Entry {
        summary: HostingGuideSummary {
            id,
            title,
            description,
            category,
            order,
            projects,
            providers: provider_list,
            cost,
            private: false,
        },
        file,
        directory: directory.to_path_buf(),
    })
}

fn read_guide_text(file: &Path) -> Result<String, String> {
    let metadata = std::fs::metadata(file)
        .map_err(|_| "Guide is too large or is not a file".to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err("Guide is too large or is not a file".to_string());
    }
    std::fs::read_to_string(file).map_err(|error| error.to_string())
}

pub struct HostingStore {
    root: PathBuf,
}

impl HostingStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Resolve the directory holding the catalog. Tries the app's resource dir
    /// (installed builds), the source tree (dev), then next to the executable (portable).
    pub fn locate(app: &tauri::AppHandle) -> Option<PathBuf> {
        if let Ok(resource_dir) = app.path().resource_dir() {
            for sub in ["hosting", "docs/hosting", ""] {
                let candidate = if sub.is_empty() {
                    resource_dir.clone()
                } else {
                    resource_dir.join(sub)
                };
                if candidate.join("catalog.json").is_file() {
                    return Some(candidate);
                }
            }
        }
        // Dev: the source tree relative to this crate (a compile-time path; harmless in
        // production because the resource-dir check above succeeds first there).
        let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/hosting");
        if dev.join("catalog.json").is_file() {
            return Some(dev);
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                for sub in ["hosting", "docs/hosting"] {
                    let candidate = dir.join(sub);
                    if candidate.join("catalog.json").is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    pub fn from_app(app: &tauri::AppHandle) -> Result<Self, String> {
        Self::locate(app)
            .map(Self::new)
            .ok_or_else(|| "Unable to read hosting guides".to_string())
    }

    fn entries(&self) -> Result<Vec<Entry>, String> {
        let raw = std::fs::read_to_string(self.root.join("catalog.json"))
            .map_err(|_| "Unable to read hosting guides".to_string())?;
        let value: serde_json::Value =
            serde_json::from_str(&raw).map_err(|_| "Invalid catalog".to_string())?;
        let array = value.as_array().ok_or("Invalid catalog")?;

        let mut entries = Vec::with_capacity(array.len());
        let mut seen: HashSet<String> = HashSet::new();
        for item in array {
            let entry = parse_entry(item, &self.root)?;
            if !seen.insert(entry.summary.id.clone()) {
                return Err("Invalid catalog entry".to_string());
            }
            entries.push(entry);
        }
        entries.sort_by(|a, b| {
            a.summary
                .order
                .cmp(&b.summary.order)
                .then_with(|| a.summary.title.cmp(&b.summary.title))
        });
        Ok(entries)
    }

    pub fn catalog(&self) -> Result<HostingCatalog, String> {
        Ok(HostingCatalog {
            guides: self.entries()?.into_iter().map(|entry| entry.summary).collect(),
            warnings: Vec::new(),
        })
    }

    pub fn guide(&self, id: &str) -> Result<HostingGuide, String> {
        if !is_valid_id(id) {
            return Err("Hosting guide not found".to_string());
        }
        let entry = self
            .entries()?
            .into_iter()
            .find(|entry| entry.summary.id == id)
            .ok_or("Hosting guide not found")?;
        let content = read_guide_text(&entry.directory.join(&entry.file))?;
        Ok(HostingGuide {
            summary: entry.summary,
            content,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

    fn write_fixture(dir: &Path) {
        std::fs::write(
            dir.join("catalog.json"),
            r#"[
                {"id":"zebra","title":"Zebra","description":"d","category":"c","order":2,"projects":[],"providers":["P"],"cost":"$","file":"zebra.md"},
                {"id":"alpha","title":"Alpha","description":"d","category":"c","order":1,"projects":[{"id":"p1","name":"P1"}],"providers":["P","Q"],"cost":"$","file":"alpha.md"}
            ]"#,
        )
        .unwrap();
        std::fs::write(dir.join("alpha.md"), "# Alpha guide\nalpha body").unwrap();
        std::fs::write(dir.join("zebra.md"), "# Zebra guide\nzebra body").unwrap();
    }

    #[test]
    fn catalog_is_sorted_by_order() {
        let dir = temp_test_dir("hosting-catalog");
        write_fixture(&dir);
        let store = HostingStore::new(dir.clone());
        let catalog = store.catalog().unwrap();
        assert_eq!(catalog.guides.len(), 2);
        assert_eq!(catalog.guides[0].id, "alpha");
        assert_eq!(catalog.guides[1].id, "zebra");
        assert_eq!(catalog.guides[0].projects[0].name, "P1");
        assert_eq!(catalog.guides[0].providers, vec!["P", "Q"]);
        assert!(!catalog.guides[0].private);
        assert!(catalog.warnings.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn guide_reads_content() {
        let dir = temp_test_dir("hosting-guide");
        write_fixture(&dir);
        let store = HostingStore::new(dir.clone());
        let guide = store.guide("alpha").unwrap();
        assert_eq!(guide.summary.id, "alpha");
        assert!(guide.content.contains("alpha body"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_invalid_catalog() {
        let dir = temp_test_dir("hosting-invalid");
        std::fs::write(
            dir.join("catalog.json"),
            r#"[{"id":"Bad ID","title":"t","description":"d","category":"c","order":1,"projects":[],"providers":[],"cost":"$","file":"x.md"}]"#,
        )
        .unwrap();
        assert!(HostingStore::new(dir.clone()).catalog().is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn duplicate_ids_are_rejected() {
        let dir = temp_test_dir("hosting-dup");
        std::fs::write(
            dir.join("catalog.json"),
            r#"[
                {"id":"same","title":"a","description":"d","category":"c","order":1,"projects":[],"providers":[],"cost":"$","file":"a.md"},
                {"id":"same","title":"b","description":"d","category":"c","order":2,"projects":[],"providers":[],"cost":"$","file":"b.md"}
            ]"#,
        )
        .unwrap();
        assert!(HostingStore::new(dir.clone()).catalog().is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_guide_is_err() {
        let dir = temp_test_dir("hosting-unknown");
        write_fixture(&dir);
        let store = HostingStore::new(dir.clone());
        assert!(store.guide("nope").is_err());
        assert!(store.guide("Bad ID").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn id_validation() {
        assert!(is_valid_id("vercel-static"));
        assert!(is_valid_id("a"));
        assert!(is_valid_id("x9-y8"));
        assert!(!is_valid_id("Bad ID"));
        assert!(!is_valid_id("-lead"));
        assert!(!is_valid_id("trail-"));
        assert!(!is_valid_id("a--b"));
        assert!(!is_valid_id(""));
    }

    #[test]
    fn guide_serializes_flat_camel_case() {
        let guide = HostingGuide {
            summary: HostingGuideSummary {
                id: "x".to_string(),
                title: "T".to_string(),
                description: "d".to_string(),
                category: "c".to_string(),
                order: 1,
                projects: vec![],
                providers: vec![],
                cost: "$".to_string(),
                private: false,
            },
            content: "body".to_string(),
        };
        let json = serde_json::to_value(&guide).unwrap();
        assert_eq!(json["id"], "x");
        assert_eq!(json["content"], "body");
        assert_eq!(json["private"], false);
        assert!(json.get("summary").is_none());
    }
}