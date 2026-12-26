//! Multi-mode transactional staging, dry-run diff preview, auto-repair integration,
//! and notebook cell transactional editing.
//!
//! Every mode (`Hashline`, `Replace`, `Patch`, `Sloppy`, `Magic`) and `.ipynb` cell editing
//! flows through [`super::commit::commit_files`], guaranteeing identical brokered confinement,
//! TOCTOU verification, and rollback semantics across all modes.

use std::collections::{BTreeSet, HashMap};

use oms_contracts::RelativeResourcePath;

use super::{
    FileBackend, MAX_EDIT_FILE_BYTES, PatchExecError, PatchOutcome,
    commit::commit_files,
    move_order::{is_in_the_way, is_strict_ancestor},
    provenance::carry_seen_lines,
    report::{build_staged_previews, publish_files_with_meta},
    staging::{
        LoadedFile, StagedFile, StagedPatch, StagedTarget, load_utf8_file, parse_file_path,
        record_and_reject_noop, refuse_existing_destination, refuse_existing_new_file,
        stage_patch_with_options,
    },
};
use crate::{
    auto_repair::{AutoRepairConfig, AutoRepairOutcome, EditAutoRepair, RepairEditNote},
    budget::{ByteBudget, MAX_STAGED_BYTES},
    diff::{EditDiffPreview, compute_line_origins},
    error::{EditError, Rejection},
    hash::file_hash,
    input::{SectionTag, parse_patch},
    modes::{
        DetectedEditFormat, EditMode, EditOptions, ReplaceRequest, SloppySection, UnifiedDiffHunk,
        UnifiedFilePatch, UnifiedPatchOp, apply_replace_edits_with_repair, apply_sloppy_operations,
        apply_unified_hunks, detect_edit_format, parse_replace_script, parse_sloppy_sections,
        parse_unified_or_apply_patch, unwrap_heredoc_body,
    },
    notebook::{NotebookCellEditOp, edit_notebook_cell},
    store::{Clipboard, EditStore},
    text::{LineEndingMap, canonical_text, restore_lines_preserving_endings, split_lines},
    types::saturating_u32,
};

/// Input payload accepted by [`apply_edit_transactional`] and [`preview_edit_transactional`].
#[derive(Debug, Clone, PartialEq)]
pub enum EditInput {
    /// Textual script interpreted according to [`EditOptions::mode`] (`Hashline`, `Patch`,
    /// `Sloppy`, `Replace`, or `Magic`).
    Script {
        content: String,
        default_path: Option<String>,
    },
    /// Structured `Replace` request (`old_string` -> `new_string` batch).
    Replace(ReplaceRequest),
    /// Structured Jupyter Notebook (`.ipynb`) cell edit operation.
    NotebookCell {
        path: String,
        op: NotebookCellEditOp,
    },
}

/// Structured dry-run preview outcome carrying resolved mode and deterministic repair notes.
pub(crate) struct PreviewOutcome {
    pub(crate) diff_previews: Vec<EditDiffPreview>,
    pub(crate) resolved_mode: EditMode,
    pub(crate) repair_notes: Vec<RepairEditNote>,
}

/// Preview an edit against `backend` and `store` **without mutating disk or session state**,
/// returning structured [`EditDiffPreview`]s for every file that would be changed.
pub async fn preview_edit_transactional(
    input: &EditInput,
    options: &EditOptions,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<Vec<EditDiffPreview>, PatchExecError> {
    Ok(preview_edit_with_meta(input, options, backend, store)
        .await?
        .diff_previews)
}

/// Dry-run preview returning diff previews alongside resolved concrete mode and repair notes
/// without mutating disk or `store`.
pub(crate) async fn preview_edit_with_meta(
    input: &EditInput,
    options: &EditOptions,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<PreviewOutcome, PatchExecError> {
    let (staged, resolved_mode, repair_notes) =
        stage_edit_input(input, options, backend, store, false).await?;
    Ok(PreviewOutcome {
        diff_previews: build_staged_previews(&staged.files, &options.diff_preview),
        resolved_mode,
        repair_notes,
    })
}

/// Stage, TOCTOU-verify, and commit an edit in any [`EditMode`] (or `.ipynb` cell edit)
/// atomically through `backend`, updating `store` only after every file commits cleanly.
pub async fn apply_edit_transactional(
    input: &EditInput,
    options: &EditOptions,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<PatchOutcome, PatchExecError> {
    let (staged, resolved_mode, repair_notes) =
        stage_edit_input(input, options, backend, store, true).await?;
    commit_files(&staged.files, backend).await?;
    if resolved_mode == EditMode::Hashline {
        store.commit_clipboard(staged.clipboard);
    }
    Ok(publish_files_with_meta(
        staged.files,
        store,
        resolved_mode,
        repair_notes,
        &options.diff_preview,
    ))
}

/// Convenience helper to apply a single structured `.ipynb` cell edit transactionally with
/// full TOCTOU verification and rollback protection.
pub async fn edit_notebook_cell_transactional(
    path: &str,
    op: &NotebookCellEditOp,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<PatchOutcome, PatchExecError> {
    let input = EditInput::NotebookCell {
        path: path.to_owned(),
        op: op.clone(),
    };
    let options = EditOptions::with_mode(EditMode::Notebook);
    apply_edit_transactional(&input, &options, backend, store).await
}

async fn stage_edit_input(
    input: &EditInput,
    options: &EditOptions,
    backend: &dyn FileBackend,
    store: &EditStore,
    mutate_store: bool,
) -> Result<(StagedPatch, EditMode, Vec<RepairEditNote>), PatchExecError> {
    match input {
        EditInput::NotebookCell { path, op } => {
            let staged = stage_notebook_edit(path, op, backend, store).await?;
            Ok((staged, EditMode::Notebook, Vec::new()))
        }
        EditInput::Replace(request) => {
            let (staged, notes) = stage_replace_requests(
                std::slice::from_ref(request),
                options.auto_repair,
                backend,
                store,
                mutate_store,
            )
            .await?;
            Ok((staged, EditMode::Replace, notes))
        }
        EditInput::Script {
            content,
            default_path,
        } => {
            let unwrapped_heredoc = (options.mode == EditMode::Magic)
                .then(|| unwrap_heredoc_body(content))
                .flatten();
            let effective_mode = match options.mode {
                EditMode::Magic => {
                    let detected = detect_edit_format(content, false)?;
                    match detected.format {
                        DetectedEditFormat::Hashline => EditMode::Hashline,
                        DetectedEditFormat::Patch => EditMode::Patch,
                        DetectedEditFormat::Sloppy => EditMode::Sloppy,
                        DetectedEditFormat::Replace => EditMode::Replace,
                    }
                }
                explicit => explicit,
            };
            let effective_content = unwrapped_heredoc.as_deref().unwrap_or(content.as_str());

            match effective_mode {
                EditMode::Hashline => {
                    let (effective_patch, notes, repaired_seen) = if options.auto_repair {
                        maybe_repair_hashline_script(effective_content, backend, store).await?
                    } else {
                        (effective_content.to_owned(), Vec::new(), HashMap::new())
                    };
                    let staged = stage_patch_with_options(
                        &effective_patch,
                        backend,
                        store,
                        mutate_store,
                        &repaired_seen,
                    )
                    .await?;
                    Ok((staged, EditMode::Hashline, notes))
                }
                EditMode::Replace => {
                    let requests = parse_replace_script(
                        effective_content,
                        default_path.as_deref(),
                        options.allow_fuzzy,
                        options.fuzzy_threshold,
                    )?;
                    let (staged, notes) = stage_replace_requests(
                        &requests,
                        options.auto_repair,
                        backend,
                        store,
                        mutate_store,
                    )
                    .await?;
                    Ok((staged, EditMode::Replace, notes))
                }
                EditMode::Patch => {
                    let file_patches = parse_unified_or_apply_patch(effective_content)?;
                    let staged = stage_unified_patches(
                        &file_patches,
                        options.allow_fuzzy,
                        options.fuzzy_threshold,
                        backend,
                        store,
                        mutate_store,
                    )
                    .await?;
                    Ok((staged, EditMode::Patch, Vec::new()))
                }
                EditMode::Sloppy => {
                    let sections =
                        parse_sloppy_sections(effective_content, default_path.as_deref())?;
                    let staged =
                        stage_sloppy_sections(&sections, backend, store, mutate_store).await?;
                    Ok((staged, EditMode::Sloppy, Vec::new()))
                }
                EditMode::Magic => Err(EditError::apply(
                    "internal error: magic mode did not resolve to a concrete mode",
                )
                .into()),
                EditMode::Notebook => Err(EditError::rejected(
                    Rejection::InvalidInput,
                    "EditMode::Notebook requires structured `EditInput::NotebookCell` (`notebook_edit`), not a text script.",
                )
                .into()),
            }
        }
    }
}

async fn maybe_repair_hashline_script(
    raw_patch: &str,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<(String, Vec<RepairEditNote>, HashMap<String, BTreeSet<u32>>), PatchExecError> {
    let Ok(parsed) = parse_patch(raw_patch) else {
        return Ok((raw_patch.to_owned(), Vec::new(), HashMap::new()));
    };
    let repairer = EditAutoRepair::new(AutoRepairConfig::default());
    let mut current_patch = raw_patch.to_owned();
    let mut all_notes = Vec::new();
    let mut repaired_seen = HashMap::new();
    let mut visited = BTreeSet::new();

    for section in &parsed.sections {
        if !matches!(section.tag, SectionTag::Hash(_)) {
            continue;
        }
        let rel = parse_file_path(&section.path)?;
        if !visited.insert(rel.as_str().to_owned()) {
            continue;
        }
        let loaded = match load_utf8_file(&rel, backend).await {
            Ok(file) => file,
            Err(PatchExecError::Security(sdk_err)) => {
                return Err(PatchExecError::Security(sdk_err));
            }
            Err(PatchExecError::Edit(_)) => continue,
        };
        let (outcome, seen) = repairer.repair_hashline_patch_with_seen(
            &current_patch,
            rel.as_str(),
            &loaded.original.lf_text,
            store,
        );
        match outcome {
            AutoRepairOutcome::Unchanged => {}
            AutoRepairOutcome::Repaired {
                repaired_patch,
                notes,
            } => {
                current_patch = repaired_patch;
                all_notes.extend(notes);
                if let Some(rebased_lines) = seen {
                    repaired_seen.insert(rel.as_str().to_owned(), rebased_lines);
                }
            }
            AutoRepairOutcome::Refused { kind, reason, .. } => {
                return Err(EditError::rejected(kind, reason).into());
            }
        }
    }
    Ok((current_patch, all_notes, repaired_seen))
}

async fn stage_replace_requests(
    requests: &[ReplaceRequest],
    auto_repair: bool,
    backend: &dyn FileBackend,
    store: &EditStore,
    record_noop: bool,
) -> Result<(StagedPatch, Vec<RepairEditNote>), PatchExecError> {
    if requests.is_empty() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            "Replace input contains no file requests.",
        )
        .into());
    }
    let repairer = EditAutoRepair::new(AutoRepairConfig::default());
    let mut budget = ByteBudget::new(MAX_STAGED_BYTES);
    let mut staged_files: Vec<StagedFile> = Vec::with_capacity(requests.len());
    let mut seen_paths = BTreeSet::new();
    let mut all_notes = Vec::new();

    for req in requests {
        let rel = parse_file_path(&req.path)?;
        if !seen_paths.insert(rel.as_str().to_owned()) {
            return Err(EditError::rejected(
                Rejection::DestinationCollision,
                format!(
                    "Duplicate replace request for `{}` (combine edits into a single `edits` array).",
                    rel.as_str()
                ),
            )
            .into());
        }
        let loaded = load_utf8_file(&rel, backend).await?;
        budget.spend(loaded.original.bytes.len())?;

        let (applied, file_notes) = match apply_replace_edits_with_repair(
            rel.as_str(),
            &loaded.original.lf_text,
            &req.edits,
            req.allow_fuzzy,
            req.fuzzy_threshold,
            auto_repair.then_some(&repairer),
        ) {
            Ok(res) => res,
            Err(err) if err.kind == Rejection::NoChange && record_noop => {
                let sig = format!("replace:{}:{:?}", rel.as_str(), req.edits);
                return Err(record_and_reject_noop(rel.as_str(), &sig, store).into());
            }
            Err(err) => return Err(err.into()),
        };
        all_notes.extend(file_notes);

        let target = build_staged_target(
            rel.clone(),
            Some(rel.as_str()),
            Some(&loaded),
            &applied.text,
            applied.changed_spans,
            store,
        )?;
        staged_files.push(StagedFile {
            path: rel,
            original: Some(loaded.original),
            target: Some(target),
            block_resolutions: Vec::new(),
        });
    }

    Ok((
        StagedPatch {
            files: staged_files,
            clipboard: store.start_clipboard_batch(),
        },
        all_notes,
    ))
}

async fn stage_unified_patches(
    patches: &[UnifiedFilePatch],
    allow_fuzzy: bool,
    fuzzy_threshold: f64,
    backend: &dyn FileBackend,
    store: &EditStore,
    record_noop: bool,
) -> Result<StagedPatch, PatchExecError> {
    let mut budget = ByteBudget::new(MAX_STAGED_BYTES);

    // Pre-scan paths that will be vacated by Delete or Move so `#Create` under a vacated path
    // or swaps can be validated cleanly.
    let mut vacated: Vec<RelativeResourcePath> = Vec::new();
    let mut claimed_destinations = BTreeSet::new();
    let mut parsed_entries: Vec<(
        RelativeResourcePath,
        Option<RelativeResourcePath>,
        &UnifiedFilePatch,
    )> = Vec::with_capacity(patches.len());

    let mut seen_sources = BTreeSet::new();
    for entry in patches {
        let src = parse_file_path(&entry.path)?;
        if !seen_sources.insert(src.as_str().to_owned()) {
            return Err(EditError::rejected(
                Rejection::DestinationCollision,
                format!(
                    "Multiple patch sections target `{}`: combine hunks into one section.",
                    src.as_str()
                ),
            )
            .into());
        }
        let dest = match entry.op {
            UnifiedPatchOp::Delete => {
                vacated.push(src.clone());
                None
            }
            UnifiedPatchOp::Create => Some(src.clone()),
            UnifiedPatchOp::Update => match &entry.move_to {
                Some(raw_dest) => {
                    let parsed_dest = parse_file_path(raw_dest)?;
                    if parsed_dest != src {
                        vacated.push(src.clone());
                    }
                    Some(parsed_dest)
                }
                None => Some(src.clone()),
            },
        };
        if let Some(ref dest_path) = dest {
            if !claimed_destinations.insert(dest_path.as_str().to_owned()) {
                return Err(EditError::rejected(
                    Rejection::DestinationCollision,
                    format!(
                        "Multiple patch sections target the same destination `{}`.",
                        dest_path.as_str()
                    ),
                )
                .into());
            }
        }
        parsed_entries.push((src, dest, entry));
    }

    // Refuse ancestor/descendant destination conflicts and unsupported file-to-dir transitions.
    for dest in &claimed_destinations {
        let mut parent = dest.as_str();
        while let Some((ancestor, _)) = parent.rsplit_once('/') {
            if claimed_destinations.contains(ancestor) {
                return Err(EditError::rejected(
                    Rejection::DestinationCollision,
                    format!(
                        "Conflicting destination paths `{ancestor}` and `{dest}` cannot coexist."
                    ),
                )
                .into());
            }
            parent = ancestor;
        }
    }
    if !backend.supports_remove_empty_dir() {
        for source in &vacated {
            for (_, dest, _) in &parsed_entries {
                if let Some(dest_path) = dest {
                    if is_strict_ancestor(source, dest_path) {
                        return Err(EditError::apply(format!(
                            "Cannot replace regular file `{}` with directory for `{}` in a single patch because this backend does not support removing empty directories during rollback.",
                            source.as_str(),
                            dest_path.as_str(),
                        ))
                        .into());
                    }
                }
            }
        }
    }

    let mut staged_files: Vec<StagedFile> = Vec::with_capacity(parsed_entries.len());
    for (src, dest, entry) in parsed_entries {
        match entry.op {
            UnifiedPatchOp::Create => {
                if !vacated
                    .iter()
                    .any(|vac| is_strict_ancestor(vac, &src) || vac == &src)
                {
                    refuse_existing_new_file(&src, backend, store, record_noop).await?;
                }
                let content_lf = entry.create_content.as_deref().unwrap_or("");
                let total_lines = saturating_u32(split_lines(content_lf).0.len());
                let spans = if total_lines > 0 {
                    vec![(1, total_lines)]
                } else {
                    Vec::new()
                };
                let target =
                    build_staged_target(src.clone(), None, None, content_lf, spans, store)?;
                budget.spend(target.bytes.len())?;
                staged_files.push(StagedFile {
                    path: src,
                    original: None,
                    target: Some(target),
                    block_resolutions: Vec::new(),
                });
            }
            UnifiedPatchOp::Delete => {
                let loaded = load_utf8_file(&src, backend).await?;
                check_deleted_content(&src, &loaded.original.lf_text, &entry.hunks)?;
                budget.spend(loaded.original.bytes.len())?;
                staged_files.push(StagedFile {
                    path: src,
                    original: Some(loaded.original),
                    target: None,
                    block_resolutions: Vec::new(),
                });
            }
            UnifiedPatchOp::Update => {
                let loaded = load_utf8_file(&src, backend).await?;
                budget.spend(loaded.original.bytes.len())?;
                let dest_path = dest.unwrap_or_else(|| src.clone());
                let is_move = dest_path != src;
                if is_move && !vacated.iter().any(|vac| is_in_the_way(vac, &dest_path)) {
                    refuse_existing_destination(&src, &dest_path, backend).await?;
                }
                let (new_lf, changed_spans) = if entry.hunks.is_empty() {
                    if !is_move {
                        let err = if record_noop {
                            let sig =
                                format!("patch:self-move:{}:{:?}", src.as_str(), entry.move_to);
                            record_and_reject_noop(src.as_str(), &sig, store)
                        } else {
                            EditError::rejected(
                                Rejection::NoChange,
                                format!(
                                    "Patch for `{}` produced no change: destination resolves to the same path with no content hunks.",
                                    src.as_str()
                                ),
                            )
                        };
                        return Err(err.into());
                    }
                    (loaded.original.lf_text.clone(), Vec::new())
                } else {
                    match apply_unified_hunks(
                        src.as_str(),
                        &loaded.original.lf_text,
                        &entry.hunks,
                        allow_fuzzy,
                        fuzzy_threshold,
                    ) {
                        Ok(res) => res,
                        Err(err) if err.kind == Rejection::NoChange && record_noop && !is_move => {
                            let sig = format!("patch:{}:{:?}", src.as_str(), entry.hunks);
                            return Err(record_and_reject_noop(src.as_str(), &sig, store).into());
                        }
                        Err(err) => return Err(err.into()),
                    }
                };
                let target = build_staged_target(
                    dest_path,
                    Some(src.as_str()),
                    Some(&loaded),
                    &new_lf,
                    changed_spans,
                    store,
                )?;
                let staged = StagedFile {
                    path: src,
                    original: Some(loaded.original),
                    target: Some(target),
                    block_resolutions: Vec::new(),
                };
                if !staged.is_move() && !staged.content_changes() {
                    let err = if record_noop {
                        let sig = format!("patch:noop:{}:{:?}", staged.path.as_str(), entry.hunks);
                        record_and_reject_noop(staged.path.as_str(), &sig, store)
                    } else {
                        EditError::rejected(
                            Rejection::NoChange,
                            format!("Patch for `{}` produced no change.", staged.path.as_str()),
                        )
                    };
                    return Err(err.into());
                }
                staged_files.push(staged);
            }
        }
    }

    Ok(StagedPatch {
        files: staged_files,
        clipboard: store.start_clipboard_batch(),
    })
}

/// Refuse to delete a file that is not the one which the diff shows. A deletion without a diff has
/// no hunks and says nothing about the content.
fn check_deleted_content(
    path: &RelativeResourcePath,
    lf_text: &str,
    hunks: &[UnifiedDiffHunk],
) -> Result<(), EditError> {
    if hunks.is_empty() {
        return Ok(());
    }

    let (rest, _) = apply_unified_hunks(path.as_str(), lf_text, hunks, false, 1.0)?;
    if rest.is_empty() {
        return Ok(());
    }
    Err(EditError::rejected(
        Rejection::NoMatch,
        format!(
            "The diff that deletes `{}` does not show all of its lines, so the file may have changed.",
            path.as_str()
        ),
    ))
}

async fn stage_sloppy_sections(
    sections: &[SloppySection],
    backend: &dyn FileBackend,
    store: &EditStore,
    record_noop: bool,
) -> Result<StagedPatch, PatchExecError> {
    let mut budget = ByteBudget::new(MAX_STAGED_BYTES);
    let mut staged_files = Vec::with_capacity(sections.len());
    let mut seen: HashMap<String, usize> = HashMap::new();

    for section in sections {
        let rel = parse_file_path(&section.path)?;
        if seen
            .insert(rel.as_str().to_owned(), staged_files.len())
            .is_some()
        {
            return Err(EditError::rejected(
                Rejection::DestinationCollision,
                format!("Duplicate sloppy section for `{}`.", rel.as_str()),
            )
            .into());
        }
        let loaded = load_utf8_file(&rel, backend).await?;
        budget.spend(loaded.original.bytes.len())?;

        let (new_lf, changed_spans) = match apply_sloppy_operations(
            rel.as_str(),
            &loaded.original.lf_text,
            &section.operations,
        ) {
            Ok(res) => res,
            Err(err) if err.kind == Rejection::NoChange && record_noop => {
                let sig = format!("sloppy:{}:{:?}", rel.as_str(), section.operations);
                return Err(record_and_reject_noop(rel.as_str(), &sig, store).into());
            }
            Err(err) => return Err(err.into()),
        };

        let target = build_staged_target(
            rel.clone(),
            Some(rel.as_str()),
            Some(&loaded),
            &new_lf,
            changed_spans,
            store,
        )?;
        staged_files.push(StagedFile {
            path: rel,
            original: Some(loaded.original),
            target: Some(target),
            block_resolutions: Vec::new(),
        });
    }

    Ok(StagedPatch {
        files: staged_files,
        clipboard: store.start_clipboard_batch(),
    })
}

async fn stage_notebook_edit(
    path: &str,
    op: &NotebookCellEditOp,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<StagedPatch, PatchExecError> {
    let rel = parse_file_path(path)?;
    let loaded = load_utf8_file(&rel, backend).await?;
    let raw_text = std::str::from_utf8(&loaded.original.bytes).map_err(|err| {
        EditError::rejected(
            Rejection::InvalidNotebook,
            format!("Notebook `{}` is not valid UTF-8: {err}", rel.as_str()),
        )
    })?;
    let edited = edit_notebook_cell(rel.as_str(), raw_text, op)?;
    let lf_text = canonical_text(&edited.json);
    let total_lines = saturating_u32(split_lines(&lf_text).0.len());
    let changed_spans = edited
        .diff_preview
        .first_changed_line
        .map_or_default(|first| vec![(first, first.saturating_add(4).min(total_lines.max(first)))]);
    let seen = Some(carry_or_empty_seen(
        store,
        rel.as_str(),
        &loaded.original.lf_text,
        &lf_text,
    ));

    let target = StagedTarget {
        path: rel.clone(),
        bytes: edited.json.into_bytes(),
        tag: file_hash(&lf_text),
        lf_text,
        changed_spans,
        seen,
    };

    Ok(StagedPatch {
        files: vec![StagedFile {
            path: rel,
            original: Some(loaded.original),
            target: Some(target),
            block_resolutions: Vec::new(),
        }],
        clipboard: Clipboard::default(),
    })
}

fn carry_or_empty_seen(
    store: &EditStore,
    source_path: &str,
    old_lf: &str,
    new_lf: &str,
) -> BTreeSet<u32> {
    let Some(prior_seen) = store.seen_lines_for(source_path, old_lf) else {
        return BTreeSet::new();
    };
    let origins = compute_line_origins(old_lf, new_lf);
    carry_seen_lines(&prior_seen, &origins)
}

fn build_staged_target(
    path: RelativeResourcePath,
    source_path: Option<&str>,
    loaded: Option<&LoadedFile>,
    new_lf: &str,
    changed_spans: Vec<(u32, u32)>,
    store: &EditStore,
) -> Result<StagedTarget, EditError> {
    let (lines, trailing_newline) = split_lines(new_lf);
    let owned_lines: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
    let origins: Vec<Option<usize>> = loaded.map_or_else(
        || vec![None; owned_lines.len()],
        |file| compute_line_origins(&file.original.lf_text, new_lf),
    );
    let endings = loaded.map_or_else(LineEndingMap::default, |file| file.endings.clone());
    let had_bom = loaded.is_some_and(|file| file.had_bom);
    let serialized = restore_lines_preserving_endings(
        &owned_lines,
        &origins,
        trailing_newline,
        &endings,
        had_bom,
    );
    if serialized.len() > MAX_EDIT_FILE_BYTES {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Staged output for `{}` ({} bytes) exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes).",
                path.as_str(),
                serialized.len()
            ),
        ));
    }
    let canonical = canonical_text(&serialized);
    let total_lines = saturating_u32(split_lines(&canonical).0.len());
    let seen = match loaded {
        None => Some((1..=total_lines).collect()),
        Some(file) => {
            let lookup_path = source_path.unwrap_or_else(|| path.as_str());
            Some(carry_or_empty_seen(
                store,
                lookup_path,
                &file.original.lf_text,
                &canonical,
            ))
        }
    };

    Ok(StagedTarget {
        path,
        bytes: serialized.into_bytes(),
        tag: file_hash(&canonical),
        lf_text: canonical,
        changed_spans,
        seen,
    })
}
