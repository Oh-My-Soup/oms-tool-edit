//! `EditMode::Magic` — deterministic, fail-closed auto-detection of `Hashline`, `Patch`,
//! `Sloppy`, or `Replace` edit inputs.

use serde::{Deserialize, Serialize};

use crate::{
    error::{EditError, Rejection},
    hash::{NEW_FILE_TAG, is_snapshot_tag},
    text::canonical_text,
};

/// Concrete edit format selected by [`detect_edit_format`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectedEditFormat {
    Hashline,
    Patch,
    Sloppy,
    Replace,
}

/// Explanation returned by [`detect_edit_format`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MagicDetection {
    pub format: DetectedEditFormat,
    pub reason: String,
}

/// Deterministically classify an edit payload into [`DetectedEditFormat`].
///
/// Fails closed with [`Rejection::Parse`] if the payload is empty, unrecognized, or mixes
/// mutually incompatible edit syntaxes.
pub fn detect_edit_format(
    raw_input: &str,
    has_explicit_replace_fields: bool,
) -> Result<MagicDetection, EditError> {
    if has_explicit_replace_fields {
        return Ok(MagicDetection {
            format: DetectedEditFormat::Replace,
            reason: "explicit replace parameters (`old_string`/`edits`) provided".to_owned(),
        });
    }

    let normalized = canonical_text(raw_input);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            "Magic mode received empty edit input.",
        ));
    }

    // Strip optional shell heredoc wrapper (`<<EOF` ... `EOF`).
    let lines: Vec<&str> = strip_heredoc_lines(trimmed);
    let first_non_empty = lines
        .iter()
        .copied()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let first_trimmed = first_non_empty.trim();

    let has_codex_file_header = lines.iter().any(|line| {
        let cur = line.trim();
        cur.starts_with("*** Add File:")
            || cur.starts_with("*** Update File:")
            || cur.starts_with("*** Delete File:")
    });
    let has_hashline_header = lines
        .iter()
        .any(|line| is_hashline_section_header(line.trim()));
    let has_sloppy_header = lines.iter().any(|line| {
        let cur = line.trim_start();
        cur.starts_with("@@:open ") || cur == "@@:find"
    });
    let has_unified_diff = lines.iter().any(|line| line.starts_with("diff --git "))
        || (lines.iter().any(|line| line.starts_with("--- "))
            && lines.iter().any(|line| line.starts_with("+++ "))
            && lines.iter().any(|line| line.starts_with("@@ ")));
    let has_search_replace = lines
        .iter()
        .any(|line| matches!(line.trim(), "<<<<<<< SEARCH" | "<<<<<<<"))
        && lines.iter().any(|line| line.trim() == "=======")
        && lines
            .iter()
            .any(|line| matches!(line.trim(), ">>>>>>> REPLACE" | ">>>>>>>"));

    // 1. Codex `*** Begin Patch` vs Hashline `*** Begin Patch` envelope.
    if first_trimmed == "*** Begin Patch" {
        if has_codex_file_header && has_hashline_header {
            return Err(EditError::parse(
                "Ambiguous magic input: mixes Codex `*** Update/Add/Delete File:` headers with Hashline `[path#TAG]` headers.",
            ));
        }
        if has_codex_file_header {
            return Ok(MagicDetection {
                format: DetectedEditFormat::Patch,
                reason: "detected Codex `*** Begin Patch` multi-file patch envelope".to_owned(),
            });
        }
        if has_hashline_header {
            return Ok(MagicDetection {
                format: DetectedEditFormat::Hashline,
                reason: "detected Hashline `[path#TAG]` patch inside `*** Begin Patch` envelope"
                    .to_owned(),
            });
        }
        return Err(EditError::parse(
            "Magic mode saw `*** Begin Patch` without valid Codex file headers or Hashline `[path#TAG]` sections.",
        ));
    }

    // 2. Standard unified diff (`diff --git` or `---`/`+++`/`@@`).
    if first_trimmed.starts_with("diff --git ")
        || first_trimmed.starts_with("--- ")
        || (has_unified_diff && !has_hashline_header && !has_sloppy_header)
    {
        if has_hashline_header {
            return Err(EditError::parse(
                "Ambiguous magic input: mixes unified diff headers with Hashline `[path#TAG]` sections.",
            ));
        }
        return Ok(MagicDetection {
            format: DetectedEditFormat::Patch,
            reason: "detected standard unified diff format".to_owned(),
        });
    }

    // 3. Codex file headers without wrapper? Still reject unless unambiguous `*** Begin Patch`,
    //    or route cleanly to Patch if it starts with `*** Add/Update/Delete File:`.
    if first_trimmed.starts_with("*** Add File:")
        || first_trimmed.starts_with("*** Update File:")
        || first_trimmed.starts_with("*** Delete File:")
    {
        return Ok(MagicDetection {
            format: DetectedEditFormat::Patch,
            reason: "detected apply_patch file directive headers".to_owned(),
        });
    }

    // 4. Sloppy mode (`@@:open <path>` / `@@:find`).
    if first_trimmed.starts_with("@@:open ") || first_trimmed == "@@:find" {
        return Ok(MagicDetection {
            format: DetectedEditFormat::Sloppy,
            reason: "detected Sloppy `@@:open` / `@@:find` directive format".to_owned(),
        });
    }

    // 5. Hashline `[path#TAG]` section header.
    if is_hashline_section_header(first_trimmed) {
        if has_sloppy_header || has_codex_file_header {
            return Err(EditError::parse(
                "Ambiguous magic input: mixes Hashline `[path#TAG]` sections with another edit format.",
            ));
        }
        return Ok(MagicDetection {
            format: DetectedEditFormat::Hashline,
            reason: "detected Hashline `[path#TAG]` section header".to_owned(),
        });
    }

    // 6. Search/replace conflict blocks or JSON replace request.
    if has_search_replace {
        return Ok(MagicDetection {
            format: DetectedEditFormat::Replace,
            reason: "detected `<<<<<<< SEARCH` / `=======` / `>>>>>>> REPLACE` blocks".to_owned(),
        });
    }

    if first_trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let is_replace_json = value
                .as_object()
                .is_some_and(|obj| obj.contains_key("old_string") || obj.contains_key("edits"));
            if is_replace_json {
                return Ok(MagicDetection {
                    format: DetectedEditFormat::Replace,
                    reason: "detected structured JSON replace payload".to_owned(),
                });
            }
        }
    }

    Err(EditError::parse(
        "Magic mode could not unambiguously detect the edit format. Provide Hashline `[path#TAG]`, unified diff / `*** Begin Patch`, Sloppy `@@:open`/`@@:find`, or Replace `<<<<<<< SEARCH` / JSON input.",
    ))
}

fn strip_heredoc_lines(trimmed: &str) -> Vec<&str> {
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

fn is_hashline_section_header(trimmed: &str) -> bool {
    let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return false;
    };
    let Some((path, tag)) = inner.rsplit_once('#') else {
        return false;
    };
    let clean_path = path.trim();
    let clean_tag = tag.trim();
    !clean_path.is_empty()
        && (clean_tag.eq_ignore_ascii_case(NEW_FILE_TAG) || is_snapshot_tag(clean_tag))
}
