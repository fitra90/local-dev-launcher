//! Port of the upstream `server/services.ts`: dev-service and setup-step detection,
//! plus `{port}` templating for service commands.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::config::ProjectOverride;
use crate::security::safe_join;
use crate::types::{ServiceDef, SetupStep};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackageManager {
    Npm,
    Pnpm,
    Yarn,
    Bun,
}

fn package_manager_name(pm: PackageManager) -> &'static str {
    match pm {
        PackageManager::Npm => "npm",
        PackageManager::Pnpm => "pnpm",
        PackageManager::Yarn => "yarn",
        PackageManager::Bun => "bun",
    }
}

fn read_package_json(dir: &Path) -> Option<Value> {
    let raw = fs::read_to_string(dir.join("package.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

fn detect_package_manager(dir: &Path) -> PackageManager {
    if dir.join("pnpm-lock.yaml").exists() {
        PackageManager::Pnpm
    } else if dir.join("bun.lock").exists() || dir.join("bun.lockb").exists() {
        PackageManager::Bun
    } else if dir.join("yarn.lock").exists() {
        PackageManager::Yarn
    } else {
        PackageManager::Npm
    }
}

/// Builds `<pm> run <script> <args>`; npm is the only one that needs `--` before script args.
fn run_script(pm: PackageManager, script: &str, args: &str) -> String {
    if args.is_empty() {
        return format!("{} run {}", package_manager_name(pm), script);
    }
    let separator = if pm == PackageManager::Npm { " --" } else { "" };
    format!(
        "{} run {}{} {}",
        package_manager_name(pm),
        script,
        separator,
        args
    )
}

fn has_dependency(pkg: &Value, name: &str) -> bool {
    ["dependencies", "devDependencies"]
        .iter()
        .any(|key| pkg.get(*key).and_then(|deps| deps.get(name)).is_some())
}

/// Guesses the dev server for a worktree whose root package.json has a `dev` script.
pub fn detect_services(worktree: &Path) -> Vec<ServiceDef> {
    let Some(pkg) = read_package_json(worktree) else {
        return Vec::new();
    };
    let Some(dev_script) = pkg
        .get("scripts")
        .and_then(|scripts| scripts.get("dev"))
        .and_then(|dev| dev.as_str())
    else {
        return Vec::new();
    };
    let pm = detect_package_manager(worktree);

    // `next dev` reads PORT, which avoids passing flags through the package manager.
    if has_dependency(&pkg, "next") || dev_script.starts_with("next") {
        return vec![ServiceDef {
            name: "dev".to_string(),
            cwd: None,
            command: run_script(pm, "dev", ""),
            default_port: Some(3000),
            env: Some(HashMap::from([("PORT".to_string(), "{port}".to_string())])),
            open: Some(true),
            url: None,
        }];
    }
    if has_dependency(&pkg, "vite") || dev_script.starts_with("vite") {
        return vec![ServiceDef {
            name: "dev".to_string(),
            cwd: None,
            command: run_script(pm, "dev", "--port {port} --strictPort"),
            default_port: Some(5173),
            env: None,
            open: Some(true),
            url: None,
        }];
    }
    vec![ServiceDef {
        name: "dev".to_string(),
        cwd: None,
        command: run_script(pm, "dev", ""),
        default_port: None,
        env: None,
        open: None,
        url: None,
    }]
}

pub fn detect_setup(worktree: &Path) -> Vec<SetupStep> {
    if read_package_json(worktree).is_none() {
        return Vec::new();
    }
    let pm = detect_package_manager(worktree);
    vec![SetupStep {
        name: "install".to_string(),
        cwd: None,
        command: format!("{} install", package_manager_name(pm)),
        creates: Some("node_modules".to_string()),
    }]
}

pub fn resolve_services(worktree: &Path, override_: Option<&ProjectOverride>) -> Vec<ServiceDef> {
    override_
        .and_then(|project| project.services.clone())
        .unwrap_or_else(|| detect_services(worktree))
}

pub fn resolve_setup(worktree: &Path, override_: Option<&ProjectOverride>) -> Vec<SetupStep> {
    override_
        .and_then(|project| project.setup.clone())
        .unwrap_or_else(|| detect_setup(worktree))
}

/// Setup steps whose `creates` path is missing.
pub fn missing_setup(worktree: &Path, setup: &[SetupStep]) -> Vec<String> {
    setup
        .iter()
        .filter(|step| {
            step.creates
                .as_ref()
                .is_some_and(|creates| !worktree.join(creates).exists())
        })
        .map(|step| step.name.clone())
        .collect()
}

/// `creates` paths that exist, i.e. what Uninstall would delete.
pub fn installed_paths(worktree: &Path, setup: &[SetupStep]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for step in setup {
        if let Some(creates) = &step.creates {
            if worktree.join(creates).exists() && !paths.iter().any(|path| path == creates) {
                paths.push(creates.clone());
            }
        }
    }
    paths
}

/// Deletes what the setup steps installed; each path must resolve inside the worktree.
pub fn uninstall(worktree: &Path, setup: &[SetupStep]) -> Result<Vec<String>, String> {
    let paths = installed_paths(worktree, setup);
    for path in &paths {
        let target = safe_join(worktree, path)?;
        if target.is_dir() {
            fs::remove_dir_all(&target).map_err(|error| error.to_string())?;
        } else {
            fs::remove_file(&target).map_err(|error| error.to_string())?;
        }
    }
    Ok(paths)
}

pub fn uses_port(service: &ServiceDef) -> bool {
    let mut text = service.command.clone();
    if let Some(url) = &service.url {
        text.push(' ');
        text.push_str(url);
    }
    if let Some(env) = &service.env {
        for value in env.values() {
            text.push(' ');
            text.push_str(value);
        }
    }
    text.contains("{port}")
}

/// Fills `{port}` and `{ports.<name>}`; unknown placeholders are an error rather than a silent blank.
pub fn render_template(
    template: &str,
    ports: &HashMap<String, Option<i64>>,
    service: &str,
) -> Result<String, String> {
    let mut rendered = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let Some(end_offset) = rest[start..].find('}') else {
            break;
        };
        let end = start + end_offset;
        let key = &rest[start + 1..end];
        rendered.push_str(&rest[..start]);
        let name = if key == "port" {
            Some(service.to_string())
        } else if let Some(name) = key.strip_prefix("ports.") {
            Some(name.to_string())
        } else {
            None
        };
        match name {
            Some(name) => {
                let port = ports.get(&name).and_then(|port| *port);
                let Some(port) = port else {
                    return Err(format!("No port is assigned to service \"{name}\""));
                };
                rendered.push_str(&port.to_string());
            }
            // Anything that isn't a port placeholder is left untouched.
            None => rendered.push_str(&rest[start..=end]),
        }
        rest = &rest[end + 1..];
    }
    rendered.push_str(rest);
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

    #[test]
    fn renders_port_placeholders() {
        let mut ports = HashMap::new();
        ports.insert("dev".to_string(), Some(5173));
        ports.insert("backend".to_string(), Some(8080));
        ports.insert("idle".to_string(), None);

        assert_eq!(
            render_template("vite --port {port}", &ports, "dev").unwrap(),
            "vite --port 5173"
        );
        assert_eq!(
            render_template("http://localhost:{ports.backend}/api", &ports, "dev").unwrap(),
            "http://localhost:8080/api"
        );
        assert_eq!(
            render_template("keep {literal} as-is", &ports, "dev").unwrap(),
            "keep {literal} as-is"
        );
        let error = render_template("{port}", &ports, "idle").unwrap_err();
        assert!(error.contains("idle"));
    }

    #[test]
    fn detects_services_and_setup() {
        let dir = temp_test_dir("services-detect");
        fs::write(
            dir.join("package.json"),
            r#"{"scripts": {"dev": "vite"}, "devDependencies": {"vite": "^8"}}"#,
        )
        .unwrap();
        let services = detect_services(&dir);
        assert_eq!(services.len(), 1);
        // npm needs `--` before flags meant for the script (upstream's runScript).
        assert_eq!(services[0].command, "npm run dev -- --port {port} --strictPort");
        assert_eq!(services[0].default_port, Some(5173));

        let setup = detect_setup(&dir);
        assert_eq!(setup.len(), 1);
        assert_eq!(setup[0].command, "npm install");
        assert_eq!(setup[0].creates.as_deref(), Some("node_modules"));
        assert_eq!(missing_setup(&dir, &setup), vec!["install"]);

        fs::create_dir(dir.join("node_modules")).unwrap();
        assert!(missing_setup(&dir, &setup).is_empty());
        assert_eq!(installed_paths(&dir, &setup), vec!["node_modules"]);

        // A Next.js project uses PORT instead of CLI flags.
        let next_dir = temp_test_dir("services-next");
        fs::write(
            next_dir.join("package.json"),
            r#"{"scripts": {"dev": "next dev"}, "dependencies": {"next": "^15"}}"#,
        )
        .unwrap();
        let services = detect_services(&next_dir);
        assert_eq!(services[0].command, "npm run dev");
        assert_eq!(services[0].default_port, Some(3000));
        assert_eq!(
            services[0].env.as_ref().unwrap().get("PORT").map(String::as_str),
            Some("{port}")
        );

        fs::remove_dir_all(&dir).ok();
        fs::remove_dir_all(&next_dir).ok();
    }

    #[test]
    fn uninstall_removes_installed_paths() {
        let dir = temp_test_dir("services-uninstall");
        fs::write(dir.join("package.json"), r#"{"scripts": {"dev": "x"}}"#).unwrap();
        fs::create_dir(dir.join("node_modules")).unwrap();
        fs::write(dir.join("node_modules").join("pkg.txt"), "x").unwrap();
        let setup = detect_setup(&dir);
        let removed = uninstall(&dir, &setup).unwrap();
        assert_eq!(removed, vec!["node_modules"]);
        assert!(!dir.join("node_modules").exists());
        fs::remove_dir_all(&dir).ok();
    }
}