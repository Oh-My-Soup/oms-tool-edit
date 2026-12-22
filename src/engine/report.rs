//! The summary of a committed patch for the model.

use super::{FileOutcome, push_fmt};
use crate::hash::format_hashline_header;

pub(super) fn render_patch_summary(outcomes: &[FileOutcome]) -> String {
    let mut out = String::new();
    for (idx, file) in outcomes.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if file.removed {
            push_fmt(&mut out, format_args!("Removed `{}`.\n", file.path));
        } else if let Some(ref from) = file.moved_from {
            let tag = file.new_tag.as_deref().unwrap_or("????");
            push_fmt(
                &mut out,
                format_args!(
                    "Moved `{from}` -> `{}` ({}).\n",
                    file.path,
                    format_hashline_header(&file.path, tag)
                ),
            );
        } else if file.created {
            let tag = file.new_tag.as_deref().unwrap_or("????");
            push_fmt(
                &mut out,
                format_args!(
                    "Created `{}` ({}).\n",
                    file.path,
                    format_hashline_header(&file.path, tag)
                ),
            );
        } else {
            let tag = file.new_tag.as_deref().unwrap_or("????");
            push_fmt(
                &mut out,
                format_args!(
                    "Updated `{}` ({}).\n",
                    file.path,
                    format_hashline_header(&file.path, tag)
                ),
            );
        }

        if !file.block_resolutions.is_empty() {
            for br in &file.block_resolutions {
                push_fmt(
                    &mut out,
                    format_args!(
                        "  resolved {}* -> {} lines {}.={}\n",
                        br.anchor_line, br.kind, br.start, br.end
                    ),
                );
            }
        }
        for warn in &file.warnings {
            push_fmt(&mut out, format_args!("  warning: {warn}\n"));
        }
        if !file.diff.is_empty() {
            out.push_str(&file.diff);
            if !file.diff.ends_with('\n') {
                out.push('\n');
            }
        }
        if !file.updated_hunks.is_empty() {
            out.push_str(&file.updated_hunks);
            out.push('\n');
        }
    }
    // Strip ONLY the trailing separator newline added by `writeln!`/`push('\n')`, preserving
    // significant trailing spaces on the final displayed source line (e.g. Markdown hard breaks).
    out.strip_suffix('\n').unwrap_or(&out).to_owned()
}
