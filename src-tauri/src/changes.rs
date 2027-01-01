//! Port of the upstream `server/changes.ts`: working-tree changes and file diffs.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::git::{git, git_command, git_or_throw};
use crate::types::{ChangeStatus, ChangedFile, DiffHunk, DiffKind, DiffLine, FileDiff};

/// git's well-known empty tree, which stands in for HEAD in a repo with no commits yet.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// Untracked files bigger than this are listed without a line count.
const MAX_COUNTED_BYTES: u64 = 256 * 1024;
const MAX_DIFF_LINES: usize = 5000;
/// Diffs bigger than this are flagged as cut (the UI truncates lines on top of this).
const MAX_DIFF_BYTES: usize = 8 * 1024 * 1024;
/// Enough context to show a whole file.
const FULL_CONTEXT: &str = "-U100000";

fn status_of(xy: &str) -> ChangeStatus {
    let mut chars = xy.chars();
    let index = chars.next().unwrap_or(' ');
    let tree = chars.next().unwrap_or(' ');
    if index == 'R' || tree == 'R' {
        ChangeStatus::Renamed
    } else if index == 'A' {
        ChangeStatus::Added
    } else if index == 'D' || tree == 'D' {
        ChangeStatus::Deleted
    } else if index == 'T' || tree == 'T' {
        ChangeStatus::Typechange
    } else {
        ChangeStatus::Modified
    }
}

#[derive(Debug, Clone)]
pub struct StatusEntry {
    pub path: String,
    pub orig_path: Option<String>,
    pub status: ChangeStatus,
}

/// Parses `git status --porcelain=v2 -z`; ignored files and branch headers are skipped.
/// The field is split whole (the record-type prefix included), matching upstream's indices:
/// XY is `parts[1]`, and the path starts at `parts[8]` (`1 `), `parts[9]` (`2 `), or
/// `parts[10]` (`u `). A rename's original path follows as its own NUL-separated field.
pub fn parse_status_entries(out: &str) -> Vec<StatusEntry> {
    let fields: Vec<&str> = out.split('\0').collect();
    let mut entries: Vec<StatusEntry> = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let field = fields[index];
        if field.starts_with("1 ") {
            // 1 XY sub mH mI mW hH hI path
            let parts: Vec<&str> = field.split(' ').collect();
            entries.push(StatusEntry {
                path: parts.get(8..).map(|parts| parts.join(" ")).unwrap_or_default(),
                orig_path: None,
                status: status_of(parts.get(1).copied().unwrap_or("")),
            });
        } else if field.starts_with("2 ") {
            // 2 XY sub mH mI mW hH hI Xscore path, then the original path as its own field.
            let parts: Vec<&str> = field.split(' ').collect();
            index += 1;
            entries.push(StatusEntry {
                path: parts.get(9..).map(|parts| parts.join(" ")).unwrap_or_default(),
                orig_path: fields.get(index).map(|path| path.to_string()),
                status: status_of(parts.get(1).copied().unwrap_or("")),
            });
        } else if field.starts_with("u ") {
            // u XY sub m1 m2 m3 mW h1 h2 h3 path
            let parts: Vec<&str> = field.split(' ').collect();
            entries.push(StatusEntry {
                path: parts.get(10..).map(|parts| parts.join(" ")).unwrap_or_default(),
                orig_path: None,
                status: ChangeStatus::Conflicted,
            });
        } else if let Some(path) = field.strip_prefix("? ") {
            entries.push(StatusEntry {
                path: path.to_string(),
                orig_path: None,
                status: ChangeStatus::Untracked,
            });
        }
        index += 1;
    }
    entries
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Numstat {
    pub additions: i64,
    pub deletions: i64,
    pub binary: bool,
}

/// Parses `git diff --numstat -z`, keyed by the new path. Binary files report `-`.
pub fn parse_numstat(out: &str) -> HashMap<String, Numstat> {
    let mut stats: HashMap<String, Numstat> = HashMap::new();
    let fields: Vec<&str> = out.split('\0').collect();
    let mut index = 0;
    while index < fields.len() {
        let mut columns = fields[index].splitn(3, '\t');
        if let (Some(additions), Some(deletions), Some(path)) =
            (columns.next(), columns.next(), columns.next())
        {
            let binary = additions == "-";
            let stat = Numstat {
                additions: if binary { 0 } else { additions.parse().unwrap_or(0) },
                deletions: if binary { 0 } else { deletions.parse().unwrap_or(0) },
                binary,
            };
            if path.is_empty() {
                // A rename has an empty path here, followed by the old and new paths as separate fields.
                index += 2;
                if let Some(new_path) = fields.get(index) {
                    stats.insert((*new_path).to_string(), stat);
                }
            } else {
                stats.insert(path.to_string(), stat);
            }
        }
        index += 1;
    }
    stats
}

fn count_untracked(worktree: &Path, path: &str) -> Numstat {
    let none = Numstat::default();
    // lstat semantics: a symlink is not a regular file.
    let Ok(metadata) = std::fs::symlink_metadata(worktree.join(path)) else {
        return none;
    };
    if !metadata.is_file() || metadata.len() > MAX_COUNTED_BYTES {
        return none;
    }
    let Ok(data) = std::fs::read(worktree.join(path)) else {
        return none;
    };
    if data.iter().take(8000).any(|byte| *byte == 0) {
        return Numstat { binary: true, ..none };
    }
    if data.is_empty() {
        return none;
    }
    let newlines = data.iter().filter(|byte| **byte == b'\n').count();
    let last_is_newline = data.last() == Some(&b'\n');
    Numstat {
        additions: (newlines + if last_is_newline { 0 } else { 1 }) as i64,
        ..none
    }
}

fn diff_base(worktree: &Path) -> &'static str {
    match git(worktree, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Some(head) if !head.trim().is_empty() => "HEAD",
        _ => EMPTY_TREE,
    }
}

/// Every modified, added, deleted, renamed and untracked file in a checkout.
pub fn list_changes(worktree: &Path) -> Result<Vec<ChangedFile>, String> {
    let status =
        git_or_throw(worktree, &["status", "--porcelain=v2", "-z", "--untracked-files=all"])?;
    let base = diff_base(worktree);
    let entries = parse_status_entries(&status);
    let numstat = parse_numstat(
        &git(
            worktree,
            &["diff", "--numstat", "-z", "-M", "--no-ext-diff", base],
        )
        .unwrap_or_default(),
    );
    let mut files: Vec<ChangedFile> = entries
        .into_iter()
        .map(|entry| {
            let stat = if entry.status == ChangeStatus::Untracked {
                count_untracked(worktree, &entry.path)
            } else {
                numstat.get(&entry.path).copied().unwrap_or_default()
            };
            ChangedFile {
                path: entry.path,
                orig_path: entry.orig_path,
                status: entry.status,
                additions: stat.additions,
                deletions: stat.deletions,
                binary: stat.binary,
            }
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Parses a unified diff into hunks and typed lines.
pub fn parse_unified_diff(text: &str) -> Vec<DiffHunk> {
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let mut old_no = 0i64;
    let mut new_no = 0i64;
    let mut hunk_index: Option<usize> = None;
    for line in lines {
        if let Some(header) = line.strip_prefix("@@ ") {
            let parts: Vec<&str> = header.split(' ').collect();
            let (Some(old_side), Some(new_side)) = (parts.first().copied(), parts.get(1).copied())
            else {
                continue;
            };
            let (Some(old_start), Some(new_start)) = (
                parse_side(old_side, '-'),
                parse_side(new_side, '+'),
            ) else {
                continue;
            };
            old_no = old_start;
            new_no = new_start;
            hunks.push(DiffHunk {
                old_start,
                new_start,
                lines: Vec::new(),
            });
            hunk_index = Some(hunks.len() - 1);
        } else if line.starts_with("diff --git ") {
            hunk_index = None;
        } else if let Some(index) = hunk_index {
            let mut chars = line.chars();
            let kind = chars.next().unwrap_or('\0');
            let text = chars.as_str().to_string();
            let entry = match kind {
                '+' => {
                    let entry = DiffLine {
                        kind: DiffKind::Add,
                        text,
                        old_no: None,
                        new_no: Some(new_no),
                    };
                    new_no += 1;
                    entry
                }
                '-' => {
                    let entry = DiffLine {
                        kind: DiffKind::Del,
                        text,
                        old_no: Some(old_no),
                        new_no: None,
                    };
                    old_no += 1;
                    entry
                }
                ' ' => {
                    let entry = DiffLine {
                        kind: DiffKind::Context,
                        text,
                        old_no: Some(old_no),
                        new_no: Some(new_no),
                    };
                    old_no += 1;
                    new_no += 1;
                    entry
                }
                // "\ No newline at end of file" and anything else unexpected.
                _ => continue,
            };
            hunks[index].lines.push(entry);
        }
    }
    hunks
}

fn parse_side(side: &str, sign: char) -> Option<i64> {
    side.strip_prefix(sign)?.split(',').next()?.parse().ok()
}

/// Runs a diff command, where exit code 1 ("there are differences") is a normal result.
fn diff_output(cwd: &Path, args: &[&str]) -> Result<(String, bool), String> {
    let output = git_command(cwd, args)
        .output()
        .map_err(|_| "Could not read the diff".to_string())?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.code() == Some(1) {
        return Ok((text, false));
    }
    if !output.status.success() {
        return Err("Could not read the diff".to_string());
    }
    let cut = text.len() > MAX_DIFF_BYTES;
    Ok((text, cut))
}

fn find_change<'a>(changes: &'a [ChangedFile], path: &str) -> Result<&'a ChangedFile, String> {
    changes
        .iter()
        .find(|change| change.path == path)
        .ok_or_else(|| format!("\"{path}\" has no changes"))
}

/// The diff of one changed file against HEAD; `path` must be one `listChanges` reported.
pub fn file_diff(worktree: &Path, path: &str, full: bool) -> Result<FileDiff, String> {
    let changes = list_changes(worktree)?;
    let file = find_change(&changes, path)?;
    if file.binary {
        return Ok(FileDiff {
            path: path.to_string(),
            hunks: Vec::new(),
            binary: true,
            truncated: false,
        });
    }

    let context = if full { FULL_CONTEXT } else { "-U3" };
    let base = diff_base(worktree);
    let (text, cut) = if file.status == ChangeStatus::Untracked {
        diff_output(
            worktree,
            &[
                "diff",
                "--no-index",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                context,
                "--",
                "/dev/null",
                path,
            ],
        )?
    } else {
        let mut args: Vec<&str> = vec![
            "--literal-pathspecs",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            context,
            "-M",
            base,
            "--",
        ];
        if let Some(orig_path) = &file.orig_path {
            args.push(orig_path);
        }
        args.push(path);
        diff_output(worktree, &args)?
    };

    if text.lines().any(|line| line.starts_with("Binary files ")) {
        return Ok(FileDiff {
            path: path.to_string(),
            hunks: Vec::new(),
            binary: true,
            truncated: false,
        });
    }
    let mut hunks = parse_unified_diff(&text);
    let mut remaining = MAX_DIFF_LINES;
    let mut truncated = cut;
    for hunk in &mut hunks {
        if hunk.lines.len() > remaining {
            hunk.lines.truncate(remaining);
            truncated = true;
        }
        remaining -= hunk.lines.len();
    }
    hunks.retain(|hunk| !hunk.lines.is_empty());
    Ok(FileDiff {
        path: path.to_string(),
        hunks,
        binary: false,
        truncated,
    })
}

/// Commits only `paths` (each must be a file `listChanges` reported), leaving every other change,
/// staged or not, where it was. Returns the short hash.
pub fn commit_paths(
    worktree: &Path,
    message: &str,
    paths: &[String],
) -> Result<String, String> {
    if message.trim().is_empty() {
        return Err("A commit message is required".to_string());
    }
    if paths.is_empty() {
        return Err("Select at least one file to commit".to_string());
    }
    let changes = list_changes(worktree)?;
    let mut seen: HashSet<&str> = HashSet::new();
    let mut files = Vec::new();
    for path in paths {
        if seen.insert(path.as_str()) {
            files.push(find_change(&changes, path)?);
        }
    }
    // A rename's old path is already gone from the index, so only `commit` needs to name it.
    let mut specs: Vec<&str> = Vec::new();
    for file in &files {
        specs.push(file.path.as_str());
        if let Some(orig_path) = &file.orig_path {
            specs.push(orig_path.as_str());
        }
    }
    let mut add_args: Vec<&str> = vec!["--literal-pathspecs", "add", "-A", "--"];
    add_args.extend(files.iter().map(|file| file.path.as_str()));
    git_or_throw(worktree, &add_args)?;
    let mut commit_args: Vec<&str> = vec!["--literal-pathspecs", "commit", "--only", "-m"];
    commit_args.push(message.trim());
    commit_args.push("--");
    commit_args.extend(specs);
    git_or_throw(worktree, &commit_args)?;
    Ok(git_or_throw(worktree, &["rev-parse", "--short", "HEAD"])?
        .trim()
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_status_entries() {
        // Token layouts match `git status --porcelain=v2 -z`: the record type, XY, sub,
        // five hash/mode fields, then the path (one more field for a rename's score).
        // A rename's original path follows as its own NUL-separated field.
        let out = "1 .M N... 100644 100644 100644 abc123 def456 file.txt\02 .R N... 100644 100644 100644 abc123 def456 R100 new.txt\0old.txt\0? untracked.txt\0u UU N... 100644 100644 100644 100644 abc123 def456 ghi789 conflict.txt\0";
        let entries = parse_status_entries(out);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].path, "file.txt");
        assert_eq!(entries[0].status, ChangeStatus::Modified);
        assert_eq!(entries[1].path, "new.txt");
        assert_eq!(entries[1].orig_path.as_deref(), Some("old.txt"));
        assert_eq!(entries[1].status, ChangeStatus::Renamed);
        assert_eq!(entries[2].path, "untracked.txt");
        assert_eq!(entries[2].status, ChangeStatus::Untracked);
        assert_eq!(entries[3].path, "conflict.txt");
        assert_eq!(entries[3].status, ChangeStatus::Conflicted);
    }

    #[test]
    fn maps_status_letters() {
        assert_eq!(status_of(".M"), ChangeStatus::Modified);
        assert_eq!(status_of("A "), ChangeStatus::Added);
        assert_eq!(status_of(" D"), ChangeStatus::Deleted);
        assert_eq!(status_of("R "), ChangeStatus::Renamed);
        assert_eq!(status_of("T "), ChangeStatus::Typechange);
    }

    #[test]
    fn parses_numstat() {
        let out = "10\t2\tfile.txt\0-\t-\tbinary.png\07\t0\t\0old.txt\0renamed.txt\0";
        let stats = parse_numstat(out);
        assert_eq!(stats["file.txt"].additions, 10);
        assert_eq!(stats["file.txt"].deletions, 2);
        assert!(stats["binary.png"].binary);
        assert_eq!(stats["binary.png"].additions, 0);
        assert_eq!(stats["renamed.txt"].additions, 7);
        assert_eq!(stats.len(), 3);
    }

    #[test]
    fn parses_unified_diff() {
        let diff = "@@ -1,3 +1,4 @@\n context\n-removed\n+added one\n+added two\n@@ -10 +11 @@\n last\n";
        let hunks = parse_unified_diff(diff);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].old_start, 1);
        assert_eq!(hunks[0].new_start, 1);
        assert_eq!(hunks[0].lines.len(), 4);
        assert_eq!(hunks[0].lines[0].kind, DiffKind::Context);
        assert_eq!(hunks[0].lines[0].old_no, Some(1));
        assert_eq!(hunks[0].lines[0].new_no, Some(1));
        assert_eq!(hunks[0].lines[1].kind, DiffKind::Del);
        assert_eq!(hunks[0].lines[1].old_no, Some(2));
        assert_eq!(hunks[0].lines[1].new_no, None);
        assert_eq!(hunks[0].lines[2].kind, DiffKind::Add);
        assert_eq!(hunks[0].lines[2].new_no, Some(2));
        assert_eq!(hunks[1].new_start, 11);
        assert_eq!(hunks[1].lines.len(), 1);
    }

    #[test]
    fn ignores_non_header_at_signs() {
        // A context line (leading space) that merely contains "@@ " must not be a hunk header.
        let diff = "@@ -1 +1 @@\n @@ not a header\n";
        let hunks = parse_unified_diff(diff);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].lines.len(), 1);
        assert_eq!(hunks[0].lines[0].kind, DiffKind::Context);
    }
}