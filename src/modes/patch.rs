//! `EditMode::Patch` — multi-hunk and multi-file unified diff & Codex `apply_patch` parser
//! and bounded hunk placement engine.

mod apply;

use serde::{Deserialize, Serialize};

pub use self::apply::apply_unified_hunks;
use crate::{
    error::{EditError, Rejection},
    text::canonical_text,
};

/// Maximum file patches allowed in one multi-file patch document.
const MAX_FILES_PER_PATCH: usize = 256;

/// Maximum hunks allowed per file.
const MAX_HUNKS_PER_FILE: usize = 512;

/// File-level operation in a parsed unified or `apply_patch` section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnifiedPatchOp {
    Create,
    Update,
    Delete,
}

/// One body row inside a [`UnifiedDiffHunk`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub enum UnifiedHunkLine {
    Context(String),
    Remove(String),
    Add(String),
    NoNewlineAtEof,
}

/// One parsed unified diff or Codex `apply_patch` hunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedDiffHunk {
    pub old_start: Option<u32>,
    pub old_count: Option<u32>,
    pub new_start: Option<u32>,
    pub new_count: Option<u32>,
    pub header: Option<String>,
    pub lines: Vec<UnifiedHunkLine>,
    pub end_of_file: bool,
}

/// One file section parsed from a unified diff or Codex `apply_patch` envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedFilePatch {
    pub path: String,
    pub op: UnifiedPatchOp,
    pub move_to: Option<String>,
    pub create_content: Option<String>,
    pub hunks: Vec<UnifiedDiffHunk>,
}

/// Parse either a Codex `*** Begin Patch` envelope OR a standard unified diff (`diff --git`
/// or `--- a/...` / `+++ b/...`) into ordered [`UnifiedFilePatch`] entries.
pub fn parse_unified_or_apply_patch(raw: &str) -> Result<Vec<UnifiedFilePatch>, EditError> {
    let normalized = canonical_text(raw);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            "Empty patch input.",
        ));
    }

    let lines = unwrap_heredoc(trimmed);
    let first = lines
        .iter()
        .copied()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();

    let patches = if first == "*** Begin Patch"
        || first.starts_with("*** Add File:")
        || first.starts_with("*** Update File:")
        || first.starts_with("*** Delete File:")
    {
        parse_codex_apply_patch(&lines)?
    } else {
        parse_standard_unified_diff(&lines)?
    };

    if patches.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            "Patch contains no file operations.",
        ));
    }
    if patches.len() > MAX_FILES_PER_PATCH {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Patch targets {} files (maximum is {MAX_FILES_PER_PATCH}).",
                patches.len()
            ),
        ));
    }
    Ok(patches)
}

fn unwrap_heredoc(trimmed: &str) -> Vec<&str> {
    let lines: Vec<&str> = trimmed.split('\n').collect();
    if lines.len() >= 2 {
        let first = lines.first().copied().unwrap_or("").trim();
        let last = lines.last().copied().unwrap_or("").trim();
        if matches!(first, "<<EOF" | "<<'EOF'" | "<<\"EOF\"") && last == "EOF" {
            return lines
                .get(1..lines.len().saturating_sub(1))
                .unwrap_or(&[])
                .to_vec();
        }
    }
    lines
}

fn parse_codex_apply_patch(lines: &[&str]) -> Result<Vec<UnifiedFilePatch>, EditError> {
    let mut start_idx = 0usize;
    while lines
        .get(start_idx)
        .is_some_and(|line| line.trim().is_empty())
    {
        start_idx = start_idx.saturating_add(1);
    }

    let has_begin = lines
        .get(start_idx)
        .is_some_and(|line| line.trim() == "*** Begin Patch");
    let mut end_idx = lines.len();
    while end_idx > start_idx
        && lines
            .get(end_idx.saturating_sub(1))
            .is_some_and(|line| line.trim().is_empty())
    {
        end_idx = end_idx.saturating_sub(1);
    }

    if has_begin {
        start_idx = start_idx.saturating_add(1);
        if lines
            .get(end_idx.saturating_sub(1))
            .is_none_or(|line| line.trim() != "*** End Patch")
        {
            return Err(EditError::parse(
                "Unterminated `*** Begin Patch`: missing matching `*** End Patch`.",
            ));
        }
        end_idx = end_idx.saturating_sub(1);
    }

    let mut entries = Vec::new();
    let mut cursor = start_idx;
    while cursor < end_idx {
        let line = lines.get(cursor).copied().unwrap_or("");
        let trimmed = line.trim();
        if trimmed.is_empty() {
            cursor = cursor.saturating_add(1);
            continue;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Add File:") {
            let path = raw_path.trim().to_owned();
            if path.is_empty() {
                return Err(EditError::parse(format!(
                    "Line {}: `*** Add File:` requires a file path.",
                    cursor.saturating_add(1)
                )));
            }
            cursor = cursor.saturating_add(1);
            let mut content = String::new();
            while cursor < end_idx {
                let row = lines.get(cursor).copied().unwrap_or("");
                let Some(added) = row.strip_prefix('+') else {
                    break;
                };
                content.push_str(added);
                content.push('\n');
                cursor = cursor.saturating_add(1);
            }
            entries.push(UnifiedFilePatch {
                path,
                op: UnifiedPatchOp::Create,
                move_to: None,
                create_content: Some(content),
                hunks: Vec::new(),
            });
            continue;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Delete File:") {
            let path = raw_path.trim().to_owned();
            if path.is_empty() {
                return Err(EditError::parse(format!(
                    "Line {}: `*** Delete File:` requires a file path.",
                    cursor.saturating_add(1)
                )));
            }
            entries.push(UnifiedFilePatch {
                path,
                op: UnifiedPatchOp::Delete,
                move_to: None,
                create_content: None,
                hunks: Vec::new(),
            });
            cursor = cursor.saturating_add(1);
            continue;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Update File:") {
            let path = raw_path.trim().to_owned();
            if path.is_empty() {
                return Err(EditError::parse(format!(
                    "Line {}: `*** Update File:` requires a file path.",
                    cursor.saturating_add(1)
                )));
            }
            cursor = cursor.saturating_add(1);
            let mut move_to = None;
            if cursor < end_idx {
                if let Some(dest) = lines
                    .get(cursor)
                    .copied()
                    .unwrap_or("")
                    .trim()
                    .strip_prefix("*** Move to:")
                {
                    let clean_dest = dest.trim();
                    if clean_dest.is_empty() {
                        return Err(EditError::parse(format!(
                            "Line {}: `*** Move to:` requires a destination path.",
                            cursor.saturating_add(1)
                        )));
                    }
                    move_to = Some(clean_dest.to_owned());
                    cursor = cursor.saturating_add(1);
                }
            }
            let body_start = cursor;
            while cursor < end_idx {
                let row = lines.get(cursor).copied().unwrap_or("");
                if row.starts_with("*** Add File:")
                    || row.starts_with("*** Delete File:")
                    || row.starts_with("*** Update File:")
                {
                    break;
                }
                cursor = cursor.saturating_add(1);
            }
            let body = lines.get(body_start..cursor).unwrap_or(&[]);
            let hunks = parse_hunk_lines(body, &path)?;
            if hunks.is_empty() && move_to.is_none() {
                return Err(EditError::parse(format!(
                    "Update section for `{path}` contains no hunks and no `*** Move to:` directive."
                )));
            }
            entries.push(UnifiedFilePatch {
                path,
                op: UnifiedPatchOp::Update,
                move_to,
                create_content: None,
                hunks,
            });
            continue;
        }

        return Err(EditError::parse(format!(
            "Line {}: invalid patch directive `{trimmed}`. Expected `*** Add File:`, `*** Update File:`, or `*** Delete File:`.",
            cursor.saturating_add(1)
        )));
    }

    Ok(entries)
}

fn parse_standard_unified_diff(lines: &[&str]) -> Result<Vec<UnifiedFilePatch>, EditError> {
    let mut entries = Vec::new();
    let mut cursor = 0usize;

    while cursor < lines.len() {
        let row = lines.get(cursor).copied().unwrap_or("");
        if row.trim().is_empty() {
            cursor = cursor.saturating_add(1);
            continue;
        }

        let mut git_old: Option<String> = None;
        let mut git_new: Option<String> = None;
        let mut rename_from: Option<String> = None;
        let mut rename_to: Option<String> = None;

        if let Some(rest) = row.strip_prefix("diff --git ") {
            let (old_p, new_p) = parse_diff_git_paths(rest);
            git_old = old_p;
            git_new = new_p;
            cursor = cursor.saturating_add(1);
            // Consume git extended headers (`index`, `old mode`, `new file mode`, `rename from/to`, etc.).
            while let Some(&meta) = lines.get(cursor) {
                if meta.starts_with("--- ")
                    || meta.starts_with("+++ ")
                    || meta.starts_with("@@ ")
                    || meta.starts_with("diff --git ")
                {
                    break;
                }
                if let Some(from) = meta.strip_prefix("rename from ") {
                    rename_from = Some(from.trim().to_owned());
                } else if let Some(to) = meta.strip_prefix("rename to ") {
                    rename_to = Some(to.trim().to_owned());
                }
                cursor = cursor.saturating_add(1);
            }
        }

        let mut old_header: Option<String> = None;
        let mut new_header: Option<String> = None;
        if let Some(raw_old) = lines.get(cursor).and_then(|line| line.strip_prefix("--- ")) {
            old_header = Some(clean_diff_path(raw_old, "a/"));
            cursor = cursor.saturating_add(1);
        }
        if let Some(raw_new) = lines.get(cursor).and_then(|line| line.strip_prefix("+++ ")) {
            new_header = Some(clean_diff_path(raw_new, "b/"));
            cursor = cursor.saturating_add(1);
        }

        if old_header.is_none() && new_header.is_none() && rename_from.is_none() {
            return Err(EditError::parse(format!(
                "Line {}: expected unified diff file header (`diff --git` or `--- `/`+++ `), got `{row}`.",
                cursor.saturating_add(1)
            )));
        }

        let body_start = cursor;
        let mut in_counted_hunk = false;
        let mut remaining_old = 0usize;
        let mut remaining_new = 0usize;
        while let Some(&inner) = lines.get(cursor) {
            if inner.starts_with("diff --git ") {
                break;
            }
            if in_counted_hunk && (remaining_old > 0 || remaining_new > 0) {
                if inner.starts_with(' ') || inner.is_empty() {
                    remaining_old = remaining_old.saturating_sub(1);
                    remaining_new = remaining_new.saturating_sub(1);
                    cursor = cursor.saturating_add(1);
                    continue;
                }
                if inner.starts_with('-') {
                    remaining_old = remaining_old.saturating_sub(1);
                    cursor = cursor.saturating_add(1);
                    continue;
                }
                if inner.starts_with('+') {
                    remaining_new = remaining_new.saturating_sub(1);
                    cursor = cursor.saturating_add(1);
                    continue;
                }
                if inner.starts_with("\\ No newline at end of file") {
                    cursor = cursor.saturating_add(1);
                    continue;
                }
            }

            if inner.starts_with("--- ")
                && lines
                    .get(cursor.saturating_add(1))
                    .is_some_and(|next| next.starts_with("+++ "))
                && looks_like_unified_file_header_pair(lines, cursor)
            {
                break;
            }

            if inner == "@@" || inner.starts_with("@@ ") {
                let parsed_hdr = parse_hunk_header(inner);
                if let (Some(old_c), Some(new_c)) = (parsed_hdr.old_count, parsed_hdr.new_count) {
                    in_counted_hunk = true;
                    remaining_old = old_c as usize;
                    remaining_new = new_c as usize;
                } else {
                    in_counted_hunk = false;
                    remaining_old = 0;
                    remaining_new = 0;
                }
            }
            cursor = cursor.saturating_add(1);
        }
        let body = lines.get(body_start..cursor).unwrap_or(&[]);

        let old_path = rename_from.or(old_header).or(git_old);
        let new_path = rename_to.or(new_header).or(git_new);

        let is_create = old_path.as_deref() == Some("/dev/null");
        let is_delete = new_path.as_deref() == Some("/dev/null");

        if is_create {
            let path = new_path
                .filter(|val| val != "/dev/null" && !val.is_empty())
                .ok_or_else(|| {
                    EditError::parse("Created file diff is missing `+++` target path.")
                })?;
            let hunks = parse_hunk_lines(body, &path)?;
            let mut content = String::new();
            let mut no_trailing_nl = false;
            for hunk in &hunks {
                for hline in &hunk.lines {
                    match hline {
                        UnifiedHunkLine::Add(text) | UnifiedHunkLine::Context(text) => {
                            content.push_str(text);
                            content.push('\n');
                        }
                        UnifiedHunkLine::NoNewlineAtEof => {
                            no_trailing_nl = true;
                        }
                        UnifiedHunkLine::Remove(_) => {}
                    }
                }
            }
            if no_trailing_nl && content.ends_with('\n') {
                content.pop();
            }
            entries.push(UnifiedFilePatch {
                path,
                op: UnifiedPatchOp::Create,
                move_to: None,
                create_content: Some(content),
                hunks: Vec::new(),
            });
            continue;
        }

        if is_delete {
            let path = old_path
                .filter(|val| val != "/dev/null" && !val.is_empty())
                .ok_or_else(|| {
                    EditError::parse("Deleted file diff is missing `---` source path.")
                })?;
            let hunks = parse_hunk_lines(body, &path)?;
            entries.push(UnifiedFilePatch {
                path,
                op: UnifiedPatchOp::Delete,
                move_to: None,
                create_content: None,
                hunks,
            });
            continue;
        }

        let src_path = old_path
            .clone()
            .or_else(|| new_path.clone())
            .filter(|val| !val.is_empty())
            .ok_or_else(|| EditError::parse("Unified diff section is missing file path."))?;
        let move_to = new_path.filter(|dest| dest != &src_path);
        let hunks = parse_hunk_lines(body, &src_path)?;
        if hunks.is_empty() && move_to.is_none() {
            return Err(EditError::parse(format!(
                "Unified diff for `{src_path}` contains no `@@` hunks."
            )));
        }
        entries.push(UnifiedFilePatch {
            path: src_path,
            op: UnifiedPatchOp::Update,
            move_to,
            create_content: None,
            hunks,
        });
    }

    Ok(entries)
}

fn parse_diff_git_paths(rest: &str) -> (Option<String>, Option<String>) {
    let mut parts = rest.split_whitespace();
    let old_part = parts.next().map(|raw| clean_diff_path(raw, "a/"));
    let new_part = parts.next().map(|raw| clean_diff_path(raw, "b/"));
    (old_part, new_part)
}

fn clean_diff_path(raw: &str, strip_prefix: &str) -> String {
    let before_tab = raw.split('\t').next().unwrap_or(raw).trim();
    let unquoted = before_tab
        .strip_prefix('"')
        .and_then(|val| val.strip_suffix('"'))
        .unwrap_or(before_tab);
    if unquoted == "/dev/null" {
        return "/dev/null".to_owned();
    }
    unquoted
        .strip_prefix(strip_prefix)
        .unwrap_or(unquoted)
        .to_owned()
}

fn looks_like_unified_file_header_pair(lines: &[&str], cursor: usize) -> bool {
    let old_line = lines.get(cursor).copied().unwrap_or("");
    let new_line = lines.get(cursor.saturating_add(1)).copied().unwrap_or("");
    if old_line.trim() == "--- /dev/null" || new_line.trim() == "+++ /dev/null" {
        return true;
    }
    let next_non_empty = lines
        .get(cursor.saturating_add(2)..)
        .unwrap_or(&[])
        .iter()
        .copied()
        .find(|line| !line.trim().is_empty());
    match next_non_empty {
        None => true,
        Some(line) => {
            line == "@@"
                || line.starts_with("@@ ")
                || line.starts_with("diff --git ")
                || line.starts_with("--- ")
        }
    }
}

fn parse_hunk_lines(body: &[&str], path: &str) -> Result<Vec<UnifiedDiffHunk>, EditError> {
    let mut hunks: Vec<UnifiedDiffHunk> = Vec::new();
    let mut current: Option<UnifiedDiffHunk> = None;
    let mut seen_old = 0usize;
    let mut seen_new = 0usize;
    let mut pending_empty = 0usize;

    for &raw_line in body {
        if raw_line.trim() == "*** End of File" {
            pending_empty = 0;
            if let Some(hunk) = current.as_mut() {
                hunk.end_of_file = true;
            }
            continue;
        }
        if raw_line == "@@" || raw_line.starts_with("@@ ") {
            pending_empty = 0;
            seen_old = 0;
            seen_new = 0;
            if let Some(finished) = current.take() {
                hunks.push(finished);
            }
            current = Some(parse_hunk_header(raw_line));
            continue;
        }
        if raw_line.starts_with("\\ No newline at end of file") {
            if let Some(hunk) = current.as_mut() {
                for _ in 0..pending_empty {
                    hunk.lines.push(UnifiedHunkLine::Context(String::new()));
                }
                pending_empty = 0;
                hunk.lines.push(UnifiedHunkLine::NoNewlineAtEof);
            }
            continue;
        }
        if raw_line.is_empty() {
            let Some(hunk) = current.as_mut() else {
                continue;
            };
            if let (Some(old_c), Some(new_c)) = (hunk.old_count, hunk.new_count) {
                if seen_old < old_c as usize || seen_new < new_c as usize {
                    // Standard diff tools sometimes strip the single space on empty context lines.
                    hunk.lines.push(UnifiedHunkLine::Context(String::new()));
                    seen_old = seen_old.saturating_add(1);
                    seen_new = seen_new.saturating_add(1);
                }
            } else {
                // Defer empty lines in uncounted hunks: keep if more hunk body lines follow,
                // discard if they are trailing blank separators between hunks/file sections.
                pending_empty = pending_empty.saturating_add(1);
            }
            continue;
        }
        if current.is_none() && raw_line.trim().is_empty() {
            continue;
        }

        let hunk = current.get_or_insert_with(|| UnifiedDiffHunk {
            old_start: None,
            old_count: None,
            new_start: None,
            new_count: None,
            header: None,
            lines: Vec::new(),
            end_of_file: false,
        });

        let parsed_line = if let Some(rest) = raw_line.strip_prefix(' ') {
            seen_old = seen_old.saturating_add(1);
            seen_new = seen_new.saturating_add(1);
            UnifiedHunkLine::Context(rest.to_owned())
        } else if let Some(rest) = raw_line.strip_prefix('-') {
            seen_old = seen_old.saturating_add(1);
            UnifiedHunkLine::Remove(rest.to_owned())
        } else if let Some(rest) = raw_line.strip_prefix('+') {
            seen_new = seen_new.saturating_add(1);
            UnifiedHunkLine::Add(rest.to_owned())
        } else {
            return Err(EditError::parse(format!(
                "Invalid diff line `{raw_line}` in patch for `{path}` (expected ` `, `-`, `+`, or `@@`)."
            )));
        };
        for _ in 0..pending_empty {
            hunk.lines.push(UnifiedHunkLine::Context(String::new()));
        }
        pending_empty = 0;
        hunk.lines.push(parsed_line);
    }

    if let Some(finished) = current {
        hunks.push(finished);
    }
    if hunks.len() > MAX_HUNKS_PER_FILE {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Patch for `{path}` has {} hunks (maximum is {MAX_HUNKS_PER_FILE}).",
                hunks.len()
            ),
        ));
    }
    Ok(hunks)
}

fn parse_hunk_header(line: &str) -> UnifiedDiffHunk {
    // Standard unified diff header: `@@ -old_s[,old_c] +new_s[,new_c] @@ [optional context]`
    if let Some(after_open) = line.strip_prefix("@@ ") {
        if let Some((coords, tail)) = after_open.split_once(" @@") {
            let mut parts = coords.split_whitespace();
            let old_part = parts.next().and_then(|tok| tok.strip_prefix('-'));
            let new_part = parts.next().and_then(|tok| tok.strip_prefix('+'));
            if let (Some(old_spec), Some(new_spec)) = (old_part, new_part) {
                if let (Some((old_s, old_c)), Some((new_s, new_c))) =
                    (parse_range_spec(old_spec), parse_range_spec(new_spec))
                {
                    let header = tail.trim();
                    return UnifiedDiffHunk {
                        old_start: Some(old_s),
                        old_count: Some(old_c),
                        new_start: Some(new_s),
                        new_count: Some(new_c),
                        header: (!header.is_empty()).then(|| header.to_owned()),
                        lines: Vec::new(),
                        end_of_file: false,
                    };
                }
            }
        }
        // Codex `apply_patch` context header: `@@ fn foo()`
        let header = after_open.trim();
        return UnifiedDiffHunk {
            old_start: None,
            old_count: None,
            new_start: None,
            new_count: None,
            header: (!header.is_empty()).then(|| header.to_owned()),
            lines: Vec::new(),
            end_of_file: false,
        };
    }

    UnifiedDiffHunk {
        old_start: None,
        old_count: None,
        new_start: None,
        new_count: None,
        header: None,
        lines: Vec::new(),
        end_of_file: false,
    }
}

fn parse_range_spec(spec: &str) -> Option<(u32, u32)> {
    if let Some((start_str, count_str)) = spec.split_once(',') {
        Some((start_str.parse().ok()?, count_str.parse().ok()?))
    } else {
        Some((spec.parse().ok()?, 1))
    }
}
