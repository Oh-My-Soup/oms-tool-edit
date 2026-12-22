//! Multi-file staged hashline patch engine with authored-order clipboard resolution,
//! dependency-ordered moves & swap-cycle handling, pre-commit size validation,
//! compensating rollback on commit failure, and deferred store/clipboard publication.

mod backend;
mod commit;
mod provenance;
mod report;
mod staging;

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write as _,
};

use oms_sdk::SdkError;

pub use self::backend::{BackendError, BrokerFileBackend, FileBackend};
use self::{
    backend::map_backend_error,
    commit::{MoveStep, RollbackOp, plan_move_schedule, unwind_rollback_stack},
    provenance::{build_tag_mismatch_error, carry_seen_lines, check_seen_lines_provenance},
    report::render_patch_summary,
    staging::{
        FileAccumulator, StagedAction, handle_header_only, load_utf8_file, parse_non_root_rel,
        record_and_reject_noop, validate_staged_size,
    },
};
use crate::{
    apply::{apply_edits_detailed, split_content_and_trailing_nl},
    block::resolve_block_edits,
    clipboard::resolve_clipboard_edits,
    diff::{format_updated_hunks, unified_diff},
    error::{EditError, Rejection},
    hash::{file_hash, format_hashline_header, payload_hash, split_addressable_file_lines},
    input::{SectionTag, parse_patch},
    parser::validate_section_invariants,
    store::EditStore,
    text::{restore_lines_preserving_endings, strip_bom},
    types::{BlockResolution, Edit, FileOp},
};

/// Maximum single file size read or written by the hashline edit engine (4 MiB).
pub const MAX_EDIT_FILE_BYTES: usize = 4 * 1024 * 1024;

fn usize_to_u32(val: usize) -> u32 {
    u32::try_from(val).unwrap_or(u32::MAX)
}

fn push_fmt(out: &mut String, args: std::fmt::Arguments<'_>) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "fmt::Write for String is infallible"
    )]
    let _ = out.write_fmt(args);
}

/// Summary of one file modified/created/moved/removed by a committed patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOutcome {
    pub path: String,
    pub moved_from: Option<String>,
    pub removed: bool,
    pub created: bool,
    pub old_tag: Option<String>,
    pub new_tag: Option<String>,
    pub diff: String,
    pub updated_hunks: String,
    pub block_resolutions: Vec<BlockResolution>,
    pub warnings: Vec<String>,
}

/// Complete outcome of a committed multi-file hashline patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchOutcome {
    pub files: Vec<FileOutcome>,
    pub rendered_summary: String,
}

/// Error returned by [`apply_patch_transactional`]: either a hard security/fencing `SdkError`
/// or a semantic/recoverable `EditError`.
#[derive(Debug)]
pub enum PatchExecError {
    Security(SdkError),
    Edit(EditError),
}

impl From<EditError> for PatchExecError {
    fn from(value: EditError) -> Self {
        Self::Edit(value)
    }
}

enum StoreUpdate {
    RecordSnapshot {
        path: String,
        lf_text: String,
        seen: Option<BTreeSet<u32>>,
    },
    RemovePath(String),
}

/// Execute a multi-file hashline patch with full in-memory staging, authored-order clipboard
/// resolution, dependency-ordered moves (including cyclic swaps via temporary staging paths),
/// pre-commit byte-size validation, compensating rollback on commit failure, and deferred
/// snapshot/clipboard publication.
pub async fn apply_patch_transactional(
    raw_patch: &str,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<PatchOutcome, PatchExecError> {
    let patch = parse_patch(raw_patch)?;
    let patch_payload_key = payload_hash(raw_patch);

    // Phase 1A: Parse section paths & bodies while preserving exact authored document order.
    let mut parsed_sections = Vec::with_capacity(patch.sections.len());
    for sec in patch.sections {
        let rel = parse_non_root_rel(&sec.path)?;
        if sec.is_header_only() {
            return Err(handle_header_only(&rel, backend, store).await);
        }
        let body = sec.parse_body()?;
        parsed_sections.push((rel, sec, body));
    }

    // Phase 1B: Walk sections in strict authored document order!
    // - Load each unique file ONCE and verify its `#TAG` + seen-line provenance.
    // - Resolve `*` structural blocks and clipboard `CUT`/`PUT @reg` strictly in authored order
    //   so interleaved sections targeting the same file (`A -> B -> A`) NEVER reorder registers!
    let mut batch_clipboard = store.start_clipboard_batch();
    let mut file_order: Vec<String> = Vec::new();
    let mut accumulators: HashMap<String, FileAccumulator> = HashMap::new();

    for (rel, sec, body) in parsed_sections {
        let key = rel.as_str().to_owned();
        if !accumulators.contains_key(&key) {
            let acc = match &sec.tag {
                SectionTag::NewFile => {
                    match load_utf8_file(&rel, backend).await {
                        Ok(existing) => {
                            return Err(EditError::rejected(
                                Rejection::AlreadyExists,
                                format!(
                                    "File `{}` already exists ({}). Read it and edit using its 4-hex tag instead of `#NEW`.",
                                    rel.as_str(),
                                    format_hashline_header(rel.as_str(), &existing.tag)
                                ),
                            )
                            .into());
                        }
                        Err(PatchExecError::Edit(err)) if err.kind == Rejection::FileNotFound => {}
                        Err(other) => return Err(other),
                    }
                    FileAccumulator {
                        rel: rel.clone(),
                        is_new: true,
                        loaded: None,
                        prior_seen: None,
                        concrete_edits: Vec::new(),
                        has_non_cut_edit: false,
                        file_ops: Vec::new(),
                        block_resolutions: Vec::new(),
                        warnings: Vec::new(),
                    }
                }
                SectionTag::Hash(expected_tag) => {
                    let loaded = load_utf8_file(&rel, backend).await?;
                    if loaded.tag != *expected_tag {
                        return Err(build_tag_mismatch_error(
                            &sec,
                            rel.as_str(),
                            &loaded.lf_text,
                            expected_tag,
                            &loaded.tag,
                            store,
                        )
                        .into());
                    }
                    let prior_seen = store
                        .by_hash(rel.as_str(), &loaded.tag)
                        .and_then(|snap| snap.seen_lines);
                    FileAccumulator {
                        rel: rel.clone(),
                        is_new: false,
                        loaded: Some(loaded),
                        prior_seen,
                        concrete_edits: Vec::new(),
                        has_non_cut_edit: false,
                        file_ops: Vec::new(),
                        block_resolutions: Vec::new(),
                        warnings: Vec::new(),
                    }
                }
            };
            file_order.push(key.clone());
            accumulators.insert(key.clone(), acc);
        }

        let Some(acc) = accumulators.get_mut(&key) else {
            return Err(EditError::apply("internal error: missing staged file accumulator").into());
        };
        if acc.is_new && !body.file_ops.is_empty() {
            return Err(EditError::parse(format!(
                "`[{}#NEW]` cannot be combined with `REM` or `MV`.",
                rel.as_str()
            ))
            .into());
        }
        // Reject operations appearing after an earlier `REM` on the same path.
        if acc.file_ops.iter().any(|op| matches!(op, FileOp::Remove)) {
            return Err(EditError::parse(format!(
                "No operations may follow `REM` for `{}`.",
                rel.as_str()
            ))
            .into());
        }

        let lf_ref: &str = acc
            .loaded
            .as_ref()
            .map_or("", |loaded| loaded.lf_text.as_str());

        if let (Some(loaded), Some(seen)) = (acc.loaded.as_ref(), acc.prior_seen.as_ref()) {
            check_seen_lines_provenance(
                rel.as_str(),
                &loaded.lf_text,
                &loaded.tag,
                &body.edits,
                seen,
                store,
            )?;
        }

        if body
            .edits
            .iter()
            .any(|edit| !matches!(edit, Edit::Cut { .. } | Edit::CutBlock { .. }))
        {
            acc.has_non_cut_edit = true;
        }
        // Resolve `*` structural blocks and clipboard `CUT`/`PUT @reg` in exact authored order!
        let (block_resolved, resolutions) = resolve_block_edits(rel.as_str(), lf_ref, &body.edits)?;
        let (content_lines, _) = split_content_and_trailing_nl(lf_ref);
        let concrete =
            resolve_clipboard_edits(&block_resolved, &content_lines, &mut batch_clipboard)?;

        acc.concrete_edits.extend(concrete);
        acc.file_ops.extend(body.file_ops);
        acc.block_resolutions.extend(resolutions);
    }

    // Phase 1C: Validate combined per-file invariants, move/create destination uniqueness,
    // render final bytes preserving mixed line endings & BOM, and validate ALL output byte
    // sizes BEFORE Phase 2 commits a single byte!
    let mut vacated_sources: HashSet<String> = HashSet::new();
    let mut claimed_destinations: HashSet<String> = HashSet::new();

    for key in &file_order {
        let Some(acc) = accumulators.get(key) else {
            continue;
        };
        if acc.file_ops.iter().any(|op| matches!(op, FileOp::Remove)) && acc.has_non_cut_edit {
            return Err(EditError::parse(format!(
                "Cannot combine `REM` with `PUT` edits for `{}` (only `CUT` before `REM` is permitted).",
                acc.rel.as_str()
            ))
            .into());
        }
        // Validate file_op multiplicity and overlapping concrete deletes across interleaved sections
        // (note: concrete `Edit::Delete` from `CUT` is valid alongside `REM` when `!has_non_cut_edit`).
        validate_section_invariants(
            &acc.concrete_edits,
            if acc.has_non_cut_edit {
                &acc.file_ops
            } else {
                &[]
            },
        )?;
        validate_section_invariants(&[], &acc.file_ops)?;
        for op in &acc.file_ops {
            match op {
                FileOp::Remove => {
                    vacated_sources.insert(acc.rel.as_str().to_owned());
                }
                FileOp::Move { dest } => {
                    let dest_rel = parse_non_root_rel(dest)?;
                    if dest_rel.as_str() != acc.rel.as_str() {
                        vacated_sources.insert(acc.rel.as_str().to_owned());
                    }
                    if !claimed_destinations.insert(dest_rel.as_str().to_owned()) {
                        return Err(EditError::rejected(
                            Rejection::DestinationCollision,
                            format!(
                                "Multiple sections target the same destination path `{}`.",
                                dest_rel.as_str()
                            ),
                        )
                        .into());
                    }
                }
            }
        }
        if acc.is_new && !claimed_destinations.insert(acc.rel.as_str().to_owned()) {
            return Err(EditError::rejected(
                Rejection::DestinationCollision,
                format!(
                    "Destination path `{}` is targeted by multiple sections.",
                    acc.rel.as_str()
                ),
            )
            .into());
        }
    }

    let mut staged: Vec<StagedAction> = Vec::with_capacity(file_order.len());
    for key in file_order {
        let Some(acc) = accumulators.remove(&key) else {
            continue;
        };
        if acc.is_new {
            let detailed = apply_edits_detailed("", &acc.concrete_edits, None)?;
            let mut warnings = acc.warnings;
            warnings.extend(detailed.apply.warnings);

            // Canonicalize BOM on newly created files so creation tag matches subsequent reads (M2)!
            let raw_text = detailed.apply.text;
            let bom = strip_bom(&raw_text);
            let canonical_lf = bom.text.to_owned();
            let new_tag = file_hash(&canonical_lf);
            let diff = unified_diff("/dev/null", acc.rel.as_str(), "", &canonical_lf);
            let final_bytes = raw_text.into_bytes();
            validate_staged_size(acc.rel.as_str(), final_bytes.len())?;

            staged.push(StagedAction::CreateNew {
                path: acc.rel,
                final_bytes,
                canonical_lf,
                new_tag,
                diff,
                changed_spans: detailed.apply.changed_spans,
                warnings,
            });
            continue;
        }

        let Some(loaded) = acc.loaded else {
            return Err(
                EditError::apply("internal error: existing file missing loaded snapshot").into(),
            );
        };
        let detailed = apply_edits_detailed(&loaded.lf_text, &acc.concrete_edits, None)?;
        let mut warnings = acc.warnings;
        warnings.extend(detailed.apply.warnings);

        let file_op = acc.file_ops.first();
        match file_op {
            Some(FileOp::Remove) => {
                staged.push(StagedAction::Remove {
                    path: acc.rel,
                    old_tag: loaded.tag,
                    original_bytes: loaded.raw_bytes,
                    warnings,
                });
            }
            Some(FileOp::Move { dest }) => {
                let dest_rel = parse_non_root_rel(dest)?;
                let same_path = dest_rel.as_str() == acc.rel.as_str();
                let restored = restore_lines_preserving_endings(
                    &detailed.rendered_lines,
                    &detailed.line_origins,
                    detailed.trailing_newline,
                    &loaded.ending_map,
                    loaded.had_bom,
                );
                let final_bytes = restored.into_bytes();
                let content_changed = final_bytes != loaded.raw_bytes;

                if same_path && !content_changed {
                    return Err(
                        record_and_reject_noop(acc.rel.as_str(), patch_payload_key, store).into(),
                    );
                }

                if !same_path && !vacated_sources.contains(dest_rel.as_str()) {
                    match backend.read_file(&dest_rel).await {
                        Ok(_) => {
                            return Err(EditError::rejected(
                                Rejection::DestinationCollision,
                                format!(
                                    "Cannot `MV` `{}` to `{}`: destination file already exists.",
                                    acc.rel.as_str(),
                                    dest_rel.as_str()
                                ),
                            )
                            .into());
                        }
                        Err(BackendError::NotFound(_)) => {}
                        Err(BackendError::Security(sdk)) => {
                            return Err(PatchExecError::Security(sdk));
                        }
                        Err(BackendError::AlreadyExists(msg) | BackendError::Io(msg)) => {
                            return Err(EditError::io(msg).into());
                        }
                    }
                }

                if content_changed {
                    validate_staged_size(dest_rel.as_str(), final_bytes.len())?;
                }

                let new_tag = file_hash(&detailed.apply.text);
                let diff = if content_changed {
                    unified_diff(
                        acc.rel.as_str(),
                        dest_rel.as_str(),
                        &loaded.lf_text,
                        &detailed.apply.text,
                    )
                } else {
                    format!(
                        "rename from {}\nrename to {}\n",
                        acc.rel.as_str(),
                        dest_rel.as_str()
                    )
                };

                staged.push(StagedAction::ModifyAndMove {
                    from_path: acc.rel,
                    to_path: dest_rel,
                    old_tag: loaded.tag,
                    content_changed,
                    original_bytes: loaded.raw_bytes,
                    final_bytes,
                    new_lf: detailed.apply.text,
                    new_tag,
                    diff,
                    changed_spans: detailed.apply.changed_spans,
                    prior_seen: acc.prior_seen,
                    block_resolutions: acc.block_resolutions,
                    warnings,
                });
            }
            None => {
                let restored = restore_lines_preserving_endings(
                    &detailed.rendered_lines,
                    &detailed.line_origins,
                    detailed.trailing_newline,
                    &loaded.ending_map,
                    loaded.had_bom,
                );
                let final_bytes = restored.into_bytes();
                if final_bytes == loaded.raw_bytes {
                    return Err(
                        record_and_reject_noop(acc.rel.as_str(), patch_payload_key, store).into(),
                    );
                }

                validate_staged_size(acc.rel.as_str(), final_bytes.len())?;

                let new_tag = file_hash(&detailed.apply.text);
                let diff = unified_diff(
                    acc.rel.as_str(),
                    acc.rel.as_str(),
                    &loaded.lf_text,
                    &detailed.apply.text,
                );

                staged.push(StagedAction::WriteExisting {
                    path: acc.rel,
                    old_tag: loaded.tag,
                    original_bytes: loaded.raw_bytes,
                    final_bytes,
                    new_lf: detailed.apply.text,
                    new_tag,
                    diff,
                    changed_spans: detailed.apply.changed_spans,
                    prior_seen: acc.prior_seen,
                    block_resolutions: acc.block_resolutions,
                    warnings,
                });
            }
        }
    }

    // Phase 2: Dependency-ordered commit with compensating rollback stack!
    // Ordering:
    //   1. Removals (`REM`) — free vacated destinations first.
    //   2. Moves (`MV`) — scheduled via topological sort, breaking swap cycles (`a <-> b`)
    //      through confined sibling temporary paths.
    //   3. In-place overwrites (`WriteExisting`) and new file creations (`CreateNew`).
    // Every committed step records its exact inverse onto `rollback_stack`. If ANY step fails,
    // `rollback_stack` unwinds in reverse order and reports exact rollback outcome without
    // polluting `EditStore` or `Clipboard`!
    let mut rollback_stack: Vec<RollbackOp> = Vec::new();
    let mut pending_store_updates: Vec<StoreUpdate> = Vec::new();
    let mut indexed_outcomes: Vec<(usize, FileOutcome)> = Vec::with_capacity(staged.len());

    let commit_result: Result<(), PatchExecError> = async {
        // Partition indices while keeping original authored order for the final summary.
        let mut remove_indices = Vec::new();
        let mut move_indices = Vec::new();
        let mut write_or_create_indices = Vec::new();

        for (idx, action) in staged.iter().enumerate() {
            match action {
                StagedAction::Remove { .. } => remove_indices.push(idx),
                StagedAction::ModifyAndMove { .. } => move_indices.push(idx),
                StagedAction::WriteExisting { .. } | StagedAction::CreateNew { .. } => {
                    write_or_create_indices.push(idx);
                }
            }
        }

        // 2.1 Execute removals first (frees paths that later moves/creates may target).
        for idx in remove_indices {
            if let Some(StagedAction::Remove {
                path,
                old_tag,
                original_bytes,
                warnings,
            }) = staged.get(idx)
            {
                backend.remove_file(path).await.map_err(map_backend_error)?;
                rollback_stack.push(RollbackOp::Write(path.clone(), original_bytes.clone()));
                pending_store_updates.push(StoreUpdate::RemovePath(path.as_str().to_owned()));

                indexed_outcomes.push((
                    idx,
                    FileOutcome {
                        path: path.as_str().to_owned(),
                        moved_from: None,
                        removed: true,
                        created: false,
                        old_tag: Some(old_tag.clone()),
                        new_tag: None,
                        diff: format!("deleted {}\n", path.as_str()),
                        updated_hunks: String::new(),
                        block_resolutions: Vec::new(),
                        warnings: warnings.clone(),
                    },
                ));
            }
        }

        // 2.2 Execute moves in dependency order, parking cycle breakers safely!
        let move_steps = plan_move_schedule(&staged, &move_indices)?;
        for step in move_steps {
            match step {
                MoveStep::Park { from, temp } => {
                    backend
                        .rename_file(&from, &temp, false, false)
                        .await
                        .map_err(map_backend_error)?;
                    rollback_stack.push(RollbackOp::Rename(temp, from));
                }
                MoveStep::Execute {
                    staged_idx,
                    current_source,
                } => {
                    if let Some(StagedAction::ModifyAndMove {
                        from_path,
                        to_path,
                        old_tag,
                        content_changed,
                        original_bytes,
                        final_bytes,
                        new_lf,
                        new_tag,
                        diff,
                        changed_spans,
                        prior_seen,
                        block_resolutions,
                        warnings,
                    }) = staged.get(staged_idx)
                    {
                        let same_path = current_source.as_str() == to_path.as_str();
                        if !same_path {
                            backend
                                .rename_file(&current_source, to_path, true, false)
                                .await
                                .map_err(map_backend_error)?;
                            rollback_stack
                                .push(RollbackOp::Rename(to_path.clone(), current_source.clone()));
                        }
                        if *content_changed {
                            backend
                                .write_file(to_path, final_bytes.clone(), false, true)
                                .await
                                .map_err(map_backend_error)?;
                            rollback_stack
                                .push(RollbackOp::Write(to_path.clone(), original_bytes.clone()));
                        }

                        let moved = from_path.as_str() != to_path.as_str();
                        if moved {
                            pending_store_updates
                                .push(StoreUpdate::RemovePath(from_path.as_str().to_owned()));
                        }
                        let (hunks, shown) =
                            format_updated_hunks(to_path.as_str(), new_tag, new_lf, changed_spans);
                        let updated_seen = carry_seen_lines(prior_seen.as_deref(), &shown, new_lf);
                        pending_store_updates.push(StoreUpdate::RecordSnapshot {
                            path: to_path.as_str().to_owned(),
                            lf_text: new_lf.clone(),
                            seen: updated_seen,
                        });

                        indexed_outcomes.push((
                            staged_idx,
                            FileOutcome {
                                path: to_path.as_str().to_owned(),
                                moved_from: moved.then(|| from_path.as_str().to_owned()),
                                removed: false,
                                created: false,
                                old_tag: Some(old_tag.clone()),
                                new_tag: Some(new_tag.clone()),
                                diff: diff.clone(),
                                updated_hunks: hunks,
                                block_resolutions: block_resolutions.clone(),
                                warnings: warnings.clone(),
                            },
                        ));
                    }
                }
            }
        }

        // 2.3 Execute in-place writes and new-file creations.
        for idx in write_or_create_indices {
            match staged.get(idx) {
                Some(StagedAction::WriteExisting {
                    path,
                    old_tag,
                    original_bytes,
                    final_bytes,
                    new_lf,
                    new_tag,
                    diff,
                    changed_spans,
                    prior_seen,
                    block_resolutions,
                    warnings,
                }) => {
                    backend
                        .write_file(path, final_bytes.clone(), false, true)
                        .await
                        .map_err(map_backend_error)?;
                    rollback_stack.push(RollbackOp::Write(path.clone(), original_bytes.clone()));

                    let (hunks, shown) =
                        format_updated_hunks(path.as_str(), new_tag, new_lf, changed_spans);
                    let updated_seen = carry_seen_lines(prior_seen.as_deref(), &shown, new_lf);
                    pending_store_updates.push(StoreUpdate::RecordSnapshot {
                        path: path.as_str().to_owned(),
                        lf_text: new_lf.clone(),
                        seen: updated_seen,
                    });

                    indexed_outcomes.push((
                        idx,
                        FileOutcome {
                            path: path.as_str().to_owned(),
                            moved_from: None,
                            removed: false,
                            created: false,
                            old_tag: Some(old_tag.clone()),
                            new_tag: Some(new_tag.clone()),
                            diff: diff.clone(),
                            updated_hunks: hunks,
                            block_resolutions: block_resolutions.clone(),
                            warnings: warnings.clone(),
                        },
                    ));
                }
                Some(StagedAction::CreateNew {
                    path,
                    final_bytes,
                    canonical_lf,
                    new_tag,
                    diff,
                    changed_spans,
                    warnings,
                }) => {
                    backend
                        .write_file(path, final_bytes.clone(), true, false)
                        .await
                        .map_err(map_backend_error)?;
                    rollback_stack.push(RollbackOp::Remove(path.clone()));

                    let (hunks, shown) =
                        format_updated_hunks(path.as_str(), new_tag, canonical_lf, changed_spans);
                    let line_count = usize_to_u32(split_addressable_file_lines(canonical_lf).len());
                    let mut seen: BTreeSet<u32> = (1..=line_count).collect();
                    seen.extend(shown);
                    pending_store_updates.push(StoreUpdate::RecordSnapshot {
                        path: path.as_str().to_owned(),
                        lf_text: canonical_lf.clone(),
                        seen: Some(seen),
                    });

                    indexed_outcomes.push((
                        idx,
                        FileOutcome {
                            path: path.as_str().to_owned(),
                            moved_from: None,
                            removed: false,
                            created: true,
                            old_tag: None,
                            new_tag: Some(new_tag.clone()),
                            diff: diff.clone(),
                            updated_hunks: hunks,
                            block_resolutions: Vec::new(),
                            warnings: warnings.clone(),
                        },
                    ));
                }
                _ => {}
            }
        }

        Ok(())
    }
    .await;

    if let Err(commit_err) = commit_result {
        let rollback_errors = unwind_rollback_stack(backend, rollback_stack).await;
        if rollback_errors.is_empty() {
            return Err(commit_err);
        }
        let detail = format!(
            " (rollback encountered {} error(s); workspace state may require inspection: {})",
            rollback_errors.len(),
            rollback_errors.join("; ")
        );
        return Err(match commit_err {
            PatchExecError::Security(sdk) => PatchExecError::Security(sdk),
            PatchExecError::Edit(mut edit) => {
                edit.message.push_str(&detail);
                PatchExecError::Edit(edit)
            }
        });
    }

    // Phase 3: ALL disk mutations succeeded -> publish snapshots, clear no-ops, and commit
    // named clipboard registers together!
    for update in pending_store_updates {
        match update {
            StoreUpdate::RecordSnapshot {
                path: snapshot_path,
                lf_text,
                seen,
            } => {
                store.record_snapshot(&snapshot_path, &lf_text, seen);
                store.clear_noop(&snapshot_path);
            }
            StoreUpdate::RemovePath(removed_path) => {
                store.remove_path(&removed_path);
            }
        }
    }
    store.commit_clipboard(&batch_clipboard);

    indexed_outcomes.sort_by_key(|(idx, _)| *idx);
    let outcomes: Vec<FileOutcome> = indexed_outcomes
        .into_iter()
        .map(|(_, outcome)| outcome)
        .collect();
    let rendered_summary = render_patch_summary(&outcomes);

    Ok(PatchOutcome {
        files: outcomes,
        rendered_summary,
    })
}
