//! DTOs mirroring `shared/types.ts` — the JSON shapes the web UI consumes.
//! Field names serialize as camelCase to match the TypeScript types exactly.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    Service,
    Setup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    Out,
    Err,
    Sys,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunInfo {
    pub id: String,
    pub project_id: String,
    pub worktree: String,
    pub name: String,
    pub kind: RunKind,
    pub command: String,
    pub cwd: String,
    pub port: Option<i64>,
    pub url: Option<String>,
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogLine {
    pub stream: LogStream,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ServiceDef {
    pub name: String,
    /// Directory relative to the worktree root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Shell command; `{port}` and `{ports.<service>}` are filled in at launch.
    pub command: String,
    /// Ports are allocated from `defaultPort + 1` upwards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_port: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<HashMap<String, String>>,
    /// Show an "Open" link for this service (http://localhost:{port} unless `url` is set).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetupStep {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub command: String,
    /// Path (relative to the worktree) this step produces; its absence means the step is needed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creates: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitInfo {
    /// null when HEAD is detached.
    pub branch: Option<String>,
    pub head: Option<String>,
    pub subject: Option<String>,
    /// Milliseconds since epoch.
    pub committed_at: Option<i64>,
    pub dirty: usize,
    pub ahead: Option<i64>,
    pub behind: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchCompare {
    pub against: String,
    pub ahead: i64,
    pub behind: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchInfo {
    /// Short name: `main`, or `origin/main` for a remote branch.
    pub name: String,
    pub remote: bool,
    pub head: String,
    pub subject: String,
    /// Milliseconds since epoch.
    pub committed_at: i64,
    pub upstream: Option<String>,
    /// Worktree that has this branch checked out (local branches only).
    pub checked_out_in: Option<String>,
    /// Uncommitted changes in that worktree; null when it isn't checked out.
    pub dirty: Option<usize>,
    pub compare: Option<BranchCompare>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchList {
    /// null when HEAD is detached.
    pub current: Option<String>,
    pub head: Option<String>,
    /// `main`/`master` or whatever origin/HEAD points at; null when none of those exist.
    pub default_branch: Option<String>,
    /// While HEAD is detached: the branch it was detached from, to go back to.
    pub previous_branch: Option<String>,
    pub branches: Vec<BranchInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitInfo {
    pub hash: String,
    pub short: String,
    pub parents: Vec<String>,
    pub author: String,
    /// Milliseconds since epoch.
    pub committed_at: i64,
    pub subject: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphData {
    pub commits: Vec<CommitInfo>,
    pub branches: Vec<BranchInfo>,
    pub head: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeRef {
    pub path: String,
    pub is_main: bool,
    /// null when HEAD is detached.
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeInfo {
    pub path: String,
    pub is_main: bool,
    pub branch: Option<String>,
    pub git: GitInfo,
    pub services: Vec<ServiceDef>,
    pub setup: Vec<SetupStep>,
    /// Setup steps whose `creates` path is missing.
    pub missing: Vec<String>,
    /// `creates` paths that exist, i.e. what Uninstall would delete.
    pub installed: Vec<String>,
    pub docs: Vec<String>,
    pub runs: Vec<RunInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UncommittedCheckout {
    pub path: String,
    pub is_main: bool,
    pub branch: Option<String>,
    pub dirty: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttentionKind {
    Uncommitted,
    Unpushed,
    Unpublished,
    Behind,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttentionItem {
    pub kind: AttentionKind,
    /// null when HEAD is detached.
    pub branch: Option<String>,
    /// The checkout to open; null for a branch that isn't checked out anywhere.
    pub worktree: Option<String>,
    pub is_main: bool,
    /// Files for `uncommitted`, commits for the rest.
    pub count: i64,
    /// Upstream the commits are counted against; null for `uncommitted` and `unpublished`.
    pub against: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSummary {
    pub id: String,
    pub name: String,
    pub rel_path: String,
    pub group: String,
    pub path: String,
    pub description: Option<String>,
    pub stack: Vec<String>,
    pub github_url: Option<String>,
    pub git: GitInfo,
    pub worktrees: Vec<WorktreeRef>,
    pub service_names: Vec<String>,
    /// A main-checkout service has a page to open (`open` or `url` set).
    pub has_page: bool,
    pub needs_install: bool,
    /// Every checkout (main or worktree) that has uncommitted changes.
    pub uncommitted: Vec<UncommittedCheckout>,
    /// Everything that needs a commit, push or pull, for the Overview's Needs Attention list.
    pub attention: Vec<AttentionItem>,
    /// One bucket per project, e.g. "Next.js" or "Full-stack (Python + JS)".
    pub stack_category: String,
    pub runs: Vec<RunInfo>,
}

/// `ProjectSummary` with `worktrees` widened to `WorktreeInfo` (mirrors
/// `interface ProjectDetail extends ProjectSummary`). Written out explicitly because
/// `#[serde(flatten)]` plus a same-named field would emit the key twice.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDetail {
    pub id: String,
    pub name: String,
    pub rel_path: String,
    pub group: String,
    pub path: String,
    pub description: Option<String>,
    pub stack: Vec<String>,
    pub github_url: Option<String>,
    pub git: GitInfo,
    pub worktrees: Vec<WorktreeInfo>,
    pub service_names: Vec<String>,
    pub has_page: bool,
    pub needs_install: bool,
    pub uncommitted: Vec<UncommittedCheckout>,
    pub attention: Vec<AttentionItem>,
    pub stack_category: String,
    pub runs: Vec<RunInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    Public,
    Private,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityDay {
    /// Commits on any local branch.
    pub local: i64,
    /// Commits on one of origin's branches; `public` + `private` ≤ `pushed`.
    pub pushed: i64,
    pub public: i64,
    pub private: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityTotals {
    pub projects: i64,
    pub with_remote: i64,
    pub public: i64,
    pub private: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivitySummary {
    /// Keyed by local date, `YYYY-MM-DD`; days without commits are left out.
    pub days: HashMap<String, ActivityDay>,
    /// Years that have any commits, newest first.
    pub years: Vec<i64>,
    /// Local commits per project per day, for per-stack and per-project views.
    pub by_project: HashMap<String, HashMap<String, i64>>,
    pub totals: ActivityTotals,
    pub author_emails: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActivityScope {
    Local,
    Pushed,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DayCommit {
    pub project_id: String,
    pub project_name: String,
    pub hash: String,
    pub short: String,
    pub subject: String,
    /// Milliseconds since epoch.
    pub at: i64,
    pub local: bool,
    pub pushed: bool,
    pub visibility: Visibility,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Typechange,
    Conflicted,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFile {
    pub path: String,
    /// The old path of a rename.
    pub orig_path: Option<String>,
    pub status: ChangeStatus,
    pub additions: i64,
    pub deletions: i64,
    pub binary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffKind {
    Context,
    Add,
    Del,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffLine {
    pub kind: DiffKind,
    pub text: String,
    pub old_no: Option<i64>,
    pub new_no: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffHunk {
    pub old_start: i64,
    pub new_start: i64,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    pub hunks: Vec<DiffHunk>,
    pub binary: bool,
    /// The diff was too long to send.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchState {
    pub running: bool,
    /// Milliseconds since epoch.
    pub last_fetch_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubMeta {
    pub home: String,
    pub roots: Vec<String>,
    pub config_path: String,
    pub can: OpenCapabilities,
    pub fetch: FetchState,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCapabilities {
    pub vscode: bool,
    pub explorer: bool,
    pub terminal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenTarget {
    Vscode,
    Explorer,
    Terminal,
}