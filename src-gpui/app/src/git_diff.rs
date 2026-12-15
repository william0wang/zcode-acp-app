//! Local git working-tree diff reader for the desktop workbench's Git page.
//!
//! The hub exposes no git endpoint (protocol/src/hub_client.rs), so the
//! desktop reads the active workspace's uncommitted changes directly:
//! `git diff HEAD` for tracked modifications (staged and unstaged), plus a
//! `git diff --no-index /dev/null <file>` patch per untracked file (a diff
//! with no baseline does not exist otherwise). The concatenated patch is
//! handed to gpui-component's `DiffFile::parse`.
//!
//! This module is pure: it runs `git` via `Command` and returns the patch
//! text. The app layer runs it on the background executor and parses on the
//! main thread.

use std::path::PathBuf;
use std::process::Command;

use gpui_kit::component::diff::{DiffFile, DiffParseOptions};

/// Untracked files beyond this count are skipped (the patch stays bounded
/// and the panel stays readable).
const MAX_UNTRACKED_FILES: usize = 200;
/// Untracked files larger than this are skipped: a giant new file would
/// parse slowly and is better viewed in an editor.
const MAX_UNTRACKED_FILE_BYTES: u64 = 1_000_000;
/// Total untracked patch budget, so many medium files cannot add up to a
/// huge parse on the UI thread.
const MAX_UNTRACKED_PATCH_BYTES: usize = 2_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitDiffError {
    /// The workspace is not inside a git work tree.
    NotRepo,
    /// `git` failed or is unavailable.
    Failed(String),
    /// The patch could not be parsed into files.
    Parse(String),
}

/// Parses one work-tree patch into the diff component's per-file documents.
/// Returns an empty list for a clean tree.
pub fn parse_patch(patch: &str) -> Result<Vec<DiffFile>, GitDiffError> {
    if patch.trim().is_empty() {
        return Ok(Vec::new());
    }
    // A patch cut by a size limit still shows what arrived instead of
    // failing the whole page.
    DiffFile::parse_with(patch, DiffParseOptions::new().truncated_hunks(true))
        .map_err(|e| GitDiffError::Parse(e.to_string()))
}

/// Reads the workspace's uncommitted changes (tracked + untracked) as one
/// unified patch. Returns `Ok("")` for a clean work tree.
pub fn read_worktree_patch(dir: &str) -> Result<String, GitDiffError> {
    if dir.trim().is_empty() {
        return Err(GitDiffError::NotRepo);
    }
    let toplevel =
        git_output(dir, &["rev-parse", "--show-toplevel"]).map_err(|_| GitDiffError::NotRepo)?;
    let toplevel = toplevel.trim().to_string();
    if toplevel.is_empty() {
        return Err(GitDiffError::NotRepo);
    }

    let mut patch = String::new();

    // Tracked changes: staged + unstaged against HEAD. An unborn HEAD (a
    // fresh repo with no commit) fails the HEAD diff; fall back to the index
    // and work tree diffs.
    let tracked = match git_diff(dir, &["HEAD", "--"]) {
        Ok(text) => text,
        Err(GitDiffError::Failed(_)) if !has_head(dir) => {
            let mut text = git_diff(dir, &["--cached", "--"])?;
            text.push_str(&git_diff(dir, &[])?);
            text
        }
        Err(e) => return Err(e),
    };
    patch.push_str(&tracked);

    // Untracked files: an added-file patch against /dev/null. `--no-index`
    // exits 1 when the files differ, which is the expected case.
    let untracked = git_output(&toplevel, &["ls-files", "--others", "--exclude-standard"])?;
    let mut count = 0usize;
    for rel in untracked.lines().filter(|l| !l.is_empty()) {
        if count >= MAX_UNTRACKED_FILES {
            break;
        }
        let abs: PathBuf = PathBuf::from(&toplevel).join(rel);
        let too_big = std::fs::metadata(&abs)
            .map(|m| m.len() > MAX_UNTRACKED_FILE_BYTES)
            .unwrap_or(true);
        if too_big {
            continue;
        }
        if let Some(text) = no_index_diff(&toplevel, rel) {
            if patch.len() + text.len() > MAX_UNTRACKED_PATCH_BYTES {
                break;
            }
            patch.push_str(&text);
            count += 1;
        }
    }

    Ok(patch)
}

fn has_head(dir: &str) -> bool {
    git_status(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_some()
}

fn git_diff(dir: &str, tail: &[&str]) -> Result<String, GitDiffError> {
    let mut args = vec![
        "-c",
        "core.pager=cat",
        "-c",
        "diff.ignore-space-change=",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--unified=3",
    ];
    args.extend_from_slice(tail);
    git_output(dir, &args)
}

fn no_index_diff(toplevel: &str, rel: &str) -> Option<String> {
    let status = Command::new("git")
        .arg("-C")
        .arg(toplevel)
        .args([
            "-c",
            "core.pager=cat",
            "-c",
            "diff.ignore-space-change=",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-index",
            "--",
            "/dev/null",
            rel,
        ])
        .output()
        .ok()?;
    // 1 = files differ (the normal case); 0 would mean identical/empty.
    if status.status.code().is_some_and(|c| c == 0 || c == 1) {
        String::from_utf8(status.stdout).ok()
    } else {
        None
    }
}

fn git_output(dir: &str, args: &[&str]) -> Result<String, GitDiffError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| GitDiffError::Failed(e.to_string()))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(GitDiffError::Failed(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

fn git_status(dir: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_repo() -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "zcode-acp-git-diff-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        StdCommand::new("git")
            .args(["init", "-q"])
            .arg(&dir)
            .status()
            .unwrap();
        dir
    }

    fn git(dir: &PathBuf, args: &[&str]) {
        let status = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn non_repo_is_not_repo() {
        let dir =
            std::env::temp_dir().join(format!("zcode-acp-git-diff-notrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            read_worktree_patch(dir.to_str().unwrap()),
            Err(GitDiffError::NotRepo)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collects_tracked_and_untracked_changes() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(
            &dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("new.txt"), "fresh\n").unwrap();

        let patch = read_worktree_patch(dir.to_str().unwrap()).unwrap();
        assert!(patch.contains("diff --git a/a.txt b/a.txt"), "{patch}");
        assert!(patch.contains("+two"), "{patch}");
        assert!(patch.contains("diff --git a/new.txt b/new.txt"), "{patch}");
        assert!(patch.contains("+fresh"), "{patch}");

        let files = parse_patch(&patch).unwrap();
        assert_eq!(files.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_worktree_is_empty_patch() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        git(
            &dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );
        assert_eq!(
            read_worktree_patch(dir.to_str().unwrap()),
            Ok(String::new())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
