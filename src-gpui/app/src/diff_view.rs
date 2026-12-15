//! Line-diff rows for tool-card diff blocks — the desktop half of TS
//! ChatView's `DiffBlock`. ACP edit results carry whole-file old/new text
//! pairs (`AcpDiffContent`), not unified-diff strings, so the rows are
//! computed here with a plain LCS, then turned into a standard unified patch
//! for gpui-component's `Diff` (syntax highlight, line numbers, split mode,
//! folding and selection come from that component). Blocks are built at the
//! snapshot sync point (once per content change), never per frame;
//! `unified` is pure and unit-pinned.

use gpui_kit::component::diff::{DiffFile, DiffParseOptions};
use protocol::acp::AcpDiffContent;
use protocol::rewind::ChangeFile;

/// Per-side character cap (TS ChatView's `MAX_DIFF_CHARS`): jsdiff on
/// whole-file texts can wedge a WebView for seconds — the same bound keeps
/// the LCS cheap here, and the card says so via `chat.diffTruncated`.
const MAX_DIFF_CHARS: usize = 20_000;

/// LCS DP cell budget: past this the middle section falls back to
/// delete-all + add-all rows (still a faithful diff, just not minimal) so
/// a pathological pair can never allocate unbounded memory.
const MAX_DP_CELLS: usize = 4_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Add,
    Del,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
    /// 1-based source line numbers (req 2.1): the old side's row for
    /// Context/Del, the new side's for Context/Add — None where the row
    /// has no presence on that side.
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffBlock {
    pub path: String,
    pub lines: Vec<DiffLine>,
    pub truncated: bool,
    /// The ACP block had no `oldText` (a newly created file): the patch
    /// header marks the original side `/dev/null`.
    pub created: bool,
}

fn line(kind: DiffLineKind, text: &str) -> DiffLine {
    DiffLine {
        kind,
        text: text.to_string(),
        old_no: None,
        new_no: None,
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect()
}

/// 1-based source numbering accumulator (req 2.1): old advances on
/// Context/Del, new on Context/Add.
#[derive(Default)]
struct Numbering {
    old_no: u32,
    new_no: u32,
}

impl Numbering {
    fn stamp(&mut self, kind: DiffLineKind, text: &str) -> DiffLine {
        let mut row = line(kind, text);
        match kind {
            DiffLineKind::Context => {
                self.old_no += 1;
                self.new_no += 1;
                row.old_no = Some(self.old_no);
                row.new_no = Some(self.new_no);
            }
            DiffLineKind::Del => {
                self.old_no += 1;
                row.old_no = Some(self.old_no);
            }
            DiffLineKind::Add => {
                self.new_no += 1;
                row.new_no = Some(self.new_no);
            }
        }
        row
    }
}

/// Whole-file old/new texts → unified rows. Common prefix/suffix are
/// trimmed first (the common case is a small edit inside a large file), so
/// the DP only covers the changed middle. Returns the rows and whether a
/// side was capped (`truncated`).
pub fn unified(old: &str, new: &str) -> (Vec<DiffLine>, bool) {
    let old_capped = old.chars().count() > MAX_DIFF_CHARS;
    let new_capped = new.chars().count() > MAX_DIFF_CHARS;
    let old = truncate_chars(old, MAX_DIFF_CHARS);
    let new = truncate_chars(new, MAX_DIFF_CHARS);
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();

    let mut lines = Vec::new();
    let mut num = Numbering::default();
    let mut start = 0;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let (mut end_a, mut end_b) = (a.len(), b.len());
    while end_a > start && end_b > start && a[end_a - 1] == b[end_b - 1] {
        end_a -= 1;
        end_b -= 1;
    }
    for l in &a[..start] {
        lines.push(num.stamp(DiffLineKind::Context, l));
    }

    let mid_a = &a[start..end_a];
    let mid_b = &b[start..end_b];
    let (n, m) = (mid_a.len(), mid_b.len());
    if (n + 1) * (m + 1) > MAX_DP_CELLS {
        for l in mid_a {
            lines.push(num.stamp(DiffLineKind::Del, l));
        }
        for l in mid_b {
            lines.push(num.stamp(DiffLineKind::Add, l));
        }
    } else {
        // dp[i][j] = LCS length of mid_a[i..] × mid_b[j..], row-major with
        // stride m+1.
        let mut dp = vec![0u32; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * (m + 1) + j] = if mid_a[i] == mid_b[j] {
                    dp[(i + 1) * (m + 1) + j + 1] + 1
                } else {
                    dp[(i + 1) * (m + 1) + j].max(dp[i * (m + 1) + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if mid_a[i] == mid_b[j] {
                lines.push(num.stamp(DiffLineKind::Context, mid_a[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * (m + 1) + j] >= dp[i * (m + 1) + j + 1] {
                lines.push(num.stamp(DiffLineKind::Del, mid_a[i]));
                i += 1;
            } else {
                lines.push(num.stamp(DiffLineKind::Add, mid_b[j]));
                j += 1;
            }
        }
        while i < n {
            lines.push(num.stamp(DiffLineKind::Del, mid_a[i]));
            i += 1;
        }
        while j < m {
            lines.push(num.stamp(DiffLineKind::Add, mid_b[j]));
            j += 1;
        }
    }

    for l in &a[end_a..] {
        lines.push(num.stamp(DiffLineKind::Context, l));
    }
    (lines, old_capped || new_capped)
}

/// Diff blocks → rendered blocks (TS ToolCard's `diffs.map(DiffBlock)`).
pub fn blocks_of(diffs: &[AcpDiffContent]) -> Vec<DiffBlock> {
    diffs
        .iter()
        .map(|d| {
            let (lines, truncated) = unified(d.old_text.as_deref().unwrap_or(""), &d.new_text);
            DiffBlock {
                path: d.path.clone(),
                lines,
                truncated,
                created: d.old_text.is_none(),
            }
        })
        .collect()
}

/// Recorded patch hunks of one changed file (rewind `patches[]`) → one block
/// per hunk, rows numbered as in the file (TS ChangeDetailSheet's
/// `hunksToDiffs`). Hunks from separate writes of a file may overlap, so they
/// stay separate blocks: one multi-hunk patch would trip the diff
/// component's unordered-hunks check.
pub fn hunk_blocks_of(file: &ChangeFile) -> Vec<DiffBlock> {
    file.patches
        .iter()
        .filter_map(|hunk| {
            // The accumulator holds the last number handed out.
            let mut num = Numbering {
                old_no: hunk.old_start.saturating_sub(1),
                new_no: hunk.new_start.saturating_sub(1),
            };
            let mut lines = Vec::new();
            for line in &hunk.lines {
                // A `@@` header or `\ No newline` marker carries no row.
                if line.starts_with("@@") || line.starts_with('\\') {
                    continue;
                }
                let (kind, text) = match line.as_bytes().first() {
                    Some(b'+') => (DiffLineKind::Add, &line[1..]),
                    Some(b'-') => (DiffLineKind::Del, &line[1..]),
                    // Context loses its leading space when it has one: a
                    // stripped empty context line is still a row.
                    _ => (
                        DiffLineKind::Context,
                        line.strip_prefix(' ').unwrap_or(line),
                    ),
                };
                lines.push(num.stamp(kind, text));
            }
            (!lines.is_empty()).then(|| DiffBlock {
                path: file.path.clone(),
                lines,
                truncated: false,
                created: false,
            })
        })
        .collect()
}

/// Number of display rows a block occupies in split mode: one per context
/// line, and one per paired del/add row inside a changed run.
pub fn split_row_count(lines: &[DiffLine]) -> usize {
    let mut out = 0;
    let mut i = 0;
    while i < lines.len() {
        if lines[i].kind == DiffLineKind::Context {
            out += 1;
            i += 1;
            continue;
        }
        let end = lines[i..]
            .iter()
            .position(|l| l.kind == DiffLineKind::Context)
            .unwrap_or(lines.len() - i);
        let run = &lines[i..i + end];
        let dels = run.iter().filter(|l| l.kind == DiffLineKind::Del).count();
        let adds = run.iter().filter(|l| l.kind == DiffLineKind::Add).count();
        out += dels.max(adds);
        i += end;
    }
    out
}

/// Formats one path for a `---`/`+++` patch header, Git-style quoted when
/// it carries whitespace/control/quote characters the parser would split on.
fn patch_path(prefix: &str, path: &str) -> String {
    let raw = format!("{prefix}{path}");
    let needs_quote = raw
        .chars()
        .any(|c| c == '"' || c == '\\' || c == '\t' || c == '\n' || c == '\r' || (c as u32) < 0x20);
    if !needs_quote {
        return raw;
    }
    let mut out = String::from("\"");
    for c in raw.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\{:03o}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Builds a unified patch for one block (one hunk covering every supplied
/// row) for [`DiffFile::parse_with`].
pub fn patch_of(block: &DiffBlock) -> String {
    let old_path = if block.created {
        "/dev/null".to_string()
    } else {
        patch_path("a/", &block.path)
    };
    let new_path = patch_path("b/", &block.path);
    let mut out = format!("--- {old_path}\n+++ {new_path}\n");
    if block.lines.is_empty() {
        return out;
    }
    let old_count = block.lines.iter().filter(|l| l.old_no.is_some()).count();
    let new_count = block.lines.iter().filter(|l| l.new_no.is_some()).count();
    // A zero-count side starts at 0; otherwise the hunk starts where its
    // first row sits in that file.
    let old_start = block.lines.iter().find_map(|l| l.old_no).unwrap_or(0);
    let new_start = block.lines.iter().find_map(|l| l.new_no).unwrap_or(0);
    out.push_str(&format!(
        "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
    ));
    for l in &block.lines {
        let tag = match l.kind {
            DiffLineKind::Context => ' ',
            DiffLineKind::Add => '+',
            DiffLineKind::Del => '-',
        };
        out.push(tag);
        out.push_str(&l.text);
        out.push('\n');
    }
    out
}

/// Parses one block into the diff component's per-file documents. Returns an
/// empty list when the generated patch cannot be parsed (should not happen
/// for a block built by [`blocks_of`]).
pub fn parse_block(block: &DiffBlock) -> Vec<DiffFile> {
    // `truncated_hunks`: a block cut at the 20k character cap still shows
    // every row that arrived.
    DiffFile::parse_with(
        &patch_of(block),
        DiffParseOptions::new().truncated_hunks(true),
    )
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::rewind::ChangePatchHunk;

    fn kinds(rows: &[DiffLine]) -> Vec<DiffLineKind> {
        rows.iter().map(|l| l.kind).collect()
    }

    fn text_of(rows: &[DiffLine], kind: DiffLineKind) -> Vec<&str> {
        rows.iter()
            .filter(|l| l.kind == kind)
            .map(|l| l.text.as_str())
            .collect()
    }

    #[test]
    fn middle_edit_keeps_context() {
        let (rows, trunc) = unified("a\nb\nc", "a\nx\nc");
        assert!(!trunc);
        assert_eq!(
            kinds(&rows),
            vec![
                DiffLineKind::Context,
                DiffLineKind::Del,
                DiffLineKind::Add,
                DiffLineKind::Context
            ]
        );
        assert_eq!(text_of(&rows, DiffLineKind::Del), vec!["b"]);
        assert_eq!(text_of(&rows, DiffLineKind::Add), vec!["x"]);
    }

    #[test]
    fn created_file_is_all_adds() {
        let (rows, _) = unified("", "one\ntwo");
        assert_eq!(kinds(&rows), vec![DiffLineKind::Add, DiffLineKind::Add]);
    }

    #[test]
    fn deleted_file_is_all_dels() {
        let (rows, _) = unified("one\ntwo", "");
        assert_eq!(kinds(&rows), vec![DiffLineKind::Del, DiffLineKind::Del]);
    }

    #[test]
    fn common_prefix_and_suffix_skip_the_dp() {
        let old_lines: Vec<String> = (0..50).map(|i| format!("line-{i}")).collect();
        let mut new_lines = old_lines.clone();
        new_lines[24] = "EDITED".to_string();
        let (rows, trunc) = unified(&old_lines.join("\n"), &new_lines.join("\n"));
        assert!(!trunc);
        // 49 context + 1 del + 1 add.
        assert_eq!(rows.len(), 51);
        assert_eq!(text_of(&rows, DiffLineKind::Del), vec!["line-24"]);
        assert_eq!(text_of(&rows, DiffLineKind::Add), vec!["EDITED"]);
    }

    #[test]
    fn oversized_sides_cap_and_flag() {
        let old = "x".repeat(MAX_DIFF_CHARS + 500);
        let (rows, trunc) = unified(&old, "y");
        assert!(trunc);
        assert_eq!(
            kinds(&rows),
            vec![DiffLineKind::Del, DiffLineKind::Add],
            "single-line sides stay one row each after the char cap"
        );
        assert_eq!(rows[0].text.len(), MAX_DIFF_CHARS);
    }

    #[test]
    fn dp_budget_falls_back_to_replace_all() {
        let old: Vec<String> = (0..3000).map(|i| format!("o{i}")).collect();
        let new: Vec<String> = (0..3000).map(|i| format!("n{i}")).collect();
        let (rows, trunc) = unified(&old.join("\n"), &new.join("\n"));
        assert!(!trunc);
        assert_eq!(rows.len(), 6000);
        assert!(rows.iter().take(3000).all(|l| l.kind == DiffLineKind::Del));
        assert!(rows.iter().skip(3000).all(|l| l.kind == DiffLineKind::Add));
    }

    #[test]
    fn blocks_of_carries_path_and_truncation() {
        let diffs = vec![
            AcpDiffContent {
                r#type: "diff".to_string(),
                path: "/w/a.rs".to_string(),
                old_text: None,
                new_text: "fn main() {}".to_string(),
            },
            AcpDiffContent {
                r#type: "diff".to_string(),
                path: "/w/b.rs".to_string(),
                old_text: Some("z".repeat(MAX_DIFF_CHARS + 10)),
                new_text: "short".to_string(),
            },
        ];
        let blocks = blocks_of(&diffs);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].path, "/w/a.rs");
        assert!(!blocks[0].truncated);
        assert_eq!(kinds(&blocks[0].lines), vec![DiffLineKind::Add]);
        assert!(blocks[1].truncated);
        assert_eq!(blocks[1].lines[0].text.len(), MAX_DIFF_CHARS);
    }

    // Req 2.1: 1-based source numbering rides every row.
    #[test]
    fn rows_carry_source_line_numbers() {
        let (rows, _) = unified("a\nb\nc", "a\nx\ny\nc");
        // Context(a:1/1), Del(b:2/-), Add(x:-/2), Add(y:-/3), Context(c:3/4).
        assert_eq!(rows[0].old_no, Some(1));
        assert_eq!(rows[0].new_no, Some(1));
        assert_eq!(rows[1].old_no, Some(2));
        assert_eq!(rows[1].new_no, None);
        assert_eq!(rows[2].old_no, None);
        assert_eq!(rows[2].new_no, Some(2));
        assert_eq!(rows[3].new_no, Some(3));
        assert_eq!(rows[4].old_no, Some(3));
        assert_eq!(rows[4].new_no, Some(4));
    }

    // Req 2.1: split mode pairs each changed run old-left / new-right, so a
    // run occupies max(dels, adds) rows; context lines occupy one each.
    #[test]
    fn split_row_count_counts_paired_changed_rows() {
        let (rows, _) = unified("a\nb\nc\nd", "a\nx\ny\nd");
        // Context a, two changed pairs (b/x, c/y), Context d.
        assert_eq!(split_row_count(&rows), 4);
        let (rows, _) = unified("a", "a\np\nq\nr");
        // Context a, three adds paired against missing old lines.
        assert_eq!(split_row_count(&rows), 4);
    }

    #[test]
    fn patch_of_round_trips_through_the_diff_parser() {
        let block = DiffBlock {
            path: "src/a.rs".to_string(),
            lines: unified("a\nb\nc", "a\nx\nc").0,
            truncated: false,
            created: false,
        };
        let files = parse_block(&block);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_ref(), "src/a.rs");
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);
    }

    #[test]
    fn created_and_empty_blocks_parse_as_expected() {
        let created = DiffBlock {
            path: "new.txt".to_string(),
            lines: unified("", "fresh\n").0,
            truncated: false,
            created: true,
        };
        let files = parse_block(&created);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_ref(), "new.txt");
        assert_eq!(files[0].original_path(), None);
        assert_eq!(files[0].additions(), 1);

        let empty = DiffBlock {
            path: "empty.txt".to_string(),
            lines: Vec::new(),
            truncated: false,
            created: false,
        };
        let files = parse_block(&empty);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_ref(), "empty.txt");
    }

    #[test]
    fn patch_quotes_awkward_paths() {
        let block = DiffBlock {
            path: "odd \"name\"\tfile.txt".to_string(),
            lines: unified("a", "b").0,
            truncated: false,
            created: false,
        };
        let files = parse_block(&block);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path().as_ref(), "odd \"name\"\tfile.txt");
    }

    fn hunk(lines: &[&str], old_start: u32, new_start: u32) -> ChangePatchHunk {
        ChangePatchHunk {
            lines: lines.iter().map(|l| l.to_string()).collect(),
            old_start,
            new_start,
        }
    }

    // Recorded hunks keep their place in the file: the rows carry the wire's
    // line numbers, so the gutter shows where the change sits.
    #[test]
    fn hunk_blocks_of_numbers_rows_from_the_wire() {
        let file = ChangeFile {
            path: "src/lib.rs".to_string(),
            additions: 1,
            deletions: 1,
            write_count: 1,
            tool_names: Vec::new(),
            patches: vec![hunk(
                &[
                    "@@ -9,2 +9,3 @@",
                    " let a = 1;",
                    "-old",
                    "+new",
                    "\\ No newline at end of file",
                    "",
                ],
                9,
                9,
            )],
        };
        let blocks = hunk_blocks_of(&file);
        assert_eq!(blocks.len(), 1);
        let rows = &blocks[0].lines;
        // The `@@` header and the newline marker are not rows; a stripped
        // empty context line is.
        assert_eq!(
            kinds(rows),
            vec![
                DiffLineKind::Context,
                DiffLineKind::Del,
                DiffLineKind::Add,
                DiffLineKind::Context
            ]
        );
        // Context(9/9), Del(10/-), Add(-/10), Context(11/11).
        assert_eq!(rows[0].old_no, Some(9));
        assert_eq!(rows[0].new_no, Some(9));
        assert_eq!(rows[1].old_no, Some(10));
        assert_eq!(rows[1].new_no, None);
        assert_eq!(rows[2].old_no, None);
        assert_eq!(rows[2].new_no, Some(10));
        assert_eq!(rows[3].old_no, Some(11));
        assert_eq!(rows[3].new_no, Some(11));
        assert_eq!(
            patch_of(&blocks[0]),
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -9,3 +9,3 @@\n let a = 1;\n-old\n+new\n \n"
        );
        let files = parse_block(&blocks[0]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].additions(), 1);
        assert_eq!(files[0].deletions(), 1);
    }

    #[test]
    fn hunk_blocks_of_falls_back_to_one_and_drops_empty_hunks() {
        let file = ChangeFile {
            path: "src/lib.rs".to_string(),
            additions: 2,
            deletions: 1,
            write_count: 1,
            tool_names: Vec::new(),
            patches: vec![
                hunk(&[], 3, 3),
                hunk(&["@@ -1,1 +1,1 @@"], 1, 1),
                hunk(&["-old", "+new"], 0, 0),
                // A pure insertion: its old side has no rows, so it starts at 0.
                hunk(&["+a", "+b"], 4, 5),
            ],
        };
        let blocks = hunk_blocks_of(&file);
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            patch_of(&blocks[0]),
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n"
        );
        assert_eq!(
            patch_of(&blocks[1]),
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -0,0 +5,2 @@\n+a\n+b\n"
        );
        assert_eq!(parse_block(&blocks[1])[0].additions(), 2);
    }
}
