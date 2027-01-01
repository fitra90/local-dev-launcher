//! Port of the upstream `server/discovery.ts`: finds git repos under the configured roots.
//! Relative paths use forward slashes so project ids stay stable across platforms
//! (upstream leaks `\` into ids on Windows).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::HubConfig;

const MAX_DEPTH: usize = 4;
const SKIP_DIRS: [&str; 7] = [
    "node_modules",
    "dist",
    "build",
    "out",
    "venv",
    "__pycache__",
    "target",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Repo {
    pub id: String,
    pub name: String,
    pub rel_path: String,
    pub group: String,
    pub path: PathBuf,
}

/// `nested/repo2` -> `nested--repo2`, matching upstream `toProjectId`.
fn to_project_id(rel_path: &str) -> String {
    rel_path.replace('/', "--")
}

fn group_of(rel_path: &str) -> String {
    rel_path
        .rsplit_once('/')
        .map(|(group, _)| group.to_string())
        .unwrap_or_default()
}

fn walk(dir: &Path, rel: &str, depth: usize, ignore: &[String], out: &mut Vec<Repo>) {
    if !rel.is_empty() && ignore.iter().any(|entry| entry == rel) {
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut is_repo = false;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else { continue };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            is_repo = true;
            break;
        }
        if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        candidates.push(entry.path());
    }

    // Descent stops at the first `.git` directory, so nested worktrees never show up.
    if is_repo {
        if !rel.is_empty() {
            out.push(Repo {
                id: to_project_id(rel),
                name: dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| rel.to_string()),
                rel_path: rel.to_string(),
                group: group_of(rel),
                path: dir.to_path_buf(),
            });
        }
        return;
    }
    if depth >= MAX_DEPTH {
        return;
    }
    for child in candidates {
        let name = child
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let child_rel = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        walk(&child, &child_rel, depth + 1, ignore, out);
    }
}

/// Finds git repos under `root`, sorted by relative path.
pub fn find_repos(root: &Path, ignore: &[String]) -> Vec<Repo> {
    let mut repos = Vec::new();
    walk(root, "", 0, ignore, &mut repos);
    repos.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    repos
}

pub fn find_all_repos(config: &HubConfig) -> Vec<Repo> {
    config
        .roots
        .iter()
        .map(|root| find_repos(Path::new(root), &config.ignore))
        .flatten()
        .filter(|repo| {
            config
                .projects
                .get(&repo.rel_path)
                .and_then(|project| project.hidden)
                != Some(true)
        })
        .collect()
}

/// Port of upstream `detectStack`: guesses the stack from package.json files one level deep,
/// tsconfig presence, Python requirement files, and compose files.
pub fn detect_stack(dir: &Path) -> Vec<String> {
    let mut dirs = vec![dir.to_path_buf()];
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            dirs.push(entry.path());
        }
    }

    let mut deps: HashSet<String> = HashSet::new();
    let mut has_typescript = false;
    let mut python = String::new();
    let mut has_python = false;
    for dir in &dirs {
        if let Ok(raw) = fs::read_to_string(dir.join("package.json")) {
            if let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw) {
                for key in ["dependencies", "devDependencies"] {
                    if let Some(map) = pkg.get(key).and_then(|value| value.as_object()) {
                        deps.extend(map.keys().cloned());
                    }
                }
            }
        }
        if dir.join("tsconfig.json").is_file() {
            has_typescript = true;
        }
        for file in ["pyproject.toml", "requirements.txt", "requirements-dev.txt"] {
            if let Ok(text) = fs::read_to_string(dir.join(file)) {
                has_python = true;
                python.push_str(&text.to_lowercase());
            }
        }
    }

    let has = |name: &str| deps.contains(name);
    let mut stack: Vec<&str> = Vec::new();
    if has("next") {
        stack.push("Next.js");
    }
    if has("vite") {
        stack.push("Vite");
    }
    if has("react") {
        stack.push("React");
    }
    if has("tailwindcss") {
        stack.push("Tailwind");
    }
    if has_typescript || has("typescript") {
        stack.push("TypeScript");
    }
    if python.contains("fastapi") {
        stack.push("FastAPI");
    }
    if python.contains("django") {
        stack.push("Django");
    }
    if python.contains("flask") {
        stack.push("Flask");
    }
    if has_python {
        stack.push("Python");
    }
    if !deps.is_empty() && !has("next") && !has("vite") {
        stack.push("Node");
    }
    if ["docker-compose.yml", "docker-compose.yaml", "compose.yaml", "compose.yml"]
        .iter()
        .any(|file| dir.join(file).is_file())
    {
        stack.push("Docker");
    }
    stack.into_iter().map(|item| item.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

    fn mkdir(path: &Path) {
        fs::create_dir_all(path).unwrap();
    }

    #[test]
    fn finds_repos_with_normalized_ids() {
        let root = temp_test_dir("discovery-find");
        mkdir(&root.join("repo1/.git"));
        mkdir(&root.join("nested/repo2/.git"));
        mkdir(&root.join(".hidden/.git"));
        mkdir(&root.join("node_modules/pkg/.git"));
        mkdir(&root.join("skipped/.git"));

        let repos = find_repos(&root, &["skipped".to_string()]);
        let rels: Vec<&str> = repos.iter().map(|repo| repo.rel_path.as_str()).collect();
        assert_eq!(rels, vec!["nested/repo2", "repo1"]);

        let nested = repos
            .iter()
            .find(|repo| repo.rel_path == "nested/repo2")
            .unwrap();
        assert_eq!(nested.id, "nested--repo2");
        assert_eq!(nested.group, "nested");
        assert_eq!(nested.name, "repo2");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn git_file_means_worktree_not_repo() {
        let root = temp_test_dir("discovery-worktree");
        mkdir(&root.join("wt"));
        fs::write(root.join("wt/.git"), "gitdir: ../real/.git/worktrees/wt").unwrap();
        assert!(find_repos(&root, &[]).is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn respects_depth_limit() {
        let root = temp_test_dir("discovery-depth");
        mkdir(&root.join("a/b/c/d/.git")); // depth 4: found
        mkdir(&root.join("x/y/z/w/v/.git")); // depth 5: past MAX_DEPTH
        let repos = find_repos(&root, &[]);
        let rels: Vec<&str> = repos.iter().map(|repo| repo.rel_path.as_str()).collect();
        assert!(rels.contains(&"a/b/c/d"));
        assert!(!rels.iter().any(|rel| rel.starts_with("x/")));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn detects_stack_from_package_json() {
        let dir = temp_test_dir("discovery-stack");
        fs::write(
            dir.join("package.json"),
            r#"{"dependencies": {"next": "^15", "react": "^19"}, "devDependencies": {"tailwindcss": "^4"}}"#,
        )
        .unwrap();
        fs::write(dir.join("tsconfig.json"), "{}").unwrap();
        let stack = detect_stack(&dir);
        assert!(stack.contains(&"Next.js".to_string()));
        assert!(stack.contains(&"React".to_string()));
        assert!(stack.contains(&"Tailwind".to_string()));
        assert!(stack.contains(&"TypeScript".to_string()));
        // A Next.js project is not additionally counted as plain Node.
        assert!(!stack.contains(&"Node".to_string()));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn hidden_projects_are_filtered() {
        let root = temp_test_dir("discovery-hidden");
        mkdir(&root.join("shown/.git"));
        mkdir(&root.join("secret/.git"));
        let mut config = HubConfig::default();
        config.roots = vec![root.display().to_string()];
        config.projects.insert(
            "secret".to_string(),
            crate::config::ProjectOverride {
                hidden: Some(true),
                ..Default::default()
            },
        );
        let repos = find_all_repos(&config);
        let ids: Vec<&str> = repos.iter().map(|repo| repo.id.as_str()).collect();
        assert_eq!(ids, vec!["shown"]);
        fs::remove_dir_all(&root).ok();
    }
}