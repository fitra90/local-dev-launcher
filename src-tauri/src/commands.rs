//! Tauri commands replacing the upstream HTTP API (`server/app.ts`). Each command mirrors
//! one `api.ts` method; the frontend calls them with `invoke` instead of `fetch`, and run
//! state / logs arrive as Tauri events ("run", "run-log", "fetch") instead of SSE.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use base64::Engine;
use serde::Serialize;
use tauri::{Emitter, Manager, State};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::activity::ActivityIndex;
use crate::changes;
use crate::config::{self, HubConfig, ProjectOverride};
use crate::discovery::{self, Repo};
use crate::fetcher::Fetcher;
use crate::git;
use crate::hosting::{HostingCatalog, HostingGuide, HostingStore};
use crate::ports;
use crate::processes::{EventSink, ProcessManager, StartSpec, is_active};
use crate::security::safe_join;
use crate::services;
use crate::types::{
    ActivityScope, ActivitySummary, BranchList, ChangedFile, CommitInfo, DayCommit, FileDiff,
    GraphData, GitInfo, HubMeta, LogLine, OpenCapabilities, OpenTarget, ProjectDetail,
    ProjectSummary, RunInfo, RunKind, RunStatus, SetupStep, UncommittedCheckout, WorktreeInfo,
    WorktreeRef,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_DOC_BYTES: u64 = 2 * 1024 * 1024;

const IMAGE_TYPES: [(&str, &str); 8] = [
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".avif", "image/avif"),
    (".svg", "image/svg+xml"),
    (".ico", "image/x-icon"),
];

/// Everything the commands share; managed as Tauri state.
pub struct AppState {
    pub config_path: PathBuf,
    pub processes: Arc<ProcessManager>,
    pub fetcher: Arc<Fetcher>,
    pub activity: Arc<ActivityIndex>,
}

/// Forwards process events to the webview as Tauri events.
pub struct TauriSink(pub tauri::AppHandle);

impl EventSink for TauriSink {
    fn run_changed(&self, info: &RunInfo) {
        let _ = self.0.emit("run", info);
    }
    fn log_lines(&self, run_id: &str, lines: Vec<LogLine>) {
        let _ = self.0.emit(
            "run-log",
            serde_json::json!({ "runId": run_id, "lines": lines }),
        );
    }
}

/// Config lookup order: `HUB_CONFIG` env var, then `hub.local.json` next to the exe
/// (the portable-app case), then the per-user app config dir, then a relative default.
pub(crate) fn resolve_config_path(app: &tauri::AppHandle) -> PathBuf {
    if let Ok(path) = std::env::var("HUB_CONFIG") {
        return PathBuf::from(path);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("hub.local.json");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if let Ok(dir) = app.path().app_config_dir() {
        return dir.join("hub.local.json");
    }
    PathBuf::from("hub.local.json")
}

fn config_of(state: &AppState) -> HubConfig {
    config::load(&state.config_path)
}

fn require_repo(config: &HubConfig, id: &str) -> Result<Repo, String> {
    discovery::find_all_repos(config)
        .into_iter()
        .find(|repo| repo.id == id)
        .ok_or_else(|| format!("Unknown project \"{id}\""))
}

fn resolve_worktree(repo: &Repo, worktree: Option<&str>) -> Result<WorktreeRef, String> {
    let worktrees = git::list_worktrees(&repo.path);
    worktrees
        .iter()
        .find(|wt| match worktree {
            Some(path) => wt.path == path,
            None => wt.is_main,
        })
        .cloned()
        .ok_or_else(|| "Unknown worktree for this project".to_string())
}

fn activity_repos(config: &HubConfig, project: Option<&str>) -> Vec<Repo> {
    let repos = discovery::find_all_repos(config);
    match project {
        Some(id) => repos.into_iter().filter(|repo| repo.id == id).collect(),
        None => repos,
    }
}

// --- result shapes ----------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocFile {
    pub path: String,
    pub content: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunList {
    pub runs: Vec<RunInfo>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoppedList {
    pub stopped: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepsList {
    pub steps: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovedList {
    pub removed: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OkResult {
    pub ok: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadResult {
    pub head: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchResult {
    pub fetched_at: Option<i64>,
    pub failed: Vec<String>,
}

fn ok() -> OkResult {
    OkResult { ok: true }
}

// --- project listing --------------------------------------------------------

#[tauri::command]
pub async fn get_meta(state: State<'_, AppState>) -> Result<HubMeta, String> {
    let config = config_of(&state);
    Ok(HubMeta {
        home: std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default(),
        roots: config.roots,
        config_path: state.config_path.display().to_string(),
        can: capabilities(),
        fetch: state.fetcher.current(),
    })
}

#[tauri::command]
pub async fn list_projects(state: State<'_, AppState>) -> Result<Vec<ProjectSummary>, String> {
    let config = config_of(&state);
    let processes = state.processes.clone();
    tauri::async_runtime::spawn_blocking(move || {
        discovery::find_all_repos(&config)
            .iter()
            .map(|repo| build_summary(repo, &config, &processes))
            .collect::<Result<Vec<_>, String>>()
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn get_project(state: State<'_, AppState>, id: String) -> Result<ProjectDetail, String> {
    let config = config_of(&state);
    let processes = state.processes.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let summary = build_summary(&repo, &config, &processes)?;
        let override_ = config.projects.get(&repo.rel_path);
        let worktrees: Vec<WorktreeInfo> = summary
            .worktrees
            .iter()
            .map(|wt| {
                let path = Path::new(&wt.path);
                let worktree_services = services::resolve_services(path, override_);
                let setup = services::resolve_setup(path, override_);
                let missing = services::missing_setup(path, &setup);
                let installed = services::installed_paths(path, &setup);
                WorktreeInfo {
                    path: wt.path.clone(),
                    is_main: wt.is_main,
                    branch: wt.branch.clone(),
                    git: git::get_git_info(path),
                    services: worktree_services,
                    setup,
                    missing,
                    installed,
                    docs: list_docs(path),
                    runs: processes.list(Some(&repo.id), Some(&wt.path)),
                }
            })
            .collect();
        Ok(ProjectDetail {
            id: summary.id,
            name: summary.name,
            rel_path: summary.rel_path,
            group: summary.group,
            path: summary.path,
            description: summary.description,
            stack: summary.stack,
            github_url: summary.github_url,
            git: summary.git,
            worktrees,
            service_names: summary.service_names,
            has_page: summary.has_page,
            needs_install: summary.needs_install,
            uncommitted: summary.uncommitted,
            attention: summary.attention,
            stack_category: summary.stack_category,
            runs: summary.runs,
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

fn build_summary(
    repo: &Repo,
    config: &HubConfig,
    processes: &ProcessManager,
) -> Result<ProjectSummary, String> {
    let override_ = config.projects.get(&repo.rel_path);
    let git_info = git::get_git_info(&repo.path);
    let github_url = git::get_remote_url(&repo.path);
    let worktrees = git::list_worktrees(&repo.path);
    let services = services::resolve_services(&repo.path, override_);
    let setup = services::resolve_setup(&repo.path, override_);
    // The main worktree shares the repo's git info; others are probed individually.
    let infos: Vec<GitInfo> = worktrees
        .iter()
        .map(|wt| {
            if wt.is_main {
                git_info.clone()
            } else {
                git::get_git_info(Path::new(&wt.path))
            }
        })
        .collect();
    let uncommitted: Vec<UncommittedCheckout> = worktrees
        .iter()
        .zip(infos.iter())
        .filter(|(_, info)| info.dirty > 0)
        .map(|(wt, info)| UncommittedCheckout {
            path: wt.path.clone(),
            is_main: wt.is_main,
            branch: wt.branch.clone(),
            dirty: info.dirty,
        })
        .collect();
    let stack = discovery::detect_stack(&repo.path);
    let attention = git::attention_items(&repo.path, &worktrees, &infos);
    let category = override_
        .and_then(|project| project.stack_category.clone())
        .unwrap_or_else(|| stack_category(&stack).to_string());
    Ok(ProjectSummary {
        id: repo.id.clone(),
        name: override_
            .and_then(|project| project.name.clone())
            .unwrap_or_else(|| repo.name.clone()),
        rel_path: repo.rel_path.clone(),
        group: repo.group.clone(),
        path: repo.path.display().to_string(),
        description: describe(&repo.path, override_),
        stack,
        github_url,
        git: git_info,
        worktrees,
        service_names: services.iter().map(|service| service.name.clone()).collect(),
        has_page: services
            .iter()
            .any(|service| service.open == Some(true) || service.url.is_some()),
        needs_install: !services::missing_setup(&repo.path, &setup).is_empty(),
        uncommitted,
        attention,
        stack_category: category,
        runs: processes.list(Some(&repo.id), None),
    })
}

fn describe(dir: &Path, override_: Option<&ProjectOverride>) -> Option<String> {
    if let Some(description) = override_.and_then(|project| project.description.clone()) {
        return Some(description);
    }
    if let Ok(raw) = std::fs::read_to_string(dir.join("package.json")) {
        if let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(description) =
                pkg.get("description").and_then(|value| value.as_str()).filter(|d| !d.is_empty())
            {
                return Some(description.to_string());
            }
        }
    }
    readme_summary(
        &std::fs::read_to_string(dir.join("README.md")).unwrap_or_default(),
    )
}

/// First prose paragraph of a README, skipping headings, badges, HTML, code and diagrams.
fn readme_summary(markdown: &str) -> Option<String> {
    let mut stripped = String::new();
    let mut in_fence = false;
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            stripped.push_str(line);
            stripped.push('\n');
        }
    }
    for paragraph in stripped.split("\n\n") {
        let text = paragraph.trim();
        if text.is_empty() || is_skippable_line(text) {
            continue;
        }
        let plain = strip_markdown(text);
        if plain.chars().count() < 20 {
            continue;
        }
        return Some(if plain.chars().count() > 240 {
            let truncated: String = plain.chars().take(237).collect();
            format!("{}…", truncated.trim_end())
        } else {
            plain
        });
    }
    None
}

fn is_skippable_line(line: &str) -> bool {
    line.starts_with('#')
        || line.starts_with('<')
        || line.starts_with("![")
        || line.starts_with("[![")
        || line.starts_with('>')
        || line.starts_with('|')
        || line.starts_with("---")
        || line.starts_with("- ")
        || line.starts_with("* ")
        || line.starts_with("+ ")
        || is_numbered_line(line)
}

fn is_numbered_line(line: &str) -> bool {
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && line[digits..].starts_with(". ")
}

fn strip_markdown(text: &str) -> String {
    let mut out = text.to_string();
    // Remove images ![alt](url).
    loop {
        let Some(start) = out.find("![") else { break };
        let Some(close_bracket) = out[start..].find(']') else { break };
        let after_bracket = start + close_bracket + 1;
        let Some(close_paren) = out[after_bracket..].find(')') else { break };
        out.drain(start..after_bracket + close_paren + 1);
    }
    // Unwrap links [text](url) to their text.
    loop {
        let Some(start) = out.find('[') else { break };
        let Some(close_bracket) = out[start..].find(']') else { break };
        let inner_start = start + 1;
        let after_bracket = start + close_bracket + 1;
        let Some(close_paren) = out[after_bracket..].find(')') else { break };
        let inner = out[inner_start..start + close_bracket].to_string();
        out.drain(start..after_bracket + close_paren + 1);
        out.insert_str(start, &inner);
    }
    out.retain(|c| !matches!(c, '*' | '_' | '`'));
    out
}

/// One bucket per project, e.g. "Next.js" or "Full-stack (Python + JS)".
fn stack_category(stack: &[String]) -> &'static str {
    let has = |name: &str| stack.iter().any(|item| item == name);
    let python = has("Python");
    let js = ["Next.js", "Vite", "React", "Node", "TypeScript"]
        .iter()
        .any(|name| has(name));
    if python && js {
        "Full-stack (Python + JS)"
    } else if has("Next.js") {
        "Next.js"
    } else if has("Vite") {
        if has("React") {
            "Vite + React"
        } else {
            "Vite"
        }
    } else if python {
        "Python"
    } else if js {
        "Node"
    } else {
        "Other"
    }
}

fn is_markdown(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_lowercase().as_str(),
                "md" | "mdx" | "markdown"
            )
        })
        .unwrap_or(false)
}

fn skip_dir(name: &str) -> bool {
    name.starts_with('.')
        || [
            "node_modules",
            "dist",
            "build",
            "out",
            "venv",
            "__pycache__",
            "target",
        ]
        .contains(&name)
}

/// README first, then other top-level docs, then docs/**, then READMEs one level down.
fn list_docs(dir: &Path) -> Vec<String> {
    let mut docs: Vec<String> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return docs;
    };
    let mut top: Vec<(u8, String)> = Vec::new();
    let mut nested: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_file() {
            if is_markdown(&name) {
                let rank = if name.to_lowercase().starts_with("readme.") {
                    0
                } else {
                    1
                };
                top.push((rank, name));
            }
        } else if file_type.is_dir() && name != "docs" && !skip_dir(&name) {
            let rel = format!("{name}/README.md");
            if dir.join(&rel).is_file() {
                nested.push(rel);
            }
        }
    }
    top.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    docs.extend(top.into_iter().map(|(_, name)| name));
    let mut docs_dir: Vec<String> = Vec::new();
    walk_docs(dir, "docs", 1, &mut docs_dir);
    docs.extend(docs_dir);
    nested.sort();
    docs.extend(nested);
    docs
}

fn walk_docs(dir: &Path, rel: &str, depth: usize, docs: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir.join(rel)) else {
        return;
    };
    let mut files: Vec<String> = Vec::new();
    let mut subdirs: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_file() {
            if is_markdown(&name) {
                files.push(format!("{rel}/{name}"));
            }
        } else if file_type.is_dir() && depth < 3 && !name.starts_with('.') {
            subdirs.push(format!("{rel}/{name}"));
        }
    }
    files.sort();
    docs.extend(files);
    for sub in subdirs {
        walk_docs(dir, &sub, depth + 1, docs);
    }
}

// --- docs and images --------------------------------------------------------

#[tauri::command]
pub async fn read_doc(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    path: String,
) -> Result<DocFile, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        if !is_markdown(&path) {
            return Err("Only markdown files can be read".to_string());
        }
        let file = safe_join(Path::new(&wt.path), &path)?;
        let metadata = std::fs::metadata(&file).map_err(|_| "File not found".to_string())?;
        if metadata.len() > MAX_DOC_BYTES {
            return Err("File is too large to render".to_string());
        }
        let content = std::fs::read_to_string(&file).map_err(|error| error.to_string())?;
        Ok(DocFile { path, content })
    })
    .await
    .map_err(|error| error.to_string())?
}

fn image_mime(path: &str) -> Option<&'static str> {
    let extension = Path::new(path).extension()?.to_str()?.to_lowercase();
    IMAGE_TYPES
        .iter()
        .find(|(ext, _)| *ext == extension)
        .map(|(_, mime)| *mime)
}

/// Images are returned as data URLs (the upstream HTTP endpoint's equivalent), so the
/// path-safety checks still apply.
#[tauri::command]
pub async fn read_image(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    path: String,
) -> Result<String, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let Some(mime) = image_mime(&path) else {
            return Err("Only images can be served".to_string());
        };
        let file = safe_join(Path::new(&wt.path), &path)?;
        let bytes = std::fs::read(&file).map_err(|_| "File not found".to_string())?;
        Ok(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ))
    })
    .await
    .map_err(|error| error.to_string())?
}

// --- services and setup -----------------------------------------------------

/// Starts every service of a worktree (or just `only`), allocating ports for all of them
/// first. `preferred_ports` are tried before a fresh allocation, so a restart keeps its port.
fn start_services(
    repo: &Repo,
    config: &HubConfig,
    processes: &Arc<ProcessManager>,
    worktree_path: &Path,
    only: Option<&[String]>,
    preferred_ports: &HashMap<String, Option<i64>>,
) -> Result<Vec<RunInfo>, String> {
    let override_ = config.projects.get(&repo.rel_path);
    let services = services::resolve_services(worktree_path, override_);
    let selected: Vec<usize> = match only {
        None => (0..services.len()).collect(),
        Some(names) => (0..services.len())
            .filter(|index| names.contains(&services[*index].name))
            .collect(),
    };
    if selected.is_empty() {
        return Err(match only {
            Some(names) => format!("No service \"{}\"", names.join("\", \"")),
            None => "No services to run".to_string(),
        });
    }

    // Every service gets a port, even ones not being started, so `{ports.<name>}` resolves.
    let mut reserved = processes.reserved_ports();
    let mut ports: HashMap<String, Option<i64>> = HashMap::new();
    for service in &services {
        if let Some(active) =
            processes.find_active(&repo.id, &worktree_path.display().to_string(), &service.name, RunKind::Service)
        {
            ports.insert(service.name.clone(), active.port);
        } else if let Some(default_port) =
            service.default_port.filter(|_| services::uses_port(service))
        {
            let preferred = preferred_ports.get(&service.name).copied().flatten();
            let port: i64 = match preferred {
                Some(port)
                    if !reserved.contains(&(port as u16))
                        && ports::wait_for_free_port(port as u16, 2000) =>
                {
                    port
                }
                _ => ports::find_free_port((default_port + 1) as u16, &reserved)? as i64,
            };
            reserved.insert(port as u16);
            ports.insert(service.name.clone(), Some(port));
        } else {
            ports.insert(service.name.clone(), None);
        }
    }

    let render = |template: &str, service_name: &str| {
        services::render_template(template, &ports, service_name)
            .map_err(|error| format!("{service_name}: {error}"))
    };

    let mut started: Vec<RunInfo> = Vec::new();
    for index in selected {
        let service = &services[index];
        let worktree_string = worktree_path.display().to_string();
        if processes
            .find_active(&repo.id, &worktree_string, &service.name, RunKind::Service)
            .is_some()
        {
            continue;
        }
        let cwd = worktree_path.join(service.cwd.as_deref().unwrap_or(""));
        if !cwd.exists() {
            return Err(format!("{}: {} does not exist", service.name, cwd.display()));
        }
        let port = ports.get(&service.name).copied().flatten();
        let env: HashMap<String, String> = match &service.env {
            Some(env) => {
                let mut rendered = HashMap::new();
                for (key, value) in env {
                    rendered.insert(key.clone(), render(value, &service.name)?);
                }
                rendered
            }
            None => HashMap::new(),
        };
        let url = match &service.url {
            Some(url) => Some(render(url, &service.name)?),
            None if service.open == Some(true) => {
                port.map(|port| format!("http://localhost:{port}"))
            }
            None => None,
        };
        let command = render(&service.command, &service.name)?;
        let run = processes.start(StartSpec {
            project_id: repo.id.clone(),
            worktree: worktree_string,
            name: service.name.clone(),
            kind: RunKind::Service,
            command,
            cwd,
            env,
            port,
            url,
        })?;
        started.push(run);
    }
    Ok(started)
}

/// Runs setup steps one after another in the background, stopping at the first failure.
/// Returns the step names immediately, like upstream.
fn run_setup(
    repo: &Repo,
    config: &HubConfig,
    processes: &Arc<ProcessManager>,
    worktree_path: &str,
    all: bool,
) -> Result<Vec<String>, String> {
    let override_ = config.projects.get(&repo.rel_path);
    let setup = services::resolve_setup(Path::new(worktree_path), override_);
    if setup.is_empty() {
        return Err("This project has no setup steps".to_string());
    }
    let busy = processes
        .list(Some(&repo.id), Some(worktree_path))
        .iter()
        .any(|info| info.kind == RunKind::Setup && is_active(info));
    if busy {
        return Err("Setup is already running for this worktree".to_string());
    }

    let missing: HashSet<String> =
        services::missing_setup(Path::new(worktree_path), &setup).into_iter().collect();
    let steps: Vec<SetupStep> = if all || missing.is_empty() {
        setup.clone()
    } else {
        setup
            .into_iter()
            .filter(|step| {
                step.creates
                    .as_deref()
                    .is_none_or(|_| missing.contains(&step.name))
            })
            .collect()
    };
    let names: Vec<String> = steps.iter().map(|step| step.name.clone()).collect();

    let manager = processes.clone();
    let project_id = repo.id.clone();
    let worktree = worktree_path.to_string();
    std::thread::spawn(move || {
        for step in &steps {
            let cwd = Path::new(&worktree).join(step.cwd.as_deref().unwrap_or(""));
            let run = match manager.start(StartSpec {
                project_id: project_id.clone(),
                worktree: worktree.clone(),
                name: step.name.clone(),
                kind: RunKind::Setup,
                command: step.command.clone(),
                cwd,
                env: HashMap::new(),
                port: None,
                url: None,
            }) {
                Ok(run) => run,
                Err(_) => break,
            };
            let finished = manager
                .wait_for_exit(&run.id)
                .map(|info| info.status == RunStatus::Exited && info.exit_code == Some(0))
                .unwrap_or(false);
            if !finished {
                break;
            }
        }
    });
    Ok(names)
}

#[tauri::command]
pub async fn run_services(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    service: Option<String>,
) -> Result<RunList, String> {
    let config = config_of(&state);
    let processes = state.processes.clone();
    let names = service.map(|name| vec![name]);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let runs = start_services(
            &repo,
            &config,
            &processes,
            Path::new(&wt.path),
            names.as_deref(),
            &HashMap::new(),
        )?;
        Ok(RunList { runs })
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn stop_services(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    service: Option<String>,
) -> Result<StoppedList, String> {
    let config = config_of(&state);
    let processes = state.processes.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let targets: Vec<RunInfo> = processes
            .list(Some(&repo.id), Some(&wt.path))
            .into_iter()
            .filter(|info| {
                is_active(info) && service.as_deref().is_none_or(|name| info.name == name)
            })
            .collect();
        for info in &targets {
            processes.stop(&info.id)?;
        }
        Ok(StoppedList {
            stopped: targets.iter().map(|info| info.id.clone()).collect(),
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn restart_services(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    service: Option<String>,
) -> Result<RunList, String> {
    let config = config_of(&state);
    let processes = state.processes.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let running: Vec<RunInfo> = processes
            .list(Some(&repo.id), Some(&wt.path))
            .into_iter()
            .filter(|info| {
                info.kind == RunKind::Service
                    && is_active(info)
                    && service.as_deref().is_none_or(|name| info.name == name)
            })
            .collect();
        if running.is_empty() {
            return Err("Nothing is running to restart".to_string());
        }
        let ports: HashMap<String, Option<i64>> = running
            .iter()
            .map(|info| (info.name.clone(), info.port))
            .collect();
        for info in &running {
            processes.stop(&info.id)?;
        }
        // Services are resolved again, so config edits apply; only those that were running start.
        let names: Vec<String> = running.iter().map(|info| info.name.clone()).collect();
        let runs = start_services(
            &repo,
            &config,
            &processes,
            Path::new(&wt.path),
            Some(&names),
            &ports,
        )?;
        Ok(RunList { runs })
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn install(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    all: Option<bool>,
) -> Result<StepsList, String> {
    let config = config_of(&state);
    let processes = state.processes.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let steps = run_setup(&repo, &config, &processes, &wt.path, all.unwrap_or(false))?;
        Ok(StepsList { steps })
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn uninstall(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
) -> Result<RemovedList, String> {
    let config = config_of(&state);
    let processes = state.processes.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let runs: Vec<RunInfo> = processes
            .list(Some(&repo.id), Some(&wt.path))
            .into_iter()
            .filter(is_active)
            .collect();
        // Running services would hold files open in node_modules or .venv.
        if runs.iter().any(|info| info.kind == RunKind::Setup) {
            return Err("Setup is running for this worktree".to_string());
        }
        for info in &runs {
            processes.stop(&info.id)?;
        }
        let override_ = config.projects.get(&repo.rel_path);
        let setup = services::resolve_setup(Path::new(&wt.path), override_);
        let removed = services::uninstall(Path::new(&wt.path), &setup)?;
        Ok(RemovedList { removed })
    })
    .await
    .map_err(|error| error.to_string())?
}

// --- git operations ---------------------------------------------------------

#[tauri::command]
pub async fn list_branches(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
) -> Result<BranchList, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let worktrees = git::list_worktrees(&repo.path);
        git::list_branches(Path::new(&wt.path), &worktrees)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn list_commits(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    reference: String,
    skip: Option<i64>,
) -> Result<Vec<CommitInfo>, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        git::list_commits(Path::new(&wt.path), &reference, skip.unwrap_or(0))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn get_graph(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
) -> Result<GraphData, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let worktrees = git::list_worktrees(&repo.path);
        git::get_graph(Path::new(&wt.path), &worktrees)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn checkout(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    branch: Option<String>,
    commit: Option<String>,
) -> Result<OkResult, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let worktrees = git::list_worktrees(&repo.path);
        git::checkout(
            Path::new(&wt.path),
            &worktrees,
            branch.as_deref(),
            commit.as_deref(),
        )?;
        Ok(ok())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn commit(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    message: String,
    paths: Option<Vec<String>>,
) -> Result<HeadResult, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        let head = match paths {
            Some(paths) => changes::commit_paths(Path::new(&wt.path), &message, &paths)?,
            None => git::commit_all(Path::new(&wt.path), &message)?,
        };
        Ok(HeadResult { head })
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn list_changes(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
) -> Result<Vec<ChangedFile>, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        changes::list_changes(Path::new(&wt.path))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn file_diff(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    path: String,
    full: Option<bool>,
) -> Result<FileDiff, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        changes::file_diff(Path::new(&wt.path), &path, full.unwrap_or(false))
    })
    .await
    .map_err(|error| error.to_string())?
}

// --- activity ---------------------------------------------------------------

#[tauri::command]
pub async fn get_activity(
    state: State<'_, AppState>,
    project: Option<String>,
) -> Result<ActivitySummary, String> {
    let config = config_of(&state);
    if let Some(id) = project.as_deref() {
        require_repo(&config, id)?;
    }
    let repos = activity_repos(&config, project.as_deref());
    let activity = state.activity.clone();
    tauri::async_runtime::spawn_blocking(move || Ok(activity.summary(&repos, &config)))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn get_activity_day(
    state: State<'_, AppState>,
    date: String,
    scope: String,
    project: Option<String>,
) -> Result<Vec<DayCommit>, String> {
    let config = config_of(&state);
    if let Some(id) = project.as_deref() {
        require_repo(&config, id)?;
    }
    if !is_iso_date(&date) {
        return Err("Expected date=YYYY-MM-DD".to_string());
    }
    let scope = match scope.as_str() {
        "local" => ActivityScope::Local,
        "pushed" => ActivityScope::Pushed,
        _ => return Err("Unknown scope".to_string()),
    };
    let repos = activity_repos(&config, project.as_deref());
    let activity = state.activity.clone();
    tauri::async_runtime::spawn_blocking(move || Ok(activity.day(&repos, &date, scope, &config)))
        .await
        .map_err(|error| error.to_string())?
}

fn is_iso_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

// --- remote operations ------------------------------------------------------

#[tauri::command]
pub async fn fetch_all(state: State<'_, AppState>) -> Result<FetchResult, String> {
    let config = config_of(&state);
    let repos = discovery::find_all_repos(&config);
    let fetcher = state.fetcher.clone();
    let activity = state.activity.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let failed = fetcher.fetch_all(&repos);
        // Remote visibility can change at any time; ask again after a fetch.
        activity.forget_visibility();
        Ok(FetchResult {
            fetched_at: fetcher.current().last_fetch_at,
            failed,
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn fetch_repo(
    state: State<'_, AppState>,
    id: String,
) -> Result<OkResult, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        git::fetch_repo(&repo.path)?;
        Ok(ok())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn pull(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
) -> Result<OkResult, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        git::pull(Path::new(&wt.path))?;
        Ok(ok())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn push(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
) -> Result<OkResult, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        git::push(Path::new(&wt.path))?;
        Ok(ok())
    })
    .await
    .map_err(|error| error.to_string())?
}

// --- opening things and run control -----------------------------------------

fn program_exists(program: &str) -> bool {
    let mut command = Command::new(if cfg!(windows) { "where" } else { "which" });
    command.arg(program);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    command.output().map(|output| output.status.success()).unwrap_or(false)
}

fn capabilities() -> OpenCapabilities {
    OpenCapabilities {
        vscode: program_exists("code"),
        explorer: explorer_available(),
        terminal: terminal_available(),
    }
}

// "Reveal in file manager" and "open a terminal here" map to different programs per OS.
// Upstream gated these behind WSL; natively each platform has its own equivalent.
#[cfg(windows)]
fn explorer_available() -> bool {
    program_exists("explorer.exe")
}
#[cfg(target_os = "macos")]
fn explorer_available() -> bool {
    true // `open` ships with macOS
}
#[cfg(target_os = "linux")]
fn explorer_available() -> bool {
    program_exists("xdg-open")
}

#[cfg(windows)]
fn terminal_available() -> bool {
    program_exists("wt.exe")
}
#[cfg(target_os = "macos")]
fn terminal_available() -> bool {
    Path::new("/System/Applications/Utilities/Terminal.app").exists()
}
#[cfg(target_os = "linux")]
fn terminal_available() -> bool {
    // Best effort: offer a terminal when $TERMINAL is set or a freedesktop exec exists.
    std::env::var_os("TERMINAL").is_some() || program_exists("xdg-terminal-exec")
}

fn launch(program: &str, args: &[&str]) -> Result<(), String> {
    let mut command = Command::new(program);
    command.args(args).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    command
        .spawn()
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(windows)]
fn open_explorer(path: &str) -> Result<(), String> {
    // explorer.exe exits with 1 even when it opens the folder, so the exit code is ignored.
    launch("explorer.exe", &[path])
}
#[cfg(target_os = "macos")]
fn open_explorer(path: &str) -> Result<(), String> {
    launch("open", &[path])
}
#[cfg(target_os = "linux")]
fn open_explorer(path: &str) -> Result<(), String> {
    launch("xdg-open", &[path])
}

#[cfg(windows)]
fn open_terminal(path: &str) -> Result<(), String> {
    launch("wt.exe", &["-d", path])
}
#[cfg(target_os = "macos")]
fn open_terminal(path: &str) -> Result<(), String> {
    launch("open", &["-a", "Terminal", path])
}
#[cfg(target_os = "linux")]
fn open_terminal(path: &str) -> Result<(), String> {
    // The Linux terminal landscape is fragmented; directory handling varies per terminal.
    if let Ok(terminal) = std::env::var("TERMINAL") {
        return launch(&terminal, &[path]);
    }
    launch("xdg-terminal-exec", &[path])
}

fn open_in(target: OpenTarget, path: &Path) -> Result<(), String> {
    let path_string = path.display().to_string();
    match target {
        OpenTarget::Vscode => {
            if !program_exists("code") {
                return Err("VS Code (`code`) is not on PATH".to_string());
            }
            launch("code", &[&path_string])
        }
        OpenTarget::Explorer => open_explorer(&path_string),
        OpenTarget::Terminal => open_terminal(&path_string),
    }
}

#[tauri::command]
pub async fn open_target(
    state: State<'_, AppState>,
    id: String,
    worktree: Option<String>,
    target: OpenTarget,
) -> Result<OkResult, String> {
    let config = config_of(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let repo = require_repo(&config, &id)?;
        let wt = resolve_worktree(&repo, worktree.as_deref())?;
        open_in(target, Path::new(&wt.path))?;
        Ok(ok())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn stop_run(state: State<'_, AppState>, run_id: String) -> Result<OkResult, String> {
    if state.processes.get(&run_id).is_none() {
        return Err("Unknown run".to_string());
    }
    state.processes.stop(&run_id)?;
    Ok(ok())
}

/// The log backlog for a run; live lines arrive as "run-log" events.
#[tauri::command]
pub async fn get_run_logs(
    state: State<'_, AppState>,
    run_id: String,
) -> Result<Vec<LogLine>, String> {
    state
        .processes
        .logs(&run_id)
        .ok_or_else(|| "Unknown run".to_string())
}

// --- hosting guides ---------------------------------------------------------

#[tauri::command]
pub async fn get_hosting(app: tauri::AppHandle) -> Result<HostingCatalog, String> {
    let store = HostingStore::from_app(&app)?;
    tauri::async_runtime::spawn_blocking(move || store.catalog())
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn get_hosting_guide(app: tauri::AppHandle, id: String) -> Result<HostingGuide, String> {
    let store = HostingStore::from_app(&app)?;
    tauri::async_runtime::spawn_blocking(move || store.guide(&id))
        .await
        .map_err(|error| error.to_string())?
}