//! Port of the upstream `server/activity.ts`: your commits across every repo, bucketed by day
//! for the contribution heatmap. Each repo's commit list is cached until its refs change, so a
//! refresh where nothing moved costs one `for-each-ref` per repo.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::TimeZone;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::config::HubConfig;
use crate::discovery::Repo;
use crate::git::{git, to_web_url};
use crate::types::{ActivityDay, ActivityScope, ActivitySummary, ActivityTotals, DayCommit, Visibility};

const COMMIT_FORMAT: &str = "--format=%H%x00%ae%x00%at%x00%s";
const REPO_CONCURRENCY: usize = 6;
const VISIBILITY_TIMEOUT_MS: u64 = 15_000;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
struct RepoCommit {
    hash: String,
    /// Author date in ms, like GitHub's contribution graph.
    at: i64,
    subject: String,
    local: bool,
    pushed: bool,
}

#[derive(Debug, Clone)]
struct RepoActivity {
    /// Changes whenever a branch, an origin branch or the author emails change.
    fingerprint: String,
    /// Lowercased emails whose commits count as yours in this repo.
    emails: Vec<String>,
    commits: Vec<RepoCommit>,
    /// `owner/repo` when origin is on github.com.
    github: Option<String>,
    has_origin: bool,
}

struct CollectedEntry {
    repo_id: String,
    project_name: String,
    commit: RepoCommit,
    visibility: Visibility,
}

/// Asks GitHub through `gh`; anything that goes wrong (no gh, no access, offline) is "unknown".
fn gh_visibility(owner_repo: &str) -> Visibility {
    let mut command = Command::new("gh");
    command.args([
        "repo",
        "view",
        owner_repo,
        "--json",
        "visibility",
        "--jq",
        ".visibility",
    ]);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let Ok(mut child) = command.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return Visibility::Unknown;
    };
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= Duration::from_millis(VISIBILITY_TIMEOUT_MS) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Visibility::Unknown;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return Visibility::Unknown,
        }
    };
    if !status.success() {
        return Visibility::Unknown;
    }
    let Some(stdout) = child.stdout.take() else {
        return Visibility::Unknown;
    };
    let mut pipe = std::io::BufReader::new(stdout);
    let mut output = String::new();
    if std::io::Read::read_to_string(&mut pipe, &mut output).is_err() {
        return Visibility::Unknown;
    }
    match output.trim().to_lowercase().as_str() {
        "public" => Visibility::Public,
        // GitHub's "internal" repos aren't visible to the public either.
        "private" | "internal" => Visibility::Private,
        _ => Visibility::Unknown,
    }
}

/// `owner/repo` when the remote's web URL is on github.com, else `None`.
pub fn github_repo_of(remote: &str) -> Option<String> {
    let web = to_web_url(remote)?;
    let rest = web
        .strip_prefix("https://www.github.com/")
        .or_else(|| web.strip_prefix("https://github.com/"))?;
    let mut parts = rest.trim_end_matches('/').split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// `YYYY-MM-DD` in the machine's local time zone.
fn local_day(ms: i64) -> String {
    chrono::Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn parse_commits(out: Option<&String>, emails: &HashSet<String>) -> Vec<RepoCommit> {
    let Some(out) = out else {
        return Vec::new();
    };
    out.split('\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\0').collect();
            let email = fields.get(1)?.to_lowercase();
            if !emails.contains(&email) {
                return None;
            }
            Some(RepoCommit {
                hash: fields.first()?.to_string(),
                at: fields.get(2)?.parse::<i64>().ok()? * 1000,
                subject: fields.get(3).copied().unwrap_or("").to_string(),
                local: true,
                pushed: false,
            })
        })
        .collect()
}

fn project_name(repo: &Repo, config: &HubConfig) -> String {
    config
        .projects
        .get(&repo.rel_path)
        .and_then(|project| project.name.clone())
        .unwrap_or_else(|| repo.name.clone())
}

pub struct ActivityIndex {
    repos: Mutex<HashMap<String, RepoActivity>>,
    visibility: Mutex<HashMap<String, Visibility>>,
    visibility_file: Option<PathBuf>,
    lookup: Arc<dyn Fn(&str) -> Visibility + Send + Sync>,
}

impl ActivityIndex {
    pub fn new(visibility_file: Option<PathBuf>) -> Self {
        Self::with_lookup(visibility_file, Arc::new(gh_visibility))
    }

    pub fn with_lookup(
        visibility_file: Option<PathBuf>,
        lookup: Arc<dyn Fn(&str) -> Visibility + Send + Sync>,
    ) -> Self {
        let index = Self {
            repos: Mutex::new(HashMap::new()),
            visibility: Mutex::new(HashMap::new()),
            visibility_file,
            lookup,
        };
        index.load_visibility();
        index
    }

    /// Repos can be made public or private at any time; called after each fetch of every repo.
    pub fn forget_visibility(&self) {
        self.visibility.lock().unwrap().clear();
    }

    pub fn summary(&self, repos: &[Repo], config: &HubConfig) -> ActivitySummary {
        let (entries, author_emails, activities) = self.collect(repos, config);
        let mut days: HashMap<String, ActivityDay> = HashMap::new();
        let mut by_project: HashMap<String, HashMap<String, i64>> = HashMap::new();
        for entry in &entries {
            let key = local_day(entry.commit.at);
            let day = days
                .entry(key.clone())
                .or_insert(ActivityDay { local: 0, pushed: 0, public: 0, private: 0 });
            if entry.commit.local {
                *by_project
                    .entry(entry.repo_id.clone())
                    .or_default()
                    .entry(key.clone())
                    .or_insert(0) += 1;
                day.local += 1;
            }
            if entry.commit.pushed {
                day.pushed += 1;
                if entry.visibility == Visibility::Public {
                    day.public += 1;
                }
                if entry.visibility == Visibility::Private {
                    day.private += 1;
                }
            }
        }
        let mut years: Vec<i64> = days
            .keys()
            .filter_map(|key| key.get(..4)?.parse().ok())
            .collect();
        years.sort_unstable_by(|a, b| b.cmp(a));
        years.dedup();

        let visibility = self.visibility.lock().unwrap();
        let totals = ActivityTotals {
            projects: repos.len() as i64,
            with_remote: activities.iter().filter(|activity| activity.has_origin).count() as i64,
            public: activities
                .iter()
                .filter_map(|activity| activity.github.as_ref())
                .filter(|github| visibility.get(*github) == Some(&Visibility::Public))
                .count() as i64,
            private: activities
                .iter()
                .filter_map(|activity| activity.github.as_ref())
                .filter(|github| visibility.get(*github) == Some(&Visibility::Private))
                .count() as i64,
        };
        ActivitySummary {
            days,
            years,
            by_project,
            totals,
            author_emails,
        }
    }

    pub fn day(
        &self,
        repos: &[Repo],
        date: &str,
        scope: ActivityScope,
        config: &HubConfig,
    ) -> Vec<DayCommit> {
        let (entries, _, _) = self.collect(repos, config);
        let mut commits: Vec<DayCommit> = entries
            .into_iter()
            .filter(|entry| {
                let in_scope = match scope {
                    ActivityScope::Local => entry.commit.local,
                    ActivityScope::Pushed => entry.commit.pushed,
                };
                in_scope && local_day(entry.commit.at) == date
            })
            .map(|entry| DayCommit {
                project_id: entry.repo_id,
                project_name: entry.project_name,
                hash: entry.commit.hash.clone(),
                short: entry.commit.hash.chars().take(7).collect(),
                subject: entry.commit.subject.clone(),
                at: entry.commit.at,
                local: entry.commit.local,
                pushed: entry.commit.pushed,
                visibility: entry.visibility,
            })
            .collect();
        commits.sort_by(|a, b| b.at.cmp(&a.at));
        commits
    }

    /// Every commit once, owned by the first repo (in `repos` order) that has it, so two clones
    /// of the same repo don't double-count. A commit's flags are merged across the repos.
    fn collect(
        &self,
        repos: &[Repo],
        config: &HubConfig,
    ) -> (Vec<CollectedEntry>, Vec<String>, Vec<RepoActivity>) {
        let global_email = git(Path::new("."), &["config", "--global", "user.email"])
            .map(|email| email.trim().to_string())
            .filter(|email| !email.is_empty());
        let base_emails: Vec<String> = global_email
            .into_iter()
            .chain(config.activity.author_emails.iter().cloned())
            .collect();

        // Load repos a few at a time; git is the bottleneck, not the CPU.
        let next = AtomicUsize::new(0);
        let results: Mutex<Vec<Option<RepoActivity>>> = Mutex::new(vec![None; repos.len()]);
        std::thread::scope(|scope| {
            let workers = repos.len().min(REPO_CONCURRENCY).max(1);
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= repos.len() {
                            break;
                        }
                        let activity = self.load(&repos[index], &base_emails);
                        results.lock().unwrap()[index] = Some(activity);
                    }
                });
            }
        });
        let activities: Vec<RepoActivity> = results
            .into_inner()
            .unwrap()
            .into_iter()
            .map(|activity| activity.expect("every repo is loaded"))
            .collect();
        self.resolve_visibility(&activities);

        let mut seen: HashMap<String, CollectedEntry> = HashMap::new();
        let mut emails: HashSet<String> = HashSet::new();
        let visibility = self.visibility.lock().unwrap();
        for (repo, activity) in repos.iter().zip(activities.iter()) {
            emails.extend(activity.emails.iter().cloned());
            let repo_visibility = activity
                .github
                .as_ref()
                .and_then(|github| visibility.get(github).copied())
                .unwrap_or(Visibility::Unknown);
            for commit in activity.commits.iter().cloned() {
                match seen.get_mut(&commit.hash) {
                    Some(entry) => {
                        entry.commit.local |= commit.local;
                        entry.commit.pushed |= commit.pushed;
                    }
                    None => {
                        seen.insert(
                            commit.hash.clone(),
                            CollectedEntry {
                                repo_id: repo.id.clone(),
                                project_name: project_name(repo, config),
                                commit,
                                visibility: repo_visibility,
                            },
                        );
                    }
                }
            }
        }
        drop(visibility);

        let mut author_emails: Vec<String> = emails.into_iter().collect();
        author_emails.sort();
        (seen.into_values().collect(), author_emails, activities)
    }

    fn load(&self, repo: &Repo, base_emails: &[String]) -> RepoActivity {
        let repo_email = git(&repo.path, &["config", "user.email"]);
        let refs = git(
            &repo.path,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "refs/heads",
                "refs/remotes/origin",
            ],
        );
        let remote = git(&repo.path, &["config", "--get", "remote.origin.url"]);

        let emails: Vec<String> = {
            let mut set: HashSet<String> = HashSet::new();
            for email in std::iter::once(repo_email.as_deref().unwrap_or("").trim())
                .chain(base_emails.iter().map(|email| email.as_str()))
            {
                let email = email.to_lowercase();
                if !email.is_empty() {
                    set.insert(email);
                }
            }
            let mut emails: Vec<String> = set.into_iter().collect();
            emails.sort();
            emails
        };
        let fingerprint = format!("{}\n{}", emails.join(","), refs.unwrap_or_default());

        let key = repo.path.display().to_string();
        if let Some(cached) = self.repos.lock().unwrap().get(&key) {
            if cached.fingerprint == fingerprint {
                return cached.clone();
            }
        }

        let email_set: HashSet<String> = emails.iter().cloned().collect();
        let local_log = git(&repo.path, &["log", COMMIT_FORMAT, "--branches"]);
        // Pushed from somewhere else and not pulled here: on origin, but on no local branch.
        let remote_only_log = git(
            &repo.path,
            &["log", COMMIT_FORMAT, "--remotes=origin", "--not", "--branches"],
        );
        let pushed_list = git(&repo.path, &["rev-list", "--remotes=origin"]);
        let pushed: HashSet<String> = pushed_list
            .map(|list| {
                list.split('\n')
                    .filter(|hash| !hash.is_empty())
                    .map(|hash| hash.to_string())
                    .collect()
            })
            .unwrap_or_default();

        let mut commits = parse_commits(local_log.as_ref(), &email_set);
        for commit in &mut commits {
            commit.pushed = pushed.contains(&commit.hash);
        }
        let mut remote_commits = parse_commits(remote_only_log.as_ref(), &email_set);
        for commit in &mut remote_commits {
            commit.local = false;
            commit.pushed = true;
        }
        commits.extend(remote_commits);

        let activity = RepoActivity {
            fingerprint,
            emails,
            commits,
            github: remote.as_deref().and_then(github_repo_of),
            has_origin: remote.map(|remote| !remote.trim().is_empty()).unwrap_or(false),
        };
        self.repos.lock().unwrap().insert(key, activity.clone());
        activity
    }

    fn resolve_visibility(&self, activities: &[RepoActivity]) {
        let missing: Vec<String> = {
            let cache = self.visibility.lock().unwrap();
            activities
                .iter()
                .filter_map(|activity| activity.github.clone())
                .filter(|github| !cache.contains_key(github))
                .collect::<HashSet<String>>()
                .into_iter()
                .collect()
        };
        if missing.is_empty() {
            return;
        }
        {
            let mut cache = self.visibility.lock().unwrap();
            for github in &missing {
                cache.insert(github.clone(), (self.lookup)(github));
            }
        }
        self.save_visibility();
    }

    fn load_visibility(&self) {
        let Some(file) = &self.visibility_file else {
            return;
        };
        let Ok(saved) = std::fs::read_to_string(file) else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<HashMap<String, Visibility>>(&saved) else {
            return;
        };
        let mut cache = self.visibility.lock().unwrap();
        for (github, value) in saved {
            // "unknown" usually means gh failed; it's worth asking again next run.
            if value != Visibility::Unknown {
                cache.insert(github, value);
            }
        }
    }

    fn save_visibility(&self) {
        let Some(file) = &self.visibility_file else {
            return;
        };
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let cache = self.visibility.lock().unwrap();
        let _ = std::fs::write(
            file,
            serde_json::to_string_pretty(&*cache).unwrap_or_default(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

    fn test_repo(dir: &Path) -> Repo {
        Repo {
            id: "test".to_string(),
            name: "test".to_string(),
            rel_path: "test".to_string(),
            group: String::new(),
            path: dir.to_path_buf(),
        }
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should be available");
        assert!(output.status.success(), "git {args:?} failed");
    }

    #[test]
    fn extracts_github_repos() {
        assert_eq!(github_repo_of("git@github.com:user/repo.git"), Some("user/repo".to_string()));
        assert_eq!(github_repo_of("https://github.com/a/b"), Some("a/b".to_string()));
        assert_eq!(github_repo_of("https://www.github.com/a/b/"), Some("a/b".to_string()));
        assert_eq!(github_repo_of("https://gitlab.com/a/b"), None);
        assert_eq!(github_repo_of("file:///srv/repo"), None);
    }

    #[test]
    fn formats_local_days() {
        let noon = chrono::Local
            .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
            .single()
            .expect("valid local date");
        assert_eq!(local_day(noon.timestamp_millis()), "2026-01-15");
    }

    #[test]
    fn filters_commits_by_author_emails() {
        let mut emails = HashSet::new();
        emails.insert("me@example.com".to_string());
        let out = "aaa\0me@example.com\01700000000\0mine\nbbb\0other@example.com\01700000000\0theirs\n";
        let commits = parse_commits(Some(&out.to_string()), &emails);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].hash, "aaa");
        assert_eq!(commits[0].at, 1_700_000_000_000);
        assert!(commits[0].local);
    }

    #[test]
    fn summarizes_and_lists_day_commits() {
        let dir = temp_test_dir("activity-summary");
        git_ok(&dir, &["init", "-b", "main"]);
        git_ok(&dir, &["config", "user.email", "test@example.com"]);
        git_ok(&dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        git_ok(&dir, &["add", "a.txt"]);
        git_ok(&dir, &["commit", "-m", "one"]);
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        git_ok(&dir, &["add", "b.txt"]);
        git_ok(&dir, &["commit", "-m", "two"]);

        let mut config = HubConfig::default();
        config.activity.author_emails = vec!["test@example.com".to_string()];
        let index = ActivityIndex::with_lookup(None, Arc::new(|_| Visibility::Unknown));

        let repos = vec![test_repo(&dir)];
        let summary = index.summary(&repos, &config);
        assert_eq!(summary.totals.projects, 1);
        assert_eq!(summary.totals.with_remote, 0);
        let today = local_day(
            chrono::Local::now().timestamp_millis(),
        );
        assert_eq!(summary.days.get(&today).map(|day| day.local), Some(2));
        assert_eq!(
            summary.by_project.get("test").and_then(|days| days.get(&today)).copied(),
            Some(2)
        );
        assert!(summary.author_emails.contains(&"test@example.com".to_string()));

        let commits = index.day(&repos, &today, ActivityScope::Local, &config);
        assert_eq!(commits.len(), 2);
        assert!(commits[0].at >= commits[1].at);
        assert_eq!(commits[0].project_name, "test");
        assert_eq!(commits[0].short.len(), 7);

        // A second call hits the fingerprint cache and returns the same data.
        let summary_again = index.summary(&repos, &config);
        assert_eq!(summary_again.totals.projects, summary.totals.projects);

        std::fs::remove_dir_all(&dir).ok();
    }
}