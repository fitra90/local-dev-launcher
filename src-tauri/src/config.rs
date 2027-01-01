//! Port of the upstream `server/config.ts`: hub config parsing and `~` expansion.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ActivityConfig {
    /// Extra emails that count as yours, e.g. an old address or a GitHub noreply address.
    pub author_emails: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProjectOverride {
    pub name: Option<String>,
    pub description: Option<String>,
    pub hidden: Option<bool>,
    /// Replaces the bucket this project is counted in by the commits-by-stack chart.
    pub stack_category: Option<String>,
    pub services: Option<Vec<crate::types::ServiceDef>>,
    pub setup: Option<Vec<crate::types::SetupStep>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HubConfig {
    pub roots: Vec<String>,
    /// Repo or folder paths relative to a root that should not be listed.
    pub ignore: Vec<String>,
    /// Keyed by repo path relative to its root, e.g. "misc/auth-api".
    pub projects: HashMap<String, ProjectOverride>,
    pub activity: ActivityConfig,
}

impl HubConfig {
    /// Same fallback as upstream: scan `~/GitHub` when no config file is readable.
    fn with_upstream_default_roots() -> Self {
        Self {
            roots: vec![expand_home("~/GitHub")],
            ..Self::default()
        }
    }
}

/// `~` and `~/...` expand to the user's home directory; everything else is used as-is.
pub fn expand_home(path: &str) -> String {
    if path == "~" || path.starts_with("~/") {
        if let Some(home) = home_dir() {
            return format!("{}{}", home.display(), &path[1..]);
        }
    }
    path.to_string()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Reads the config at `path`; a missing or malformed file falls back to defaults,
/// mirroring upstream's behaviour of never crashing the app over bad JSON.
pub fn load(path: &Path) -> HubConfig {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(_) => return HubConfig::with_upstream_default_roots(),
    };
    match serde_json::from_str::<HubConfig>(&raw) {
        Ok(mut config) => {
            config.roots = config.roots.iter().map(|root| expand_home(root)).collect();
            config
        }
        Err(error) => {
            eprintln!(
                "[local-dev-launcher] could not parse {}: {error}",
                path.display()
            );
            HubConfig::with_upstream_default_roots()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

    #[test]
    fn expands_tilde_prefixes() {
        let home = home_dir().expect("home dir");
        assert_eq!(expand_home("~/GitHub"), format!("{}{}", home.display(), "/GitHub"));
        assert_eq!(expand_home("~"), home.display().to_string());
        assert_eq!(expand_home("F:/PROJECTS"), "F:/PROJECTS");
    }

    #[test]
    fn parses_config_file() {
        let dir = temp_test_dir("config-parse");
        let path = dir.join("hub.local.json");
        std::fs::write(
            &path,
            r#"{"roots": ["F:/PROJECTS"], "ignore": ["secret"], "projects": {"x/y": {"hidden": true}}}"#,
        )
        .unwrap();
        let config = load(&path);
        assert_eq!(config.roots, vec!["F:/PROJECTS".to_string()]);
        assert_eq!(config.ignore, vec!["secret".to_string()]);
        assert_eq!(config.projects["x/y"].hidden, Some(true));
        fs_remove(&dir);
    }

    #[test]
    fn missing_or_broken_file_falls_back_to_defaults() {
        let dir = temp_test_dir("config-fallback");
        let config = load(&dir.join("nope.json"));
        assert_eq!(config.roots.len(), 1);
        assert!(config.roots[0].ends_with("GitHub"));

        let broken = dir.join("broken.json");
        std::fs::write(&broken, "{ not json").unwrap();
        let config = load(&broken);
        assert_eq!(config.roots.len(), 1);
        fs_remove(&dir);
    }

    fn fs_remove(dir: &Path) {
        std::fs::remove_dir_all(dir).ok();
    }
}