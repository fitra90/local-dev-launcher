//! Port of the upstream `server/fetcher.ts`: fetches every repo, a few at a time; one repo
//! failing (offline, no access) never stops the rest.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::discovery::Repo;
use crate::git;
use crate::types::FetchState;

const CONCURRENCY: usize = 4;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0)
}

pub struct Fetcher {
    state: Mutex<FetchState>,
    busy: AtomicBool,
    on_change: Option<Arc<dyn Fn(FetchState) + Send + Sync>>,
}

impl Fetcher {
    pub fn new(on_change: Option<Arc<dyn Fn(FetchState) + Send + Sync>>) -> Self {
        Self {
            state: Mutex::new(FetchState {
                running: false,
                last_fetch_at: None,
            }),
            busy: AtomicBool::new(false),
            on_change,
        }
    }

    pub fn current(&self) -> FetchState {
        self.state.lock().unwrap().clone()
    }

    /// Fetches every repo; returns the relative paths that failed. A fetch already in
    /// progress is joined (the caller gets an empty failure list and will see the events).
    pub fn fetch_all(&self, repos: &[Repo]) -> Vec<String> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Vec::new();
        }
        self.update(|state| state.running = true);

        let failed: Mutex<Vec<String>> = Mutex::new(Vec::new());
        {
            let next = AtomicUsize::new(0);
            std::thread::scope(|scope| {
                let workers = repos.len().min(CONCURRENCY).max(1);
                for _ in 0..workers {
                    scope.spawn(|| {
                        loop {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(repo) = repos.get(index) else {
                                break;
                            };
                            if let Err(error) = git::fetch_repo(&repo.path) {
                                eprintln!("[local-dev-launcher] fetch {}: {error}", repo.rel_path);
                                failed.lock().unwrap().push(repo.rel_path.clone());
                            }
                        }
                    });
                }
            });
        }

        self.busy.store(false, Ordering::Release);
        self.update(|state| {
            state.running = false;
            state.last_fetch_at = Some(now_ms());
        });
        failed.into_inner().unwrap()
    }

    fn update(&self, change: impl FnOnce(&mut FetchState)) {
        let snapshot = {
            let mut state = self.state.lock().unwrap();
            change(&mut state);
            state.clone()
        };
        if let Some(on_change) = &self.on_change {
            on_change(snapshot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;
    use std::path::PathBuf;
    use std::sync::Mutex as TestMutex;

    #[test]
    fn reports_state_transitions() {
        let transitions: Arc<TestMutex<Vec<FetchState>>> = Arc::new(TestMutex::new(Vec::new()));
        let collector = transitions.clone();
        let fetcher = Fetcher::new(Some(Arc::new(move |state: FetchState| {
            collector.lock().unwrap().push(state);
        })));
        assert!(!fetcher.current().running);

        // A folder without a remote: fetch_repo succeeds trivially, so nothing "fails".
        let dir = temp_test_dir("fetcher");
        let repo = Repo {
            id: "local".to_string(),
            name: "local".to_string(),
            rel_path: "local".to_string(),
            group: String::new(),
            path: PathBuf::from(&dir),
        };
        let failed = fetcher.fetch_all(&[repo]);
        assert!(failed.is_empty());

        let states = transitions.lock().unwrap();
        assert!(states.iter().any(|state| state.running));
        assert!(states.iter().any(|state| !state.running && state.last_fetch_at.is_some()));
        std::fs::remove_dir_all(&dir).ok();
    }
}