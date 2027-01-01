//! Port of the upstream `server/processes.ts`: starts and stops dev servers and setup
//! steps, captures their logs, and reports state changes.
//!
//! Windows difference (the fix for upstream's broken Stop on Windows): POSIX process groups
//! don't exist there, so `process.kill(-pid)` is a silent no-op. Instead, children are spawned
//! through `cmd.exe /C` and stopped with `taskkill /PID <pid> /T /F`, which kills the whole
//! process tree (cmd -> npm -> node). Unix keeps upstream's SIGINT -> SIGTERM -> SIGKILL
//! escalation over the process group.

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use serde::{Deserialize, Serialize};

use crate::ports::is_port_accepting;
use crate::types::{LogLine, LogStream, RunInfo, RunKind, RunStatus};

const MAX_LOG_LINES: usize = 5000;
const READY_POLL_MS: u64 = 500;
const SIGTERM_AFTER_MS: u64 = 3000;
const SIGKILL_AFTER_MS: u64 = 8000;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Where state changes and log lines go. The Tauri layer emits them as app events;
/// tests use a collector.
pub trait EventSink: Send + Sync + 'static {
    fn run_changed(&self, info: &RunInfo);
    fn log_lines(&self, run_id: &str, lines: Vec<LogLine>);
}

pub struct NoopSink;

impl EventSink for NoopSink {
    fn run_changed(&self, _info: &RunInfo) {}
    fn log_lines(&self, _run_id: &str, _lines: Vec<LogLine>) {}
}

#[derive(Debug, Clone)]
pub struct StartSpec {
    pub project_id: String,
    pub worktree: String,
    pub name: String,
    pub kind: RunKind,
    pub command: String,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub port: Option<i64>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PidRecord {
    pgid: u32,
    start_time: Option<String>,
    command: String,
}

struct Run {
    info: RunInfo,
    pid: u32,
    logs: Arc<Mutex<Vec<LogLine>>>,
    stop_requested: bool,
    /// Taken (with `Option::take`) by whoever waits for the run to finish.
    exit_rx: Option<std::sync::mpsc::Receiver<()>>,
    /// Taken by the exit watcher to wake anyone waiting in `stop()`/`wait_for_exit()`.
    exit_tx: std::sync::mpsc::Sender<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic in a log/exit thread must not wedge the whole manager.
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0)
}

static ID_COUNTER: AtomicU32 = AtomicU32::new(0);

fn new_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_nanos() as u32)
        .unwrap_or(0);
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:08x}", (nanos ^ counter.wrapping_mul(2654435761)) & 0xFFFF_FFFF)
}

pub fn is_active(info: &RunInfo) -> bool {
    matches!(
        info.status,
        RunStatus::Starting | RunStatus::Running | RunStatus::Stopping
    )
}

pub struct ProcessManager {
    pid_file: PathBuf,
    sink: Arc<dyn EventSink>,
    inner: Mutex<HashMap<String, Run>>,
}

impl ProcessManager {
    pub fn new(pid_file: PathBuf, sink: Arc<dyn EventSink>) -> Self {
        Self {
            pid_file,
            sink,
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn list(&self, project_id: Option<&str>, worktree: Option<&str>) -> Vec<RunInfo> {
        lock(&self.inner)
            .values()
            .map(|run| run.info.clone())
            .filter(|info| {
                project_id.is_none_or(|id| info.project_id == id)
                    && worktree.is_none_or(|wt| info.worktree == wt)
            })
            .collect()
    }

    pub fn get(&self, id: &str) -> Option<RunInfo> {
        lock(&self.inner).get(id).map(|run| run.info.clone())
    }

    pub fn logs(&self, id: &str) -> Option<Vec<LogLine>> {
        lock(&self.inner)
            .get(id)
            .map(|run| lock(&run.logs).clone())
    }

    pub fn find_active(
        &self,
        project_id: &str,
        worktree: &str,
        name: &str,
        kind: RunKind,
    ) -> Option<RunInfo> {
        lock(&self.inner)
            .values()
            .map(|run| run.info.clone())
            .find(|info| {
                info.project_id == project_id
                    && info.worktree == worktree
                    && info.name == name
                    && info.kind == kind
                    && is_active(info)
            })
    }

    /// Ports held by live runs; they may not be bound yet, so a free-port probe can't see them.
    pub fn reserved_ports(&self) -> std::collections::HashSet<u16> {
        lock(&self.inner)
            .values()
            .filter(|run| is_active(&run.info))
            .filter_map(|run| run.info.port.map(|port| port as u16))
            .collect()
    }

    /// Starts a run. Only the latest run per service is kept, so its logs stay around after it exits.
    pub fn start(self: &Arc<Self>, spec: StartSpec) -> Result<RunInfo, String> {
        {
            let mut inner = lock(&self.inner);
            inner.retain(|_, run| {
                !(run.info.project_id == spec.project_id
                    && run.info.worktree == spec.worktree
                    && run.info.name == spec.name
                    && run.info.kind == spec.kind
                    && !is_active(&run.info))
            });
        }

        let status = if spec.kind == RunKind::Service && spec.port.is_some() {
            RunStatus::Starting
        } else {
            RunStatus::Running
        };
        let info = RunInfo {
            id: new_run_id(),
            project_id: spec.project_id.clone(),
            worktree: spec.worktree.clone(),
            name: spec.name.clone(),
            kind: spec.kind,
            command: spec.command.clone(),
            cwd: spec.cwd.display().to_string(),
            port: spec.port,
            url: spec.url.clone(),
            status,
            exit_code: None,
            started_at: now_ms(),
            ended_at: None,
        };
        let run_id = info.id.clone();

        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let logs: Arc<Mutex<Vec<LogLine>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let mut inner = lock(&self.inner);
            inner.insert(
                run_id.clone(),
                Run {
                    info: info.clone(),
                    pid: 0,
                    logs: logs.clone(),
                    stop_requested: false,
                    exit_rx: Some(exit_rx),
                    exit_tx,
                },
            );
        }
        self.append_sys(&run_id, vec![
            LogLine { stream: LogStream::Sys, text: format!("$ {}", spec.command) },
            LogLine { stream: LogStream::Sys, text: format!("  in {}", spec.cwd.display()) },
        ]);

        // The hub's own npm env (npm_package_*, npm_config_*) would leak into the project's scripts.
        let mut env: Vec<(String, String)> = std::env::vars()
            .filter(|(key, _)| {
                !key.starts_with("npm_") && key != "INIT_CWD" && key != "HUB_PORT"
            })
            .collect();
        env.push(("FORCE_COLOR".to_string(), "1".to_string()));
        env.push(("BROWSER".to_string(), "none".to_string()));
        for (key, value) in &spec.env {
            env.push((key.clone(), value.clone()));
        }

        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd.exe");
            command.arg("/C").arg(&spec.command);
            command
        } else {
            let mut command = Command::new("bash");
            command.arg("-c").arg(&spec.command);
            command
        };
        command
            .current_dir(&spec.cwd)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // A process group lets stop() signal the whole tree, like upstream's detached bash.
            command.process_group(0);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.finish_failed(&run_id, &format!("Failed to start: {error}"));
                return Ok(lock(&self.inner)
                    .get(&run_id)
                    .map(|run| run.info.clone())
                    .unwrap_or(info));
            }
        };
        let pid = child.id();
        lock(&self.inner).get_mut(&run_id).map(|run| run.pid = pid);

        // Log pumps: one thread per stream, so a slow reader never blocks the child.
        if let Some(pipe) = child.stdout.take() {
            let (logs, sink, id) = (logs.clone(), self.sink.clone(), run_id.clone());
            std::thread::spawn(move || {
                pump_logs(pipe, LogStream::Out, move |lines| {
                    let mut guard = lock(&logs);
                    guard.extend(lines.iter().cloned());
                    trim_logs(&mut guard);
                    drop(guard);
                    sink.log_lines(&id, lines);
                })
            });
        }
        if let Some(pipe) = child.stderr.take() {
            let (logs, sink, id) = (logs.clone(), self.sink.clone(), run_id.clone());
            std::thread::spawn(move || {
                pump_logs(pipe, LogStream::Err, move |lines| {
                    let mut guard = lock(&logs);
                    guard.extend(lines.iter().cloned());
                    trim_logs(&mut guard);
                    drop(guard);
                    sink.log_lines(&id, lines);
                })
            });
        }

        // Exit watcher: reaps the child, records the outcome, and notifies waiters.
        {
            let manager = self.clone();
            let id = run_id.clone();
            std::thread::spawn(move || {
                let status = child.wait();
                manager.on_child_exit(&id, status.ok().and_then(|s| s.code()));
            });
        }

        // Services the hub can't assign a port to announce their URL through their logs;
        // services with a port are marked running once it starts accepting connections.
        if info.status == RunStatus::Starting && info.port.is_some() {
            let manager = self.clone();
            let id = run_id.clone();
            let port = info.port.unwrap_or(0) as u16;
            std::thread::spawn(move || manager.watch_ready(&id, port));
        }

        self.save_pids();
        self.sink.run_changed(&info);
        Ok(info)
    }

    pub fn stop(self: &Arc<Self>, id: &str) -> Result<(), String> {
        let (pid, already) = {
            let mut inner = lock(&self.inner);
            let Some(run) = inner.get_mut(id) else {
                return Ok(());
            };
            if !is_active(&run.info) {
                return Ok(());
            }
            run.stop_requested = true;
            run.info.status = RunStatus::Stopping;
            (run.pid, run.exit_rx.take())
        };
        if let Some(info) = lock(&self.inner).get(id).map(|run| run.info.clone()) {
            self.sink.run_changed(&info);
        }

        if cfg!(windows) {
            // taskkill /T walks the whole tree (cmd -> npm -> node); /F is required because
            // console applications ignore the graceful WM_CLOSE that plain taskkill sends.
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        } else {
            // SIGINT first: it's what Ctrl-C sends, and lets `docker compose up` stop its containers.
            signal_group(pid, signals::SIGINT);
            let manager = self.clone();
            let id = id.to_string();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(SIGTERM_AFTER_MS));
                if group_alive(pid) {
                    signal_group(pid, signals::SIGTERM);
                }
                std::thread::sleep(Duration::from_millis(SIGKILL_AFTER_MS - SIGTERM_AFTER_MS));
                if group_alive(pid) {
                    manager.kill_group_now(&id);
                }
            });
        }

        // Wait for the exit watcher, unless someone already took the receiver.
        if let Some(exit_rx) = already {
            let _ = exit_rx.recv();
        }
        Ok(())
    }

    /// Resolves with the run's final state once its process has exited.
    pub fn wait_for_exit(&self, id: &str) -> Option<RunInfo> {
        let exit_rx = lock(&self.inner).get_mut(id)?.exit_rx.take();
        let Some(exit_rx) = exit_rx else {
            return self.get(id);
        };
        let _ = exit_rx.recv();
        self.get(id)
    }

    pub fn stop_all(self: &Arc<Self>) {
        let ids: Vec<String> = lock(&self.inner)
            .values()
            .filter(|run| is_active(&run.info))
            .map(|run| run.info.id.clone())
            .collect();
        for id in ids {
            let manager = self.clone();
            std::thread::spawn(move || {
                let _ = manager.stop(&id);
            });
        }
    }

    /// Last resort on exit: synchronous, no waiting.
    pub fn kill_all_now(&self) {
        let pids: Vec<u32> = lock(&self.inner)
            .values()
            .filter(|run| is_active(&run.info))
            .map(|run| run.pid)
            .collect();
        for pid in pids {
            if cfg!(windows) {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
            } else if group_alive(pid) {
                signal_group(pid, signals::SIGKILL);
            }
        }
    }

    /// Kills process groups recorded by a previous run that didn't shut down cleanly.
    /// Windows is a no-op: without process start times (no /proc) a reused pid can't be
    /// told apart, and a blind `taskkill /T /F` could take down an unrelated tree.
    pub fn reap_orphans(&self) -> u32 {
        if cfg!(windows) {
            return 0;
        }
        let Ok(records) = std::fs::read_to_string(&self.pid_file) else {
            return 0;
        };
        let Ok(records) = serde_json::from_str::<Vec<PidRecord>>(&records) else {
            return 0;
        };
        let mut reaped = 0;
        for record in records {
            let leader_start = process_start_time(record.pgid);
            // A live leader with a different start time means the pid now belongs to someone else.
            if leader_start.is_some() && leader_start.as_deref() != record.start_time.as_deref() {
                continue;
            }
            if group_alive(record.pgid) {
                signal_group(record.pgid, signals::SIGKILL);
                reaped += 1;
            }
        }
        self.save_pids();
        reaped
    }

    fn watch_ready(self: &Arc<Self>, run_id: &str, port: u16) {
        loop {
            std::thread::sleep(Duration::from_millis(READY_POLL_MS));
            let still_starting = {
                let inner = lock(&self.inner);
                inner
                    .get(run_id)
                    .is_some_and(|run| run.info.status == RunStatus::Starting)
            };
            if !still_starting {
                return;
            }
            if is_port_accepting(port) {
                let mut inner = lock(&self.inner);
                if let Some(run) = inner.get_mut(run_id) {
                    if run.info.status == RunStatus::Starting {
                        run.info.status = RunStatus::Running;
                        let info = run.info.clone();
                        drop(inner);
                        self.sink.run_changed(&info);
                    }
                }
                return;
            }
        }
    }

    fn on_child_exit(self: &Arc<Self>, run_id: &str, code: Option<i32>) {
        let (info, stop_requested) = {
            let mut inner = lock(&self.inner);
            let Some(run) = inner.get_mut(run_id) else {
                return;
            };
            run.info.exit_code = code;
            run.info.ended_at = Some(now_ms());
            // `cmd /C` (or `bash -c`) may exit before its children, so sweep the rest of the group.
            if group_alive(run.pid) {
                signal_group(run.pid, signals::SIGTERM);
            }
            run.info.status = if run.stop_requested || code == Some(0) {
                RunStatus::Exited
            } else {
                RunStatus::Failed
            };
            (run.info.clone(), run.stop_requested)
        };
        let how = match code {
            Some(code) => format!("Exited with code {code}."),
            None => "Exited with a signal.".to_string(),
        };
        let text = if stop_requested {
            "Stopped.".to_string()
        } else {
            how
        };
        self.append_sys(run_id, vec![LogLine { stream: LogStream::Sys, text }]);
        self.save_pids();
        self.sink.run_changed(&info);
        // Wake anyone waiting in stop()/wait_for_exit().
        self.wake_waiter(run_id);
    }

    /// Wakes anyone waiting in `stop()`/`wait_for_exit()` by signalling the exit channel.
    fn wake_waiter(&self, run_id: &str) {
        if let Some(tx) = lock(&self.inner).get(run_id).map(|run| run.exit_tx.clone()) {
            let _ = tx.send(());
        }
    }

    fn finish_failed(self: &Arc<Self>, run_id: &str, message: &str) {
        {
            let mut inner = lock(&self.inner);
            if let Some(run) = inner.get_mut(run_id) {
                run.info.status = RunStatus::Failed;
                run.info.ended_at = Some(now_ms());
            }
        }
        self.append_sys(run_id, vec![LogLine { stream: LogStream::Sys, text: message.to_string() }]);
        self.save_pids();
        if let Some(info) = self.get(run_id) {
            self.sink.run_changed(&info);
        }
        self.wake_waiter(run_id);
    }

    fn append_sys(self: &Arc<Self>, run_id: &str, lines: Vec<LogLine>) {
        let logs = lock(&self.inner).get(run_id).map(|run| run.logs.clone());
        let Some(logs) = logs else { return };
        {
            let mut guard = lock(&logs);
            guard.extend(lines.iter().cloned());
            trim_logs(&mut guard);
        }
        self.sink.log_lines(run_id, lines);
    }

    fn save_pids(&self) {
        let records: Vec<PidRecord> = lock(&self.inner)
            .values()
            .filter(|run| is_active(&run.info) && run.pid > 0)
            .map(|run| PidRecord {
                pgid: run.pid,
                start_time: process_start_time(run.pid),
                command: run.info.command.clone(),
            })
            .collect();
        if let Some(parent) = self.pid_file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(
            &self.pid_file,
            serde_json::to_string_pretty(&records).unwrap_or_default(),
        );
    }

    fn kill_group_now(&self, run_id: &str) {
        if let Some(pid) = lock(&self.inner).get(run_id).map(|run| run.pid) {
            if group_alive(pid) {
                signal_group(pid, signals::SIGKILL);
            }
        }
    }
}

fn trim_logs(logs: &mut MutexGuard<'_, Vec<LogLine>>) {
    if logs.len() > MAX_LOG_LINES {
        let excess = logs.len() - MAX_LOG_LINES;
        logs.drain(..excess);
    }
}

/// Reads a pipe into `LogLine`s, emitting whole lines as they arrive.
fn pump_logs<R: Read>(reader: R, stream: LogStream, mut emit: impl FnMut(Vec<LogLine>)) {
    let mut reader = std::io::BufReader::new(reader);
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let read = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => read,
            Err(_) => break,
        };
        pending.extend_from_slice(&buf[..read]);
        let mut lines = Vec::new();
        while let Some(position) = pending.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = pending.drain(..=position).collect();
            line.pop(); // the newline
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            lines.push(LogLine {
                stream,
                text: String::from_utf8_lossy(&line).into_owned(),
            });
        }
        if !lines.is_empty() {
            emit(lines);
        }
    }
    if !pending.is_empty() {
        let text = String::from_utf8_lossy(&pending).into_owned();
        if !text.is_empty() {
            emit(vec![LogLine { stream, text }]);
        }
    }
}

/// Services announce their URL through their logs; grab the first loopback URL seen.
pub fn find_local_url(text: &str) -> Option<String> {
    const HOSTS: [&str; 5] = ["localhost", "127.0.0.1", "0.0.0.0", "[::1]", "[::]"];
    for (index, _) in text.match_indices("http") {
        let rest = &text[index..];
        let after_scheme = if let Some(rest) = rest.strip_prefix("http://") {
            rest
        } else if let Some(rest) = rest.strip_prefix("https://") {
            rest
        } else {
            continue;
        };
        for host in HOSTS {
            if let Some(after_host) = after_scheme.strip_prefix(host) {
                let bytes = after_host.as_bytes();
                let mut end = 0;
                if bytes.first() == Some(&b':') {
                    let mut scan = 1;
                    while scan < bytes.len() && bytes[scan].is_ascii_digit() {
                        scan += 1;
                    }
                    end = scan;
                }
                let mut tail = end;
                while tail < bytes.len() {
                    let byte = bytes[tail];
                    if byte.is_ascii_whitespace() || byte == b'\'' || byte == b'"' || byte == b')' {
                        break;
                    }
                    tail += 1;
                }
                let matched = format!(
                    "{}{}{}",
                    if rest.starts_with("https://") { "https://" } else { "http://" },
                    host,
                    &after_host[..tail]
                );
                return Some(matched.replace("0.0.0.0", "localhost"));
            }
        }
    }
    None
}

// --- platform helpers -------------------------------------------------------

mod signals {
    pub const SIGINT: i32 = 2;
    pub const SIGTERM: i32 = 15;
    pub const SIGKILL: i32 = 9;
}

#[cfg(unix)]
fn signal_group(pgid: u32, signal: i32) {
    // Negative pid addresses the whole process group, like upstream's process.kill(-pgid).
    unsafe {
        libc::kill(-(pgid as i32), signal);
    }
}

#[cfg(not(unix))]
fn signal_group(_pgid: u32, _signal: i32) {}

#[cfg(unix)]
fn group_alive(pgid: u32) -> bool {
    unsafe { libc::kill(-(pgid as i32), 0) == 0 }
}

#[cfg(not(unix))]
fn group_alive(_pgid: u32) -> bool {
    false
}

#[cfg(unix)]
fn process_start_time(pid: u32) -> Option<String> {
    // Field 22 of /proc/<pid>/stat: start time since boot, which tells a reused pid apart.
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')
        .map(|(_, rest)| rest.split_whitespace().nth(19).map(|field| field.to_string()))?
}

#[cfg(not(unix))]
fn process_start_time(_pid: u32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;
    use std::path::Path;
    use std::sync::Mutex as TestMutex;

    #[derive(Default)]
    struct Collector {
        changes: TestMutex<Vec<RunInfo>>,
        log_batches: TestMutex<Vec<(String, Vec<LogLine>)>>,
    }

    impl EventSink for Collector {
        fn run_changed(&self, info: &RunInfo) {
            self.changes.lock().unwrap().push(info.clone());
        }
        fn log_lines(&self, run_id: &str, lines: Vec<LogLine>) {
            self.log_batches
                .lock()
                .unwrap()
                .push((run_id.to_string(), lines));
        }
    }

    fn manager() -> (Arc<ProcessManager>, Arc<Collector>, PathBuf) {
        let dir = temp_test_dir("processes");
        let collector = Arc::new(Collector::default());
        let manager = Arc::new(ProcessManager::new(
            dir.join("pids.json"),
            collector.clone() as Arc<dyn EventSink>,
        ));
        (manager, collector, dir)
    }

    fn spec(command: &str, cwd: &Path) -> StartSpec {
        StartSpec {
            project_id: "test".to_string(),
            worktree: cwd.display().to_string(),
            name: "dev".to_string(),
            kind: RunKind::Service,
            command: command.to_string(),
            cwd: cwd.to_path_buf(),
            env: HashMap::new(),
            port: None,
            url: None,
        }
    }

    #[test]
    fn runs_a_quick_command_to_completion() {
        let (manager, collector, dir) = manager();
        let cwd = temp_test_dir("processes-cwd");
        let run = manager
            .start(spec("echo hello-from-test", &cwd))
            .expect("start");
        let final_info = manager.wait_for_exit(&run.id).expect("exit");
        assert_eq!(final_info.status, RunStatus::Exited);
        assert_eq!(final_info.exit_code, Some(0));

        let logs = manager.logs(&run.id).expect("logs");
        let text = logs
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("hello-from-test"), "logs: {text}");
        assert!(text.contains("Stopped.") || text.contains("Exited with code 0."));

        assert!(collector.changes.lock().unwrap().len() >= 2);
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&cwd).ok();
    }

    #[test]
    fn stop_kills_a_long_running_command() {
        let (manager, _collector, dir) = manager();
        let cwd = temp_test_dir("processes-stop");
        #[cfg(windows)]
        let command = "ping -n 60 127.0.0.1 >nul";
        #[cfg(unix)]
        let command = "sleep 60";
        let run = manager.start(spec(command, &cwd)).expect("start");
        // Give it a moment to actually start, then stop.
        std::thread::sleep(Duration::from_millis(500));
        manager.stop(&run.id).expect("stop");
        let final_info = manager.get(&run.id).expect("run still listed");
        assert_eq!(final_info.status, RunStatus::Exited);
        assert!(final_info.ended_at.is_some());
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&cwd).ok();
    }

    #[test]
    fn finds_local_urls_in_output() {
        assert_eq!(
            find_local_url("  ➜  Local:   http://localhost:5173/  "),
            Some("http://localhost:5173/".to_string())
        );
        assert_eq!(
            find_local_url("ready on http://127.0.0.1:3000 done"),
            Some("http://127.0.0.1:3000".to_string())
        );
        assert_eq!(
            find_local_url("bound to http://0.0.0.0:8080/x"),
            Some("http://localhost:8080/x".to_string())
        );
        assert_eq!(find_local_url("no urls here"), None);
    }
}