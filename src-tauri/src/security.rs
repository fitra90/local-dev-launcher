//! Port of the path-safety part of the upstream `server/security.ts`.
//! The HTTP-only pieces (loopback Host/Origin checks) have no Tauri equivalent —
//! commands are only reachable from the app's own webview.

use std::path::{Path, PathBuf};

/// Resolves `rel` inside `root`, following symlinks, and refuses anything that escapes it.
pub fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || Path::new(rel).is_absolute() {
        return Err("Expected a relative path".to_string());
    }
    let real_root = std::fs::canonicalize(root).map_err(|_| "File not found".to_string())?;
    let target = std::fs::canonicalize(root.join(rel)).map_err(|_| "File not found".to_string())?;
    let from_root = target
        .strip_prefix(&real_root)
        .map_err(|_| "Path is outside the project".to_string())?;
    // The root itself is not a valid target (upstream rejects an empty relative path too).
    if from_root.as_os_str().is_empty() {
        return Err("Path is outside the project".to_string());
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::temp_test_dir;

    #[test]
    fn joins_inside_root() {
        let dir = temp_test_dir("security-join");
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs").join("a.md"), "x").unwrap();
        let joined = safe_join(&dir, "docs/a.md").unwrap();
        assert_eq!(joined, std::fs::canonicalize(dir.join("docs").join("a.md")).unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn refuses_escape_and_absolute() {
        let dir = temp_test_dir("security-escape");
        assert!(safe_join(&dir, "../outside").is_err());
        assert!(safe_join(&dir, "").is_err());
        if cfg!(windows) {
            assert!(safe_join(&dir, "C:/Windows/win.ini").is_err());
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}