//! Unified diff parser.
//!
//! Parses the subset of the unified diff format the review pipeline needs:
//! per-file metadata and per-hunk line information with old/new line numbers.
//! Findings must cite new-file line numbers produced here.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    /// Line number in the old file, when present.
    pub old_number: Option<u32>,
    /// Line number in the new file, when present.
    pub new_number: Option<u32>,
    pub text: String,
}

impl DiffLine {
    fn new(kind: DiffLineKind, old: Option<u32>, new: Option<u32>, text: String) -> Self {
        Self {
            kind,
            old_number: old,
            new_number: new,
            text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    pub lines: Vec<DiffLine>,
}

impl Hunk {
    /// New-file line numbers touched by this hunk (added lines only).
    pub fn changed_new_lines(&self) -> Vec<u32> {
        self.lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Added)
            .filter_map(|l| l.new_number)
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// Path of the file on the new side (`+++` path), without the `b/` prefix.
    pub path: String,
    /// Path on the old side when it differs, without the `a/` prefix.
    pub old_path: Option<String>,
    pub is_new: bool,
    pub is_deleted: bool,
    pub is_binary: bool,
    pub hunks: Vec<Hunk>,
}

impl FileDiff {
    pub fn changed_line_count(&self) -> usize {
        self.hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind != DiffLineKind::Context)
            .count()
    }
}

impl Hunk {
    /// Whether a new-file line number falls inside this hunk's range
    /// (with a one-line margin so findings on boundary lines match).
    pub fn covers_new_line(&self, line: u32) -> bool {
        line >= self.new_start.saturating_sub(1)
            && line
                < self
                    .new_start
                    .saturating_add(self.new_count)
                    .saturating_add(1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffError {
    pub line_no: usize,
    pub message: String,
}

impl fmt::Display for DiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line_no, self.message)
    }
}

impl std::error::Error for DiffError {}

/// Cheap structural check used by CLI input validation: the input must
/// contain file headers (`diff --git` or a `---`/`+++` pair) and at least
/// one hunk header. Mirrors the checks in `scripts/review-diff`.
pub fn has_diff_structure(input: &str) -> bool {
    let has_git_header = input.lines().any(|l| l.starts_with("diff --git "));
    let has_pair = input.lines().any(|l| l.starts_with("--- "))
        && input.lines().any(|l| l.starts_with("+++ "));
    let has_hunk = input.lines().any(|l| l.starts_with("@@ "));
    (has_git_header || has_pair) && has_hunk
}

/// Remove the `a/` or `b/` prefix git adds to diff paths.
fn git_path(raw: &str) -> &str {
    let raw = raw.trim_end();
    let trimmed = raw.trim_matches('"');
    trimmed
        .strip_prefix("a/")
        .or_else(|| trimmed.strip_prefix("b/"))
        .unwrap_or(trimmed)
}

struct HunkCounts {
    old_start: u32,
    old_count: u32,
    new_start: u32,
    new_count: u32,
}

fn parse_hunk_header(line: &str, line_no: usize) -> Result<HunkCounts, DiffError> {
    let err = |msg: &str| DiffError {
        line_no,
        message: msg.to_owned(),
    };
    let body = line
        .strip_prefix("@@ ")
        .and_then(|rest| rest.split("@@").next())
        .ok_or_else(|| err("missing hunk header body"))?;
    let mut parts = body.split_whitespace();
    let old = parts.next().ok_or_else(|| err("missing old range"))?;
    let new = parts.next().ok_or_else(|| err("missing new range"))?;
    let range = |spec: &str, side: &str| -> Result<(u32, u32), DiffError> {
        let spec = spec
            .strip_prefix(side)
            .ok_or_else(|| err("malformed range"))?;
        match spec.split_once(',') {
            Some((start, count)) => {
                let start: u32 = start.parse().map_err(|_| err("non-numeric range"))?;
                let count: u32 = count.parse().map_err(|_| err("non-numeric range"))?;
                Ok((start, count))
            }
            None => {
                let start: u32 = spec.parse().map_err(|_| err("non-numeric range"))?;
                Ok((start, 1))
            }
        }
    };
    let (old_start, old_count) = range(old, "-")?;
    let (new_start, new_count) = range(new, "+")?;
    Ok(HunkCounts {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

type OpenHunk = Option<(HunkCounts, Vec<DiffLine>, u32, u32)>; // counts, lines, old_seen, new_seen

fn flush_hunk(
    hunk: &mut OpenHunk,
    current: &mut Option<FileDiff>,
    line_no: usize,
) -> Result<(), DiffError> {
    if let Some((counts, lines, old_seen, new_seen)) = hunk.take() {
        if old_seen != counts.old_count || new_seen != counts.new_count {
            return Err(DiffError {
                line_no,
                message: format!(
                    "truncated hunk: header declares -{},{} +{},{} but body has {},{}",
                    counts.old_start,
                    counts.old_count,
                    counts.new_start,
                    counts.new_count,
                    old_seen,
                    new_seen
                ),
            });
        }
        let file = current.as_mut().ok_or_else(|| DiffError {
            line_no,
            message: "hunk without a file header".to_owned(),
        })?;
        file.hunks.push(Hunk {
            old_start: counts.old_start,
            old_count: counts.old_count,
            new_start: counts.new_start,
            new_count: counts.new_count,
            lines,
        });
    }
    Ok(())
}

fn new_file_entry() -> FileDiff {
    FileDiff {
        path: String::new(),
        old_path: None,
        is_new: false,
        is_deleted: false,
        is_binary: false,
        hunks: Vec::new(),
    }
}

/// Close the current file when it already has hunks: in a bare
/// (non-git) unified diff, the next `---` header starts a new file.
fn close_completed_file(current: &mut Option<FileDiff>, files: &mut Vec<FileDiff>) {
    if current.as_ref().is_some_and(|f| !f.hunks.is_empty()) {
        if let Some(file) = current.take() {
            files.push(file);
        }
    }
}

/// Parse a full unified diff into per-file structures.
pub fn parse_unified_diff(input: &str) -> Result<Vec<FileDiff>, DiffError> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut current: Option<FileDiff> = None;
    let mut hunk: OpenHunk = None;

    for (idx, raw) in input.lines().enumerate() {
        let line_no = idx + 1;

        // 1. An open, unsatisfied hunk consumes every line as body content,
        //    so header-looking text inside a hunk body is never misparsed.
        if let Some((counts, lines, old_seen, new_seen)) = hunk.as_mut() {
            if *old_seen < counts.old_count || *new_seen < counts.new_count {
                if raw.as_bytes().first() == Some(&b'\\') {
                    continue; // "\ No newline at end of file"
                }
                let kind = match raw.as_bytes().first() {
                    Some(b'+') => DiffLineKind::Added,
                    Some(b'-') => DiffLineKind::Removed,
                    _ => DiffLineKind::Context,
                };
                let text = match kind {
                    DiffLineKind::Context => raw.strip_prefix(' ').unwrap_or(raw).to_owned(),
                    _ => raw[1..].to_owned(),
                };
                let (old_no, new_no) = match kind {
                    DiffLineKind::Context => (
                        Some(*old_seen + counts.old_start),
                        Some(*new_seen + counts.new_start),
                    ),
                    DiffLineKind::Removed => (Some(*old_seen + counts.old_start), None),
                    DiffLineKind::Added => (None, Some(*new_seen + counts.new_start)),
                };
                match kind {
                    DiffLineKind::Context => {
                        *old_seen += 1;
                        *new_seen += 1;
                    }
                    DiffLineKind::Removed => *old_seen += 1,
                    DiffLineKind::Added => *new_seen += 1,
                }
                if *old_seen > counts.old_count || *new_seen > counts.new_count {
                    return Err(DiffError {
                        line_no,
                        message: "hunk body longer than declared range".to_owned(),
                    });
                }
                lines.push(DiffLine::new(kind, old_no, new_no, text));
                continue;
            }
        }

        // 2. The hunk is satisfied (or none is open): close it.
        flush_hunk(&mut hunk, &mut current, line_no)?;

        // 3. Header processing.
        if raw.starts_with("diff --git ") {
            if let Some(file) = current.take() {
                files.push(file);
            }
            let b_path = raw["diff --git ".len()..]
                .split_whitespace()
                .nth(1)
                .unwrap_or("");
            current = Some(FileDiff {
                path: git_path(b_path).to_owned(),
                old_path: None,
                is_new: false,
                is_deleted: false,
                is_binary: false,
                hunks: Vec::new(),
            });
            continue;
        }
        if raw.starts_with("--- ") {
            close_completed_file(&mut current, &mut files);
            if current.is_none() {
                current = Some(new_file_entry());
            }
            if let Some(file) = current.as_mut() {
                let old = git_path(&raw["--- ".len()..]);
                if old == "/dev/null" {
                    file.is_new = true;
                } else if file.old_path.is_none() {
                    file.old_path = Some(old.to_owned());
                }
            }
            continue;
        }
        if raw.starts_with("+++ ") {
            if current.is_none() {
                current = Some(new_file_entry());
            }
            if let Some(file) = current.as_mut() {
                let new = git_path(&raw["+++ ".len()..]);
                if new == "/dev/null" {
                    file.is_deleted = true;
                } else {
                    file.path = new.to_owned();
                }
            }
            continue;
        }
        if raw.starts_with("new file mode") {
            if let Some(file) = current.as_mut() {
                file.is_new = true;
            }
            continue;
        }
        if raw.starts_with("Binary files ") || raw.starts_with("GIT binary patch") {
            if let Some(file) = current.as_mut() {
                file.is_binary = true;
            }
            continue;
        }
        if raw.starts_with("@@ ") {
            flush_hunk(&mut hunk, &mut current, line_no)?;
            if current.is_none() {
                return Err(DiffError {
                    line_no,
                    message: "hunk header without a preceding file header".to_owned(),
                });
            }
            hunk = Some((parse_hunk_header(raw, line_no)?, Vec::new(), 0, 0));
            continue;
        }
        // Anything else (index lines, mode lines, text outside hunks) is ignored.
    }

    let line_no = input.lines().count().max(1);
    flush_hunk(&mut hunk, &mut current, line_no)?;

    if let Some(file) = current {
        files.push(file);
    }
    if files.is_empty() {
        return Err(DiffError {
            line_no,
            message: "no file headers found".to_owned(),
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), name);
        std::fs::read_to_string(path).expect("fixture readable")
    }

    #[test]
    fn parses_valid_fixture() {
        let files = parse_unified_diff(&fixture("valid.diff")).unwrap();
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert_eq!(f.path, "src/example.c");
        assert_eq!(f.old_path.as_deref(), Some("src/example.c"));
        assert!(!f.is_new && !f.is_deleted && !f.is_binary);
        assert_eq!(f.hunks.len(), 1);
        let h = &f.hunks[0];
        assert_eq!(
            (h.old_start, h.old_count, h.new_start, h.new_count),
            (1, 3, 1, 3)
        );
        assert_eq!(h.changed_new_lines(), vec![2]);
        assert_eq!(f.changed_line_count(), 2);
        let added = h
            .lines
            .iter()
            .find(|l| l.kind == DiffLineKind::Added)
            .unwrap();
        assert_eq!(added.new_number, Some(2));
        assert_eq!(added.text, "    return left - right;");
    }

    #[test]
    fn parses_regression_fixture() {
        let files = parse_unified_diff(&fixture("regression.diff")).unwrap();
        assert_eq!(files.len(), 1);
        let h = &files[0].hunks[0];
        assert_eq!((h.old_start, h.new_start), (10, 10));
        assert_eq!(h.changed_new_lines(), vec![13]);
    }

    #[test]
    fn rejects_empty_fixture() {
        let err = parse_unified_diff(&fixture("empty.diff")).unwrap_err();
        assert!(err.message.contains("no file headers"));
    }

    #[test]
    fn rejects_malformed_fixture() {
        assert!(parse_unified_diff(&fixture("malformed.diff")).is_err());
    }

    #[test]
    fn structure_check_matches_fixture_validity() {
        assert!(has_diff_structure(&fixture("valid.diff")));
        assert!(has_diff_structure(&fixture("regression.diff")));
        assert!(!has_diff_structure(&fixture("empty.diff")));
        assert!(!has_diff_structure(&fixture("malformed.diff")));
    }

    #[test]
    fn parses_new_and_deleted_files() {
        let diff = "\
diff --git a/added.txt b/added.txt
new file mode 100644
--- /dev/null
+++ b/added.txt
@@ -0,0 +1,2 @@
+one
+two
diff --git a/gone.txt b/gone.txt
--- a/gone.txt
+++ /dev/null
@@ -1,1 +0,0 @@
-goodbye
";
        let files = parse_unified_diff(diff).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files[0].is_new);
        assert_eq!(files[0].hunks[0].changed_new_lines(), vec![1, 2]);
        assert!(files[1].is_deleted);
        assert_eq!(files[1].hunks[0].lines[0].old_number, Some(1));
    }

    #[test]
    fn rejects_truncated_hunk() {
        let diff = "\
--- a/f.txt
+++ b/f.txt
@@ -1,3 +1,3 @@
 context
-only
";
        let err = parse_unified_diff(diff).unwrap_err();
        assert!(
            err.message.contains("truncated hunk"),
            "got: {}",
            err.message
        );
    }

    #[test]
    fn no_newline_marker_is_ignored() {
        let diff = "\
--- a/f.txt
+++ b/f.txt
@@ -1,1 +1,1 @@
-old
\\ No newline at end of file
+new
";
        let files = parse_unified_diff(diff).unwrap();
        assert_eq!(files[0].hunks[0].lines.len(), 2);
    }
}
