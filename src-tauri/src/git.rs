//! Port of the upstream `server/git.ts`: git introspection and operations.
//! Shells out to the system `git` (same as upstream); a future optimisation can move to
//! libgit2 via the `git2` crate for fewer subprocesses.

use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::types::{
    AttentionItem, AttentionKind, BranchCompare, BranchInfo, BranchList, CommitInfo, GitInfo,
    GraphData, WorktreeRef,
};

const COMMITS_PAGE: i64 = 100;
const GRAPH_LIMIT: i64 = 400;
const LOG_FORMAT: &str = "--format=%H%x00%h%x00%P%x00%an%x00%ct%x00%s";
const BRANCH_FORMAT: &str = "--format=%(refname)%00%(objectname)%00%(committerdate:unix)%00%(upstream:short)%00%(upstream:track,nobracket)%00%(subject)";
const REMOTE_TIMEOUT_MS: u64 = 60_000;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Builds a `git -C <dir>` command; on Windows it runs without a console window.
pub(crate) fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

/// Like upstream `git`: a failure becomes `None`.
pub fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = git_command(dir, args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Like upstream `gitOrThrow`: a failure carries git's own message.
pub fn git_or_throw(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_command(dir, args)
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("git {} failed", args.join(" "))
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// For commands that talk to a remote: prompts are disabled so a missing credential fails
/// instead of hanging, and the timeout bounds an unreachable host. fetch/pull/push report
/// progress and results on stderr, so both streams are returned combined.
fn git_remote(dir: &Path, args: &[&str]) -> Result<String, String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tag = format!("{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
    let out_path = std::env::temp_dir().join(format!("ldl-git-out-{tag}.txt"));
    let err_path = std::env::temp_dir().join(format!("ldl-git-err-{tag}.txt"));

    let out_file = std::fs::File::create(&out_path).map_err(|e| e.to_string())?;
    let err_file = std::fs::File::create(&err_path).map_err(|e| e.to_string())?;
    let mut child = git_command(dir, args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::from(out_file.try_clone().map_err(|e| e.to_string())?))
        .stderr(Stdio::from(err_file.try_clone().map_err(|e| e.to_string())?))
        .spawn()
        .map_err(|e| e.to_string())?;

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= Duration::from_millis(REMOTE_TIMEOUT_MS) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("git {} timed out", args.first().copied().unwrap_or("?")));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error.to_string()),
        }
    };

    let mut out = String::new();
    let mut err = String::new();
    let _ = std::fs::File::open(&out_path).and_then(|mut f| std::io::Read::read_to_string(&mut f, &mut out));
    let _ = std::fs::File::open(&err_path).and_then(|mut f| std::io::Read::read_to_string(&mut f, &mut err));
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);

    if !status.success() {
        return Err(if !err.trim().is_empty() {
            err
        } else if !out.trim().is_empty() {
            out
        } else {
            format!("git {} failed", args.join(" "))
        });
    }
    Ok(format!("{out}{err}").trim().to_string())
}

/// Parses `git worktree list --porcelain` output.
pub fn parse_worktree_list(porcelain: &str) -> Vec<WorktreeRef> {
    let mut entries: Vec<WorktreeRef> = Vec::new();
    for block in porcelain.split("\n\n") {
        let lines: Vec<&str> = block.split('\n').collect();
        let Some(path) = lines.iter().find_map(|line| line.strip_prefix("worktree ")) else {
            continue;
        };
        if lines.contains(&"bare") {
            continue;
        }
        let branch = lines
            .iter()
            .find_map(|line| line.strip_prefix("branch "))
            .map(|branch| {
                branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch)
                    .to_string()
            });
        entries.push(WorktreeRef {
            // git lists the main worktree first.
            path: path.to_string(),
            is_main: entries.is_empty(),
            branch,
        });
    }
    entries
}

pub fn list_worktrees(repo_path: &Path) -> Vec<WorktreeRef> {
    match git(repo_path, &["worktree", "list", "--porcelain"]) {
        None => vec![WorktreeRef {
            path: repo_path.display().to_string(),
            is_main: true,
            branch: None,
        }],
        // Worktrees whose directory was deleted without `git worktree prune` are skipped.
        Some(out) => parse_worktree_list(&out)
            .into_iter()
            .filter(|entry| Path::new(&entry.path).exists())
            .collect(),
    }
}

/// Parses `git status --porcelain=v2 --branch` output.
pub fn parse_status(porcelain_v2: &str) -> (Option<String>, usize, Option<i64>, Option<i64>) {
    let mut branch = None;
    let mut ahead = None;
    let mut behind = None;
    let mut dirty = 0;
    for line in porcelain_v2.split('\n') {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            branch = if head == "(detached)" {
                None
            } else {
                Some(head.to_string())
            };
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            let mut numbers = rest.split_whitespace().filter_map(|token| {
                token
                    .strip_prefix('+')
                    .or_else(|| token.strip_prefix('-'))
                    .and_then(|digits| digits.parse::<i64>().ok())
            });
            ahead = numbers.next();
            behind = numbers.next();
        } else if !line.is_empty() && !line.starts_with('#') {
            dirty += 1;
        }
    }
    (branch, dirty, ahead, behind)
}

pub fn get_git_info(worktree_path: &Path) -> GitInfo {
    let status = git(worktree_path, &["status", "--porcelain=v2", "--branch"]);
    let log = git(worktree_path, &["log", "-1", "--format=%h%x00%s%x00%ct"]);
    let (branch, dirty, ahead, behind) = match &status {
        Some(status) => parse_status(status),
        None => (None, 0, None, None),
    };
    // `git log` fails in a repo with no commits yet.
    let (head, subject, committed_at) = match log.as_deref().map(str::trim) {
        Some(line) if !line.is_empty() => {
            let fields: Vec<&str> = line.split('\0').collect();
            (
                fields
                    .first()
                    .filter(|head| !head.is_empty())
                    .map(|head| head.to_string()),
                fields.get(1).map(|subject| subject.to_string()),
                fields
                    .get(2)
                    .and_then(|seconds| seconds.parse::<i64>().ok())
                    .map(|seconds| seconds * 1000),
            )
        }
        _ => (None, None, None),
    };
    GitInfo {
        branch,
        head,
        subject,
        committed_at,
        dirty,
        ahead,
        behind,
    }
}

/// Commits on HEAD that exist on no remote branch, for a branch that has no upstream yet.
fn unpublished_commits(worktree_path: &Path) -> i64 {
    git(worktree_path, &["rev-list", "--count", "HEAD", "--not", "--remotes"])
        .and_then(|out| out.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

/// What needs a commit, push or pull in a repo. `infos` is `get_git_info` for each entry of
/// `worktrees`. Repos without a remote only ever report uncommitted changes.
pub fn attention_items(
    repo_path: &Path,
    worktrees: &[WorktreeRef],
    infos: &[GitInfo],
) -> Vec<AttentionItem> {
    let mut items: Vec<AttentionItem> = Vec::new();
    let remote = has_remote(repo_path);
    for (worktree, info) in worktrees.iter().zip(infos.iter()) {
        if info.dirty > 0 {
            items.push(AttentionItem {
                kind: AttentionKind::Uncommitted,
                branch: info.branch.clone(),
                worktree: Some(worktree.path.clone()),
                is_main: worktree.is_main,
                count: info.dirty as i64,
                against: None,
            });
        }
        if !remote || info.branch.is_none() {
            continue;
        }
        match (info.ahead, info.behind) {
            (Some(_), Some(_)) => {
                let upstream =
                    current_upstream(Path::new(&worktree.path)).unwrap_or_else(|| "upstream".to_string());
                if let Some(ahead) = info.ahead.filter(|ahead| *ahead > 0) {
                    items.push(AttentionItem {
                        kind: AttentionKind::Unpushed,
                        branch: info.branch.clone(),
                        worktree: Some(worktree.path.clone()),
                        is_main: worktree.is_main,
                        count: ahead,
                        against: Some(upstream.clone()),
                    });
                }
                if let Some(behind) = info.behind.filter(|behind| *behind > 0) {
                    items.push(AttentionItem {
                        kind: AttentionKind::Behind,
                        branch: info.branch.clone(),
                        worktree: Some(worktree.path.clone()),
                        is_main: worktree.is_main,
                        count: behind,
                        against: Some(upstream.clone()),
                    });
                }
            }
            // No upstream: its commits live only here until the branch is published.
            _ => {
                let count = unpublished_commits(Path::new(&worktree.path));
                if count > 0 {
                    items.push(AttentionItem {
                        kind: AttentionKind::Unpublished,
                        branch: info.branch.clone(),
                        worktree: Some(worktree.path.clone()),
                        is_main: worktree.is_main,
                        count,
                        against: None,
                    });
                }
            }
        }
    }

    if remote {
        // Branches nobody has checked out can still be ahead of or behind their upstream.
        let held_by: HashSet<String> =
            worktrees.iter().filter_map(|wt| wt.branch.clone()).collect();
        if let Some(out) = git(repo_path, &["for-each-ref", BRANCH_FORMAT, "refs/heads"]) {
            for branch in parse_branches(&out) {
                if held_by.contains(&branch.name) {
                    continue;
                }
                let Some(compare) = branch.compare else {
                    continue;
                };
                if compare.ahead > 0 {
                    items.push(AttentionItem {
                        kind: AttentionKind::Unpushed,
                        branch: Some(branch.name.clone()),
                        worktree: None,
                        is_main: false,
                        count: compare.ahead,
                        against: Some(compare.against.clone()),
                    });
                }
                if compare.behind > 0 {
                    items.push(AttentionItem {
                        kind: AttentionKind::Behind,
                        branch: Some(branch.name.clone()),
                        worktree: None,
                        is_main: false,
                        count: compare.behind,
                        against: Some(compare.against.clone()),
                    });
                }
            }
        }
    }

    let order = |kind: AttentionKind| match kind {
        AttentionKind::Uncommitted => 0,
        AttentionKind::Unpushed => 1,
        AttentionKind::Unpublished => 2,
        AttentionKind::Behind => 3,
    };
    let where_ = |item: &AttentionItem| {
        if item.is_main {
            0
        } else if item.worktree.is_some() {
            1
        } else {
            2
        }
    };
    items.sort_by(|a, b| {
        order(a.kind)
            .cmp(&order(b.kind))
            .then_with(|| where_(a).cmp(&where_(b)))
    });
    items
}

/// Converts a git remote URL to its web UI URL, e.g. `git@github.com:user/repo.git` ->
/// `https://github.com/user/repo`. Credentials embedded in the URL are stripped.
pub fn to_web_url(remote: &str) -> Option<String> {
    let trimmed = remote.trim();
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let trimmed = trimmed.strip_prefix("ssh://").unwrap_or(trimmed);
    if let Some(rest) = trimmed.strip_prefix("git@") {
        if let Some(separator) = rest.find([':', '/']) {
            let host = &rest[..separator];
            let path = &rest[separator + 1..];
            return Some(format!("https://{host}/{path}"));
        }
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Some(strip_credentials(trimmed));
    }
    None
}

/// Removes `//user[:pass]@` from the start of the authority section of a URL.
fn strip_credentials(url: &str) -> String {
    let bytes = url.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] == b'/' && bytes[index + 1] == b'/' {
            let mut scan = index + 2;
            while scan < bytes.len() && bytes[scan] != b'@' && bytes[scan] != b'/' {
                scan += 1;
            }
            if scan < bytes.len() && bytes[scan] == b'@' {
                return format!("{}//{}", &url[..index], &url[scan + 1..]);
            }
            index = scan;
        } else {
            index += 1;
        }
    }
    url.to_string()
}

pub fn get_remote_url(repo_path: &Path) -> Option<String> {
    git(repo_path, &["config", "--get", "remote.origin.url"])
        .and_then(|remote| to_web_url(&remote))
}

/// Reads `%(upstream:track,nobracket)`, e.g. "ahead 2, behind 1"; "gone" means no upstream.
pub fn parse_track(track: &str, upstream: &str) -> Option<BranchCompare> {
    if upstream.is_empty() || track == "gone" {
        return None;
    }
    Some(BranchCompare {
        against: upstream.to_string(),
        ahead: number_after(track, "ahead "),
        behind: number_after(track, "behind "),
    })
}

fn number_after(text: &str, prefix: &str) -> i64 {
    let Some(rest) = text.split_once(prefix).map(|(_, rest)| rest) else {
        return 0;
    };
    rest.chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

/// Finds the branch a detached HEAD came from: the newest reflog "checkout: moving from X to Y"
/// whose X is still a local branch.
pub fn parse_previous_branch(reflog: &str, local_branches: &HashSet<String>) -> Option<String> {
    for line in reflog.split('\n') {
        if let Some(rest) = line.strip_prefix("checkout: moving from ") {
            if let Some(from) = rest.split_whitespace().next() {
                if local_branches.contains(from) {
                    return Some(from.to_string());
                }
            }
        }
    }
    None
}

/// Parses `git for-each-ref` output (see `BRANCH_FORMAT`).
pub fn parse_branches(out: &str) -> Vec<BranchInfo> {
    let mut branches: Vec<BranchInfo> = Vec::new();
    for line in out.split('\n') {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split('\0').collect();
        let Some(refname) = fields.first().copied() else {
            continue;
        };
        // `refs/remotes/origin/HEAD` is a pointer to the default branch, not a branch.
        if refname.ends_with("/HEAD") {
            continue;
        }
        let remote = refname.starts_with("refs/remotes/");
        let name = refname
            .strip_prefix("refs/heads/")
            .or_else(|| refname.strip_prefix("refs/remotes/"))
            .unwrap_or(refname);
        let upstream = fields.get(3).copied().filter(|upstream| !upstream.is_empty());
        branches.push(BranchInfo {
            name: name.to_string(),
            remote,
            head: fields.get(1).copied().unwrap_or("").to_string(),
            subject: fields.get(5).copied().unwrap_or("").to_string(),
            committed_at: fields
                .get(2)
                .and_then(|seconds| seconds.parse::<i64>().ok())
                .unwrap_or(0)
                * 1000,
            upstream: upstream.map(|upstream| upstream.to_string()),
            checked_out_in: None,
            dirty: None,
            compare: if remote {
                None
            } else {
                parse_track(fields.get(4).copied().unwrap_or(""), upstream.unwrap_or(""))
            },
        });
    }
    branches
}

pub fn parse_log(out: &str) -> Vec<CommitInfo> {
    out.split('\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let fields: Vec<&str> = line.split('\0').collect();
            CommitInfo {
                hash: fields.first().copied().unwrap_or("").to_string(),
                short: fields.get(1).copied().unwrap_or("").to_string(),
                parents: fields
                    .get(2)
                    .copied()
                    .unwrap_or("")
                    .split(' ')
                    .filter(|parent| !parent.is_empty())
                    .map(|parent| parent.to_string())
                    .collect(),
                author: fields.get(3).copied().unwrap_or("").to_string(),
                committed_at: fields
                    .get(4)
                    .and_then(|seconds| seconds.parse::<i64>().ok())
                    .unwrap_or(0)
                    * 1000,
                subject: fields.get(5).copied().unwrap_or("").to_string(),
            }
        })
        .collect()
}

fn full_ref(branch: &BranchInfo) -> String {
    format!(
        "refs/{}s/{}",
        if branch.remote { "remotes" } else { "heads" },
        branch.name
    )
}

fn read_branches(cwd: &Path) -> Result<Vec<BranchInfo>, String> {
    let out = git_or_throw(
        cwd,
        &["for-each-ref", BRANCH_FORMAT, "refs/heads", "refs/remotes"],
    )?;
    Ok(parse_branches(&out))
}

/// Every local and remote branch, with which worktree (if any) has it and how dirty that is.
pub fn list_branches(
    worktree_path: &Path,
    worktrees: &[WorktreeRef],
) -> Result<BranchList, String> {
    let mut branches = read_branches(worktree_path)?;
    let current = get_git_info(worktree_path);
    let worktree_path_string = worktree_path.display().to_string();

    for branch in &mut branches {
        if branch.remote {
            continue;
        }
        if let Some(holder) = worktrees
            .iter()
            .find(|wt| wt.branch.as_deref() == Some(branch.name.as_str()))
        {
            branch.checked_out_in = Some(holder.path.clone());
            branch.dirty = Some(if holder.path == worktree_path_string {
                current.dirty
            } else {
                get_git_info(Path::new(&holder.path)).dirty
            });
        }
    }

    let local_names: HashSet<String> = branches
        .iter()
        .filter(|branch| !branch.remote)
        .map(|branch| branch.name.clone())
        .collect();
    let default_branch = find_default_branch(worktree_path, &local_names);
    if let Some(default_branch) = &default_branch {
        for branch in &mut branches {
            if branch.remote || branch.name == *default_branch {
                continue;
            }
            branch.compare = compare_branches(worktree_path, default_branch, &full_ref(branch))?;
        }
    }

    branches.sort_by(|a, b| {
        b.remote
            .cmp(&a.remote)
            .then_with(|| {
                (current.branch.as_deref() == Some(b.name.as_str()))
                    .cmp(&(current.branch.as_deref() == Some(a.name.as_str())))
            })
            .then_with(|| {
                (default_branch.as_deref() == Some(b.name.as_str()))
                    .cmp(&(default_branch.as_deref() == Some(a.name.as_str())))
            })
            .then_with(|| b.committed_at.cmp(&a.committed_at))
    });

    let head = git(worktree_path, &["rev-parse", "HEAD"])
        .map(|head| head.trim().to_string())
        .filter(|head| !head.is_empty());
    let previous_branch = if current.branch.is_none() {
        git(worktree_path, &["reflog", "-n500", "--format=%gs"])
            .and_then(|reflog| parse_previous_branch(&reflog, &local_names))
    } else {
        None
    };

    Ok(BranchList {
        current: current.branch,
        head,
        default_branch,
        previous_branch,
        branches,
    })
}

fn find_default_branch(cwd: &Path, local_names: &HashSet<String>) -> Option<String> {
    let origin_head = git(cwd, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .map(|head| head.trim().to_string())
        .filter(|head| !head.is_empty());
    if let Some(origin_head) = origin_head {
        let from_origin = origin_head.strip_prefix("origin/").unwrap_or(&origin_head);
        if local_names.contains(from_origin) {
            return Some(from_origin.to_string());
        }
    }
    ["main", "master"]
        .into_iter()
        .find(|name| local_names.contains(*name))
        .map(|name| name.to_string())
}

/// Counts commits `ref` has that local `base` doesn't (ahead) and the reverse (behind).
fn compare_branches(
    cwd: &Path,
    base: &str,
    reference: &str,
) -> Result<Option<BranchCompare>, String> {
    let spec = format!("refs/heads/{base}...{reference}");
    Ok(git(
        cwd,
        &[
            "rev-list",
            "--left-right",
            "--count",
            "--end-of-options",
            &spec,
        ],
    )
    .map(|out| {
        let mut numbers = out.trim().split_whitespace();
        let behind = numbers.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        let ahead = numbers.next().and_then(|n| n.parse().ok()).unwrap_or(0);
        BranchCompare {
            against: base.to_string(),
            ahead,
            behind,
        }
    }))
}

/// A page of commits on `ref` (a branch name from `listBranches`, or `HEAD`).
pub fn list_commits(
    worktree_path: &Path,
    reference: &str,
    skip: i64,
) -> Result<Vec<CommitInfo>, String> {
    let target;
    if reference != "HEAD" {
        let branch = read_branches(worktree_path)?
            .into_iter()
            .find(|branch| branch.name == reference);
        let Some(branch) = branch else {
            return Err(format!("Unknown branch \"{reference}\""));
        };
        target = full_ref(&branch);
    } else {
        target = "HEAD".to_string();
    }
    let skip = skip.max(0);
    Ok(
        match git(
            worktree_path,
            &[
                "log",
                LOG_FORMAT,
                &format!("-n{COMMITS_PAGE}"),
                &format!("--skip={skip}"),
                "--end-of-options",
                &target,
            ],
        ) {
            Some(out) => parse_log(&out),
            // `git log` fails in a repo with no commits yet.
            None => Vec::new(),
        },
    )
}

pub fn get_graph(
    worktree_path: &Path,
    worktrees: &[WorktreeRef],
) -> Result<GraphData, String> {
    let list = list_branches(worktree_path, worktrees)?;
    let commits = match &list.head {
        Some(_) => git(
            worktree_path,
            &[
                "log",
                LOG_FORMAT,
                "--topo-order",
                &format!("-n{GRAPH_LIMIT}"),
                "--branches",
                "--remotes",
                "HEAD",
            ],
        )
        .map(|out| parse_log(&out))
        .unwrap_or_default(),
        None => Vec::new(),
    };
    Ok(GraphData {
        commits,
        branches: list.branches,
        head: list.head,
    })
}

fn is_commit_hash(text: &str) -> bool {
    let length = text.len();
    length >= 4 && length <= 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Switches a worktree to a branch or (detached) commit. Names are only ever ones `git
/// for-each-ref` reported, and commits must look like a hash, so no user text reaches git as an
/// option. Uncommitted changes block the switch so nothing is carried over or lost.
pub fn checkout(
    worktree_path: &Path,
    worktrees: &[WorktreeRef],
    branch: Option<&str>,
    commit: Option<&str>,
) -> Result<(), String> {
    let info = get_git_info(worktree_path);
    if info.dirty > 0 {
        return Err(format!(
            "Commit or discard {} uncommitted change{} first",
            info.dirty,
            if info.dirty == 1 { "" } else { "s" }
        ));
    }

    if let Some(commit) = commit {
        if !is_commit_hash(commit) {
            return Err("Invalid commit hash".to_string());
        }
        let hash = git_or_throw(
            worktree_path,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{commit}^{{commit}}"),
            ],
        )?
        .trim()
        .to_string();
        git_or_throw(worktree_path, &["switch", "--detach", &hash])?;
        return Ok(());
    }

    let Some(branch_name) = branch else {
        return Err("Expected a branch or a commit".to_string());
    };
    let branches = read_branches(worktree_path)?;
    let Some(picked) = branches.iter().find(|branch| branch.name == branch_name) else {
        return Err(format!("Unknown branch \"{branch_name}\""));
    };

    // A remote branch is checked out through its local branch, created to track it if needed.
    let local_name = if picked.remote {
        picked
            .name
            .split_once('/')
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_else(|| picked.name.clone())
    } else {
        picked.name.clone()
    };
    if let Some(local) = branches
        .iter()
        .find(|branch| !branch.remote && branch.name == local_name)
    {
        if info.branch.as_deref() == Some(local.name.as_str()) {
            return Ok(());
        }
        if let Some(holder) = worktrees.iter().find(|wt| {
            wt.branch.as_deref() == Some(local.name.as_str())
                && wt.path != worktree_path.display().to_string()
        }) {
            return Err(format!("\"{}\" is checked out in {}", local.name, holder.path));
        }
        git_or_throw(worktree_path, &["switch", &local.name])?;
    } else {
        git_or_throw(worktree_path, &["switch", "--track", &picked.name])?;
    }
    Ok(())
}

pub fn has_remote(repo_path: &Path) -> bool {
    git(repo_path, &["remote"])
        .map(|remote| !remote.trim().is_empty())
        .unwrap_or(false)
}

/// Updates every remote's branches; worktrees share them, so this runs once per repo.
pub fn fetch_repo(repo_path: &Path) -> Result<(), String> {
    if !has_remote(repo_path) {
        return Ok(());
    }
    git_remote(repo_path, &["fetch", "--all", "--prune", "--quiet"])?;
    Ok(())
}

fn current_upstream(worktree_path: &Path) -> Option<String> {
    git(worktree_path, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .map(|out| out.trim().to_string())
        .filter(|out| !out.is_empty())
}

/// Fast-forwards the current branch; a diverged branch is git's error, left to a terminal.
pub fn pull(worktree_path: &Path) -> Result<(), String> {
    let info = get_git_info(worktree_path);
    let Some(branch) = info.branch else {
        return Err("Switch to a branch before pulling".to_string());
    };
    if current_upstream(worktree_path).is_none() {
        return Err(format!("\"{branch}\" has no upstream branch to pull from"));
    }
    git_remote(worktree_path, &["pull", "--ff-only", "--quiet"])?;
    Ok(())
}

/// Pushes the current branch, setting `origin` as its upstream the first time. Never forces.
pub fn push(worktree_path: &Path) -> Result<(), String> {
    let info = get_git_info(worktree_path);
    let Some(branch) = info.branch else {
        return Err("Switch to a branch before pushing".to_string());
    };
    if current_upstream(worktree_path).is_some() {
        git_remote(worktree_path, &["push", "--quiet"])?;
        return Ok(());
    }
    let remotes: Vec<String> = git(worktree_path, &["remote"])
        .map(|remote| remote.split('\n').map(|remote| remote.to_string()).collect())
        .unwrap_or_default();
    if !remotes.iter().any(|remote| remote == "origin") {
        return Err("This repo has no \"origin\" remote".to_string());
    }
    git_remote(
        worktree_path,
        &["push", "--quiet", "-u", "origin", "--end-of-options", &branch],
    )?;
    Ok(())
}

/// Stages everything (including untracked files) and commits it.
pub fn commit_all(worktree_path: &Path, message: &str) -> Result<String, String> {
    if message.trim().is_empty() {
        return Err("A commit message is required".to_string());
    }
    let info = get_git_info(worktree_path);
    if info.dirty == 0 {
        return Err("Nothing to commit".to_string());
    }
    git_or_throw(worktree_path, &["add", "-A"])?;
    git_or_throw(worktree_path, &["commit", "-m", message.trim()])?;
    Ok(git_or_throw(worktree_path, &["rev-parse", "--short", "HEAD"])?
        .trim()
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

    #[test]
    fn parses_worktree_list() {
        let porcelain = "worktree F:/proj\nHEAD abc123\nbranch refs/heads/main\n\nworktree F:/proj-wt\nHEAD def456\nbranch refs/heads/feature\n";
        let worktrees = parse_worktree_list(porcelain);
        assert_eq!(worktrees.len(), 2);
        assert!(worktrees[0].is_main);
        assert_eq!(worktrees[0].branch.as_deref(), Some("main"));
        assert!(!worktrees[1].is_main);
        assert_eq!(worktrees[1].branch.as_deref(), Some("feature"));
    }

    #[test]
    fn parses_worktree_list_detached_and_bare() {
        let porcelain = "worktree /bare\nbare\n\nworktree /detached\nHEAD abc\n";
        let worktrees = parse_worktree_list(porcelain);
        assert_eq!(worktrees.len(), 1);
        assert_eq!(worktrees[0].branch, None);
    }

    #[test]
    fn parses_status_v2() {
        let (branch, dirty, ahead, behind) =
            parse_status("# branch.head main\n# branch.ab +2 -1\nM  a.txt\n?? b.txt\n");
        assert_eq!(branch.as_deref(), Some("main"));
        assert_eq!(dirty, 2);
        assert_eq!(ahead, Some(2));
        assert_eq!(behind, Some(1));

        let (branch, dirty, ahead, behind) = parse_status("# branch.head (detached)\n# branch.oid abc\n");
        assert_eq!(branch, None);
        assert_eq!(dirty, 0);
        assert_eq!(ahead, None);
        assert_eq!(behind, None);
    }

    #[test]
    fn parses_track() {
        let compare = parse_track("ahead 2, behind 1", "origin/main").unwrap();
        assert_eq!(compare.against, "origin/main");
        assert_eq!(compare.ahead, 2);
        assert_eq!(compare.behind, 1);
        assert_eq!(parse_track("gone", "origin/main"), None);
        assert_eq!(parse_track("ahead 1", ""), None);
        assert_eq!(parse_track("", "origin/main").unwrap().ahead, 0);
    }

    #[test]
    fn parses_branches() {
        let line = |refname: &str, head: &str, when: &str, upstream: &str, track: &str, subject: &str| {
            format!("{refname}\0{head}\0{when}\0{upstream}\0{track}\0{subject}")
        };
        let out = format!(
            "{}\n{}\n{}\n",
            line("refs/heads/main", "aaa", "1700000000", "", "", "init"),
            line("refs/heads/feature", "bbb", "1700000100", "origin/main", "ahead 1", "wip"),
            line("refs/remotes/origin/HEAD", "aaa", "1700000000", "", "", "pointer"),
        );
        let branches = parse_branches(&out);
        assert_eq!(branches.len(), 2); // origin/HEAD is skipped
        let main = &branches[0];
        assert_eq!(main.name, "main");
        assert!(!main.remote);
        assert_eq!(main.committed_at, 1_700_000_000_000);
        assert_eq!(main.compare, None);
        let feature = &branches[1];
        assert_eq!(feature.name, "feature");
        assert_eq!(feature.upstream.as_deref(), Some("origin/main"));
        assert_eq!(feature.compare.as_ref().unwrap().ahead, 1);
    }

    #[test]
    fn parses_log() {
        let out = format!("full1\0s1\0p1 p2\0Author\01700000000\0Subject one\nfull2\0s2\0\0Author\01700000100\0\n");
        let commits = parse_log(&out);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].hash, "full1");
        assert_eq!(commits[0].parents, vec!["p1", "p2"]);
        assert_eq!(commits[0].committed_at, 1_700_000_000_000);
        assert_eq!(commits[1].parents, Vec::<String>::new());
        assert_eq!(commits[1].subject, "");
    }

    #[test]
    fn converts_remote_urls() {
        assert_eq!(
            to_web_url("git@github.com:user/repo.git"),
            Some("https://github.com/user/repo".to_string())
        );
        assert_eq!(
            to_web_url("ssh://git@github.com/user/repo.git"),
            Some("https://github.com/user/repo".to_string())
        );
        assert_eq!(
            to_web_url("https://token@github.com/user/repo.git"),
            Some("https://github.com/user/repo".to_string())
        );
        assert_eq!(to_web_url("https://github.com/user/repo"), Some("https://github.com/user/repo".to_string()));
        assert_eq!(to_web_url("file:///srv/repo"), None);
    }

    #[test]
    fn finds_previous_branch_from_reflog() {
        let mut locals = HashSet::new();
        locals.insert("main".to_string());
        locals.insert("feature".to_string());
        let reflog = "checkout: moving from feature to main\ncheckout: moving from HEAD~1 to HEAD\n";
        assert_eq!(parse_previous_branch(reflog, &locals).as_deref(), Some("feature"));
        locals.remove("feature");
        assert_eq!(parse_previous_branch(reflog, &locals), None);
    }

    #[test]
    fn reports_branch_and_dirty_count() {
        let dir = temp_test_dir("git-info");
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&dir, &["config", "user.email", "test@example.com"]);
        run_git(&dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        run_git(&dir, &["add", "a.txt"]);
        run_git(&dir, &["commit", "-m", "init"]);

        let info = get_git_info(&dir);
        assert_eq!(info.branch.as_deref(), Some("main"));
        assert_eq!(info.dirty, 0);
        assert!(info.head.is_some());
        assert!(info.committed_at.is_some());

        std::fs::write(dir.join("b.txt"), "b").unwrap();
        assert_eq!(get_git_info(&dir).dirty, 1);

        let worktrees = list_worktrees(&dir);
        assert_eq!(worktrees.len(), 1);
        assert!(worktrees[0].is_main);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn non_repo_is_graceful() {
        let dir = temp_test_dir("git-norepo");
        let info = get_git_info(&dir);
        assert_eq!(info.branch, None);
        assert_eq!(info.dirty, 0);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let output = git_command(dir, args).output().expect("git should be available");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}