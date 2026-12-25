//! What a committed patch did, for the model and for the snapshot store.

use std::collections::BTreeSet;

use super::staging::StagedFile;
use crate::{
    auto_repair::RepairEditNote,
    diff::{
        EditDiffPreview, EditDiffPreviewOptions, build_edit_diff_preview, format_updated_hunks,
        unified_diff,
    },
    hash::format_hashline_header,
    listing::{MAX_LISTED_BYTES, clip_lines},
    modes::EditMode,
    store::EditStore,
    text::push_fmt,
    types::BlockResolution,
};

/// Bytes of diffs in one summary (64 KiB). Deleting a large file takes one short line, and its
/// diff would have all of the file.
const MAX_DIFF_BYTES: usize = 64 * 1024;

/// Summary of one file modified/created/moved/removed by a committed patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileOutcome {
    pub(crate) path: String,
    pub(crate) moved_from: Option<String>,
    pub(crate) removed: bool,
    pub(crate) created: bool,
    pub(crate) old_tag: Option<String>,
    pub(crate) new_tag: Option<String>,
    diff: String,
    updated_hunks: String,
    block_resolutions: Vec<BlockResolution>,
}

/// Complete outcome of a committed multi-file edit operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchOutcome {
    pub(crate) files: Vec<FileOutcome>,
    pub(crate) diff_previews: Vec<EditDiffPreview>,
    pub(crate) repair_notes: Vec<RepairEditNote>,
    pub(crate) resolved_mode: EditMode,
    pub rendered_summary: String,
}

impl PatchOutcome {
    /// Structured [`EditDiffPreview`]s for every changed file in this committed patch.
    #[must_use]
    pub fn diff_previews(&self) -> &[EditDiffPreview] {
        &self.diff_previews
    }

    /// Deterministic auto-repair audit notes applied prior to commit, if any.
    #[must_use]
    pub fn repair_notes(&self) -> &[RepairEditNote] {
        &self.repair_notes
    }

    /// Concrete [`EditMode`] that executed this edit.
    #[must_use]
    pub const fn resolved_mode(&self) -> EditMode {
        self.resolved_mode
    }
}

/// Build structured [`EditDiffPreview`]s for all staged files without mutating disk or store.
pub(super) fn build_staged_previews(
    files: &[StagedFile],
    preview_options: &EditDiffPreviewOptions,
) -> Vec<EditDiffPreview> {
    files
        .iter()
        .map(|file| {
            let from = file.path.as_str();
            match (&file.original, &file.target) {
                (Some(orig), None) => {
                    build_edit_diff_preview(from, "/dev/null", &orig.lf_text, "", preview_options)
                }
                (None, Some(target)) => build_edit_diff_preview(
                    "/dev/null",
                    target.path.as_str(),
                    "",
                    &target.lf_text,
                    preview_options,
                ),
                (Some(orig), Some(target)) => build_edit_diff_preview(
                    from,
                    target.path.as_str(),
                    &orig.lf_text,
                    &target.lf_text,
                    preview_options,
                ),
                (None, None) => build_edit_diff_preview(from, from, "", "", preview_options),
            }
        })
        .collect()
}

/// Describe the committed `files` and record their new versions in `store`.
pub(super) fn publish_files(files: Vec<StagedFile>, store: &EditStore) -> PatchOutcome {
    publish_files_with_meta(
        files,
        store,
        EditMode::Hashline,
        Vec::new(),
        &EditDiffPreviewOptions::default(),
    )
}

/// Describe the committed `files`, attach structured previews and repair notes, and record new
/// versions in `store`.
pub(super) fn publish_files_with_meta(
    files: Vec<StagedFile>,
    store: &EditStore,
    resolved_mode: EditMode,
    repair_notes: Vec<RepairEditNote>,
    preview_options: &EditDiffPreviewOptions,
) -> PatchOutcome {
    let diff_previews = build_staged_previews(&files, preview_options);
    // Two files can swap their paths, so the old paths go before the new versions come.
    for file in &files {
        if file.target.is_none() || file.is_move() {
            store.remove_path(file.path.as_str());
        }
    }

    let mut diff_budget = MAX_DIFF_BYTES;
    let mut line_budget = MAX_LISTED_BYTES;
    let outcomes: Vec<FileOutcome> = files
        .into_iter()
        .map(|file| {
            let diff = clip_lines(describe_change(&file), &mut diff_budget);
            let moved = file.is_move();
            let from = file.path.as_str().to_owned();
            let old_tag = file.original.map(|original| original.tag);
            let Some(target) = file.target else {
                return FileOutcome {
                    path: from,
                    moved_from: None,
                    removed: true,
                    created: false,
                    old_tag,
                    new_tag: None,
                    diff,
                    updated_hunks: String::new(),
                    block_resolutions: Vec::new(),
                };
            };

            let path = target.path.as_str().to_owned();
            let (updated_hunks, shown) = format_updated_hunks(
                &path,
                &target.tag,
                &target.lf_text,
                &target.changed_spans,
                &mut line_budget,
            );
            let seen = match target.seen {
                Some(prior) => Some(prior.into_iter().chain(shown).collect::<BTreeSet<u32>>()),
                None if resolved_mode != EditMode::Hashline => Some(shown),
                None => None,
            };
            store.record_snapshot(&path, &target.lf_text, seen);
            store.clear_noop(&path);
            FileOutcome {
                path,
                moved_from: moved.then_some(from),
                removed: false,
                created: old_tag.is_none(),
                old_tag,
                new_tag: Some(target.tag),
                diff,
                updated_hunks,
                block_resolutions: file.block_resolutions,
            }
        })
        .collect();

    PatchOutcome {
        rendered_summary: render_patch_summary(&outcomes),
        files: outcomes,
        diff_previews,
        repair_notes,
        resolved_mode,
    }
}

fn describe_change(file: &StagedFile) -> String {
    let from = file.path.as_str();
    let Some(target) = &file.target else {
        return format!("deleted {from}\n");
    };
    let to = target.path.as_str();
    match &file.original {
        None => unified_diff("/dev/null", to, "", &target.lf_text),
        Some(_) if !file.content_changes() => format!("rename from {from}\nrename to {to}\n"),
        Some(original) => unified_diff(from, to, &original.lf_text, &target.lf_text),
    }
}

fn render_patch_summary(outcomes: &[FileOutcome]) -> String {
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
