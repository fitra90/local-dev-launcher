pub mod activity;
pub mod changes;
pub mod commands;
pub mod config;
pub mod discovery;
pub mod fetcher;
pub mod git;
pub mod hosting;
pub mod ports;
pub mod processes;
pub mod security;
pub mod services;
pub mod types;

use tauri::{Emitter, Manager};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let config_path = commands::resolve_config_path(&handle);
            let data_dir = handle
                .path()
                .app_config_dir()
                .unwrap_or_else(|_| std::env::temp_dir());

            let processes = std::sync::Arc::new(processes::ProcessManager::new(
                data_dir.join("pids.json"),
                std::sync::Arc::new(commands::TauriSink(handle.clone())),
            ));
            let reaped = processes.reap_orphans();
            if reaped > 0 {
                eprintln!(
                    "[local-dev-launcher] stopped {reaped} process group(s) left over from a previous run"
                );
            }

            let emit_handle = handle.clone();
            let fetcher = std::sync::Arc::new(fetcher::Fetcher::new(Some(std::sync::Arc::new(
                move |state: types::FetchState| {
                    let _ = emit_handle.emit("fetch", &state);
                },
            ))));
            let activity = std::sync::Arc::new(activity::ActivityIndex::new(Some(
                data_dir.join("visibility.json"),
            )));

            handle.manage(commands::AppState {
                config_path,
                processes,
                fetcher,
                activity,
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_meta,
            commands::list_projects,
            commands::get_project,
            commands::read_doc,
            commands::read_image,
            commands::run_services,
            commands::stop_services,
            commands::restart_services,
            commands::install,
            commands::uninstall,
            commands::list_branches,
            commands::list_commits,
            commands::get_graph,
            commands::checkout,
            commands::commit,
            commands::list_changes,
            commands::file_diff,
            commands::get_activity,
            commands::get_activity_day,
            commands::fetch_all,
            commands::fetch_repo,
            commands::pull,
            commands::push,
            commands::open_target,
            commands::stop_run,
            commands::get_run_logs,
            commands::get_hosting,
            commands::get_hosting_guide,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// Unique-per-test temp directory; tests clean up after themselves on a best-effort basis.
#[cfg(test)]
pub(crate) fn temp_test_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ldl-test-{}-{}", std::process::id(), name));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}