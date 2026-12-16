//! Local git diff reader for the desktop workbench's Git page.
//!
//! The hub exposes no git endpoint (protocol/src/hub_client.rs), so the
//! desktop reads the active workspace's git state directly: uncommitted
//! changes (`git diff HEAD` for tracked modifications, `--cached` and the
//! work-tree diff for the staged / unstaged splits, plus a
//! `git diff --no-index /dev/null <file>` patch per untracked file) and one
//! commit's diff (`git show`). The concatenated patch is handed to
//! gpui-component's `DiffFile::parse`.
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
/// Total patch budget, so many medium files cannot add up to a huge parse
/// on the UI thread.
const MAX_PATCH_BYTES: usize = 2_000_000;
/// Cap on the recent commits the Git page lists.
pub const MAX_COMMITS: usize = 50;
/// Context lines requested from git. The component folds unchanged lines
/// beyond three around each change and expands them on demand, so the patch
/// must carry more than three: enough to scroll through, little enough that
/// an untouched file adds no rows.
const DIFF_CONTEXT_LINES: usize = 200;

/// Which slice of history the Git page shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitDiffSource {
    /// Uncommitted changes against HEAD: tracked modifications and untracked
    /// files.
    Worktree,
    /// Staged changes: the index against HEAD (in a fresh repo with no
    /// commit yet, the index itself).
    Staged,
    /// Unstaged changes: the working tree against the index, tracked files
    /// only (untracked files belong to `Worktree`).
    Unstaged,
    /// One commit's diff against its first parent.
    Commit(String),
}

/// One row of the recent-commit selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommit {
    pub hash: String,
    pub short_hash: String,
    pub author: String,
    /// Seconds since the epoch (the commit's author timestamp).
    pub timestamp: u64,
    pub subject: String,
}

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

/// Reads the patch for `source` in the workspace. Returns `Ok("")` for a
/// clean work tree or an empty commit diff. `ignore_whitespace` passes
/// `-w` to git, dropping changes that only differ in whitespace.
pub fn read_patch(
    dir: &str,
    source: &GitDiffSource,
    ignore_whitespace: bool,
) -> Result<String, GitDiffError> {
    let toplevel = repo_toplevel(dir)?;
    let whitespace = if ignore_whitespace { Some("-w") } else { None };
    let patch = match source {
        GitDiffSource::Worktree => read_worktree_patch(dir, &toplevel, ignore_whitespace)?,
        GitDiffSource::Staged => git_diff(dir, &["--cached", "--"], ignore_whitespace)?,
        GitDiffSource::Unstaged => git_diff(dir, &[], ignore_whitespace)?,
        GitDiffSource::Commit(hash) => {
            let mut args = vec![
                "show",
                "--no-color",
                "--no-ext-diff",
                "--first-parent",
                "--format=",
            ];
            if let Some(flag) = whitespace {
                args.push(flag);
            }
            let unified = format!("--unified={DIFF_CONTEXT_LINES}");
            args.push(&unified);
            args.push(hash.as_str());
            args.push("--");
            git_output(dir, &args)?
        }
    };
    Ok(cap_patch(patch))
}

/// Lists the workspace's most recent commits, newest first. A repo with no
/// commits yet answers an empty list.
pub fn list_commits(dir: &str, limit: usize) -> Result<Vec<GitCommit>, GitDiffError> {
    repo_toplevel(dir)?;
    if !has_head(dir) {
        return Ok(Vec::new());
    }
    let spec = format!("-n{}", limit.max(1));
    let text = git_output(
        dir,
        &["log", &spec, "--format=%H%x1f%h%x1f%an%x1f%at%x1f%s"],
    )?;
    Ok(text.lines().filter_map(parse_commit_line).collect())
}

fn parse_commit_line(line: &str) -> Option<GitCommit> {
    let mut parts = line.split('\x1f');
    let hash = parts.next()?.to_string();
    let short_hash = parts.next()?.to_string();
    let author = parts.next()?.to_string();
    let timestamp = parts.next()?.parse::<u64>().ok()?;
    let subject = parts.next().unwrap_or_default().to_string();
    (!hash.is_empty()).then_some(GitCommit {
        hash,
        short_hash,
        author,
        timestamp,
        subject,
    })
}

fn repo_toplevel(dir: &str) -> Result<String, GitDiffError> {
    if dir.trim().is_empty() {
        return Err(GitDiffError::NotRepo);
    }
    let toplevel =
        git_output(dir, &["rev-parse", "--show-toplevel"]).map_err(|_| GitDiffError::NotRepo)?;
    let toplevel = toplevel.trim().to_string();
    if toplevel.is_empty() {
        Err(GitDiffError::NotRepo)
    } else {
        Ok(toplevel)
    }
}

/// Uncommitted changes (tracked + untracked) as one unified patch.
fn read_worktree_patch(
    dir: &str,
    toplevel: &str,
    ignore_whitespace: bool,
) -> Result<String, GitDiffError> {
    let mut patch = String::new();

    // Tracked changes: staged + unstaged against HEAD. An unborn HEAD (a
    // fresh repo with no commit) fails the HEAD diff; fall back to the index
    // and work tree diffs.
    let tracked = match git_diff(dir, &["HEAD", "--"], ignore_whitespace) {
        Ok(text) => text,
        Err(GitDiffError::Failed(_)) if !has_head(dir) => {
            let mut text = git_diff(dir, &["--cached", "--"], ignore_whitespace)?;
            text.push_str(&git_diff(dir, &[], ignore_whitespace)?);
            text
        }
        Err(e) => return Err(e),
    };
    patch.push_str(&tracked);

    // Untracked files: an added-file patch against /dev/null. `--no-index`
    // exits 1 when the files differ, which is the expected case.
    let untracked = git_output(toplevel, &["ls-files", "--others", "--exclude-standard"])?;
    let mut count = 0usize;
    for rel in untracked.lines().filter(|l| !l.is_empty()) {
        if count >= MAX_UNTRACKED_FILES {
            break;
        }
        let abs: PathBuf = PathBuf::from(toplevel).join(rel);
        let too_big = std::fs::metadata(&abs)
            .map(|m| m.len() > MAX_UNTRACKED_FILE_BYTES)
            .unwrap_or(true);
        if too_big {
            continue;
        }
        if let Some(text) = no_index_diff(toplevel, rel, ignore_whitespace) {
            if patch.len() + text.len() > MAX_PATCH_BYTES {
                break;
            }
            patch.push_str(&text);
            count += 1;
        }
    }

    Ok(patch)
}

/// Cuts a patch at a line boundary once it exceeds [`MAX_PATCH_BYTES`], so a
/// huge diff cannot stall the UI thread; the component tolerates a hunk cut
/// short (`truncated_hunks`).
fn cap_patch(patch: String) -> String {
    cap_patch_to(patch, MAX_PATCH_BYTES)
}

fn cap_patch_to(patch: String, max: usize) -> String {
    if patch.len() <= max {
        return patch;
    }
    let mut cut = max;
    while cut > 0 && !patch.is_char_boundary(cut) {
        cut -= 1;
    }
    let cut = patch[..cut].rfind('\n').map_or(0, |ix| ix + 1);
    patch[..cut].to_string()
}

fn has_head(dir: &str) -> bool {
    git_status(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_some()
}

fn git_diff(dir: &str, tail: &[&str], ignore_whitespace: bool) -> Result<String, GitDiffError> {
    let unified = format!("--unified={DIFF_CONTEXT_LINES}");
    let mut args = vec![
        "-c",
        "core.pager=cat",
        "-c",
        "diff.ignore-space-change=",
        "diff",
        "--no-color",
        "--no-ext-diff",
    ];
    if ignore_whitespace {
        args.push("-w");
    }
    args.push(unified.as_str());
    args.extend_from_slice(tail);
    git_output(dir, &args)
}

fn no_index_diff(toplevel: &str, rel: &str, ignore_whitespace: bool) -> Option<String> {
    let mut args = vec![
        "-c",
        "core.pager=cat",
        "-c",
        "diff.ignore-space-change=",
        "diff",
        "--no-color",
        "--no-ext-diff",
    ];
    if ignore_whitespace {
        args.push("-w");
    }
    args.extend_from_slice(&["--no-index", "--", "/dev/null", rel]);
    let status = Command::new("git")
        .arg("-C")
        .arg(toplevel)
        .args(args)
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

    const IDENTITY: [&str; 4] = ["-c", "user.name=t", "-c", "user.email=t@t"];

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

    fn commit(dir: &PathBuf, message: &str) {
        git(
            dir,
            &[
                IDENTITY[0],
                IDENTITY[1],
                IDENTITY[2],
                IDENTITY[3],
                "commit",
                "-qm",
                message,
            ],
        );
    }

    fn patch(dir: &PathBuf, source: GitDiffSource) -> String {
        read_patch(dir.to_str().unwrap(), &source, false).unwrap()
    }

    #[test]
    fn non_repo_is_not_repo() {
        let dir =
            std::env::temp_dir().join(format!("zcode-acp-git-diff-notrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            read_patch(dir.to_str().unwrap(), &GitDiffSource::Worktree, false),
            Err(GitDiffError::NotRepo)
        );
        assert_eq!(
            list_commits(dir.to_str().unwrap(), MAX_COMMITS),
            Err(GitDiffError::NotRepo)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collects_tracked_and_untracked_changes() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        commit(&dir, "init");
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("new.txt"), "fresh\n").unwrap();

        let patch = patch(&dir, GitDiffSource::Worktree);
        assert!(patch.contains("diff --git a/a.txt b/a.txt"), "{patch}");
        assert!(patch.contains("+two"), "{patch}");
        assert!(patch.contains("diff --git a/new.txt b/new.txt"), "{patch}");
        assert!(patch.contains("+fresh"), "{patch}");

        let files = parse_patch(&patch).unwrap();
        assert_eq!(files.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_and_unstaged_split_the_same_file() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        commit(&dir, "init");
        // staged change
        std::fs::write(dir.join("a.txt"), "one\nstaged\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        // unstaged change on top
        std::fs::write(dir.join("a.txt"), "one\nstaged\nunstaged\n").unwrap();

        let staged = patch(&dir, GitDiffSource::Staged);
        assert!(staged.contains("+staged"), "{staged}");
        assert!(!staged.contains("+unstaged"), "{staged}");

        let unstaged = patch(&dir, GitDiffSource::Unstaged);
        assert!(!unstaged.contains("+staged"), "{unstaged}");
        assert!(unstaged.contains("+unstaged"), "{unstaged}");

        let all = patch(&dir, GitDiffSource::Worktree);
        assert!(all.contains("+staged"), "{all}");
        assert!(all.contains("+unstaged"), "{all}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unstaged_leaves_untracked_files_out() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        commit(&dir, "init");
        std::fs::write(dir.join("new.txt"), "fresh\n").unwrap();

        assert_eq!(patch(&dir, GitDiffSource::Unstaged), "");
        assert!(patch(&dir, GitDiffSource::Worktree).contains("+fresh"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_worktree_is_empty_patch() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        commit(&dir, "init");
        assert_eq!(patch(&dir, GitDiffSource::Worktree), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fresh_repo_without_commits_lists_nothing_and_stages_the_index() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);

        assert_eq!(list_commits(dir.to_str().unwrap(), MAX_COMMITS), Ok(vec![]));
        let staged = patch(&dir, GitDiffSource::Staged);
        assert!(staged.contains("+one"), "{staged}");
        let worktree = patch(&dir, GitDiffSource::Worktree);
        assert!(worktree.contains("+one"), "{worktree}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_commits_come_newest_first_and_one_commit_shows_its_diff() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        commit(&dir, "first");
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        commit(&dir, "second");

        let commits = list_commits(dir.to_str().unwrap(), MAX_COMMITS).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "second");
        assert_eq!(commits[1].subject, "first");
        assert_eq!(commits[0].author, "t");
        assert!(commits[0].timestamp > 0);
        assert_eq!(commits[0].short_hash.len(), 7);

        let show = patch(&dir, GitDiffSource::Commit(commits[0].hash.clone()));
        assert!(show.contains("+two"), "{show}");
        assert!(!show.contains("+one"), "{show}");

        let limited = list_commits(dir.to_str().unwrap(), 1).unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].subject, "second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn patch_context_is_large_enough_for_the_components_fold_controls() {
        let dir = temp_repo();
        let lines: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();
        std::fs::write(dir.join("a.txt"), lines.join("\n") + "\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        commit(&dir, "init");
        let mut changed = lines.clone();
        changed[29] = "changed".to_string();
        std::fs::write(dir.join("a.txt"), changed.join("\n") + "\n").unwrap();

        let patch = patch(&dir, GitDiffSource::Worktree);
        parse_patch(&patch).unwrap();
        // The change sits between 26 unchanged lines on each side: a
        // three-line context would hide them, the larger context must carry
        // them so the component can fold them.
        assert!(patch.contains(" line 1"), "{patch}");
        assert!(patch.contains(" line 60"), "{patch}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignore_whitespace_hides_whitespace_only_changes() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        git(&dir, &["add", "a.txt"]);
        commit(&dir, "init");
        // Only whitespace differs on the first line; the added line is real.
        std::fs::write(dir.join("a.txt"), "one  \ntwo\nthree\n").unwrap();

        let plain = patch(&dir, GitDiffSource::Worktree);
        assert!(plain.contains("-one\n+one  "), "{plain}");
        let ignored = read_patch(dir.to_str().unwrap(), &GitDiffSource::Worktree, true).unwrap();
        assert!(!ignored.contains("+one  "), "{ignored}");
        assert!(ignored.contains("+three"), "{ignored}");

        // A whitespace-only edit leaves nothing to show.
        std::fs::write(dir.join("a.txt"), "one   \ntwo\n").unwrap();
        let ignored = read_patch(dir.to_str().unwrap(), &GitDiffSource::Worktree, true).unwrap();
        assert_eq!(ignored, "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cap_patch_cuts_at_a_line_boundary() {
        let patch = "a\nbb\nccc\ndddd\n".repeat(4);
        // Below the cap nothing changes.
        assert_eq!(cap_patch_to(patch.clone(), 1000), patch);
        // Cutting mid-line backs up to the previous newline.
        let capped = cap_patch_to(patch.clone(), 5);
        assert_eq!(capped, "a\nbb\n");
        assert!(capped.len() <= 5);
    }
}
