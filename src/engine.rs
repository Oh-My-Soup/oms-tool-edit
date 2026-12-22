//! Multi-file staged hashline patch engine with authored-order clipboard resolution,
//! dependency-ordered moves & swap-cycle handling, pre-commit size validation,
//! compensating rollback on commit failure, and deferred store/clipboard publication.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use oms_contracts::{
    CapabilityEpoch, LeaseEpoch, PolicyEpoch, RelativeResourcePath, ResourceHandleId,
};
use oms_sdk::{
    HostCapProxy, HostFsReadRequest, HostFsRemoveRequest, HostFsRenameRequest, HostFsWriteRequest,
    SdkError,
};

use crate::{
    apply::{apply_edits_detailed, split_content_and_trailing_nl},
    block::resolve_block_edits,
    clipboard::resolve_clipboard_edits,
    diff::{format_updated_hunks, unified_diff},
    error::{EditError, Rejection},
    hash::{file_hash, format_hashline_header, payload_hash, split_addressable_file_lines},
    input::{PatchSection, SectionTag, parse_patch},
    parser::validate_section_invariants,
    store::{EditStore, NOOP_HARD_LIMIT},
    text::{LineEndingMap, normalize_to_lf_with_map, restore_lines_preserving_endings, strip_bom},
    types::{BlockResolution, Cursor, Edit, FileOp, PasteTarget},
};

/// Maximum single file size read or written by the hashline edit engine (4 MiB).
pub const MAX_EDIT_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Per-chunk read size used when streaming files from `HostCapProxy::fs_read`.
const READ_CHUNK_BYTES: u32 = 512 * 1024;

/// Maximum unseen lines revealed in a single unseen-line rejection response.
const SEEN_LINE_REVEAL_CAP: usize = 40;

static SWAP_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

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

/// Backend error distinguishing hard host security/fencing errors from semantic edit failures.
#[derive(Debug)]
pub enum BackendError {
    NotFound(String),
    AlreadyExists(String),
    Security(SdkError),
    Io(String),
}

/// Abstract async filesystem backend allowing `apply_patch_transactional` to run strictly
/// over `oms_sdk::HostCapProxy` in production and in-memory mocks in unit tests.
#[async_trait]
pub trait FileBackend: Send + Sync {
    async fn read_file(&self, path: &RelativeResourcePath) -> Result<Vec<u8>, BackendError>;
    async fn write_file(
        &self,
        path: &RelativeResourcePath,
        content: Vec<u8>,
        create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError>;
    async fn remove_file(&self, path: &RelativeResourcePath) -> Result<(), BackendError>;
    async fn rename_file(
        &self,
        from: &RelativeResourcePath,
        to: &RelativeResourcePath,
        create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError>;
}

/// Production [`FileBackend`] routing 100% of reads, writes, renames, and deletes through
/// [`HostCapProxy`] with live fencing epochs (`lease_epoch`, `policy_epoch`, `capability_epoch`).
pub struct BrokerFileBackend {
    host_caps: Arc<dyn HostCapProxy>,
    root_handle: ResourceHandleId,
    lease_epoch: LeaseEpoch,
    policy_epoch: PolicyEpoch,
    capability_epoch: CapabilityEpoch,
    max_file_bytes: usize,
}

impl BrokerFileBackend {
    #[must_use]
    pub fn new(
        host_caps: Arc<dyn HostCapProxy>,
        root_handle: ResourceHandleId,
        lease_epoch: LeaseEpoch,
        policy_epoch: PolicyEpoch,
        capability_epoch: CapabilityEpoch,
    ) -> Self {
        Self {
            host_caps,
            root_handle,
            lease_epoch,
            policy_epoch,
            capability_epoch,
            max_file_bytes: MAX_EDIT_FILE_BYTES,
        }
    }

    fn map_sdk_err(err: SdkError) -> BackendError {
        match err {
            SdkError::NotFound(msg) => BackendError::NotFound(msg),
            SdkError::CapabilityDenied(_)
            | SdkError::StaleEpoch(_)
            | SdkError::Cancelled(_)
            | SdkError::TimedOut(_) => BackendError::Security(err),
            SdkError::InvalidArgument(msg) if msg.contains("already exists") => {
                BackendError::AlreadyExists(msg)
            }
            other => BackendError::Io(other.to_string()),
        }
    }
}

#[async_trait]
impl FileBackend for BrokerFileBackend {
    async fn read_file(&self, path: &RelativeResourcePath) -> Result<Vec<u8>, BackendError> {
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            let remaining = self.max_file_bytes.saturating_sub(out.len());
            let chunk_cap =
                u32::try_from(remaining.saturating_add(1).min(READ_CHUNK_BYTES as usize))
                    .unwrap_or(READ_CHUNK_BYTES);
            let resp = self
                .host_caps
                .fs_read(HostFsReadRequest {
                    root_handle: self.root_handle.clone(),
                    relative_path: path.clone(),
                    offset,
                    max_bytes: chunk_cap,
                    lease_epoch: self.lease_epoch,
                    policy_epoch: self.policy_epoch,
                    capability_epoch: self.capability_epoch,
                })
                .await
                .map_err(Self::map_sdk_err)?;

            if resp.total_size > self.max_file_bytes as u64 {
                return Err(BackendError::Io(format!(
                    "File `{}` ({} bytes) exceeds maximum editable size ({} bytes).",
                    path.as_str(),
                    resp.total_size,
                    self.max_file_bytes
                )));
            }

            let n = resp.content.len();
            if out.len().saturating_add(n) > self.max_file_bytes {
                return Err(BackendError::Io(format!(
                    "File `{}` exceeds maximum editable size ({} bytes).",
                    path.as_str(),
                    self.max_file_bytes
                )));
            }
            out.extend_from_slice(&resp.content);
            offset = offset.saturating_add(n as u64);

            if resp.eof || n == 0 {
                break;
            }
        }
        Ok(out)
    }

    async fn write_file(
        &self,
        path: &RelativeResourcePath,
        content: Vec<u8>,
        create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        self.host_caps
            .fs_write(HostFsWriteRequest {
                root_handle: self.root_handle.clone(),
                relative_path: path.clone(),
                content,
                create_parents,
                overwrite,
                lease_epoch: self.lease_epoch,
                policy_epoch: self.policy_epoch,
                capability_epoch: self.capability_epoch,
            })
            .await
            .map(|_| ())
            .map_err(Self::map_sdk_err)
    }

    async fn remove_file(&self, path: &RelativeResourcePath) -> Result<(), BackendError> {
        self.host_caps
            .fs_remove(HostFsRemoveRequest {
                root_handle: self.root_handle.clone(),
                relative_path: path.clone(),
                lease_epoch: self.lease_epoch,
                policy_epoch: self.policy_epoch,
                capability_epoch: self.capability_epoch,
            })
            .await
            .map_err(Self::map_sdk_err)
    }

    async fn rename_file(
        &self,
        from: &RelativeResourcePath,
        to: &RelativeResourcePath,
        create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        self.host_caps
            .fs_rename(HostFsRenameRequest {
                root_handle: self.root_handle.clone(),
                from_path: from.clone(),
                to_path: to.clone(),
                create_parents,
                overwrite,
                lease_epoch: self.lease_epoch,
                policy_epoch: self.policy_epoch,
                capability_epoch: self.capability_epoch,
            })
            .await
            .map_err(Self::map_sdk_err)
    }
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

struct LoadedFile {
    raw_bytes: Vec<u8>,
    lf_text: String,
    ending_map: LineEndingMap,
    had_bom: bool,
    tag: String,
}

struct FileAccumulator {
    rel: RelativeResourcePath,
    is_new: bool,
    loaded: Option<LoadedFile>,
    prior_seen: Option<Arc<BTreeSet<u32>>>,
    /// Concrete `Insert` / `Delete` edits accumulated in authored document order.
    concrete_edits: Vec<Edit>,
    /// True if any authored edit in any section for this path was NOT a `CUT` / `CUT N*`.
    has_non_cut_edit: bool,
    file_ops: Vec<FileOp>,
    block_resolutions: Vec<BlockResolution>,
    warnings: Vec<String>,
}

enum StagedAction {
    CreateNew {
        path: RelativeResourcePath,
        final_bytes: Vec<u8>,
        canonical_lf: String,
        new_tag: String,
        diff: String,
        changed_spans: Vec<(u32, u32)>,
        warnings: Vec<String>,
    },
    WriteExisting {
        path: RelativeResourcePath,
        old_tag: String,
        original_bytes: Vec<u8>,
        final_bytes: Vec<u8>,
        new_lf: String,
        new_tag: String,
        diff: String,
        changed_spans: Vec<(u32, u32)>,
        prior_seen: Option<Arc<BTreeSet<u32>>>,
        block_resolutions: Vec<BlockResolution>,
        warnings: Vec<String>,
    },
    Remove {
        path: RelativeResourcePath,
        old_tag: String,
        original_bytes: Vec<u8>,
        warnings: Vec<String>,
    },
    ModifyAndMove {
        from_path: RelativeResourcePath,
        to_path: RelativeResourcePath,
        old_tag: String,
        content_changed: bool,
        original_bytes: Vec<u8>,
        final_bytes: Vec<u8>,
        new_lf: String,
        new_tag: String,
        diff: String,
        changed_spans: Vec<(u32, u32)>,
        prior_seen: Option<Arc<BTreeSet<u32>>>,
        block_resolutions: Vec<BlockResolution>,
        warnings: Vec<String>,
    },
}

/// Compensating rollback instruction recorded after each committed Phase 2 I/O step.
enum RollbackOp {
    Remove(RelativeResourcePath),
    Write(RelativeResourcePath, Vec<u8>),
    Rename(RelativeResourcePath, RelativeResourcePath),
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

async fn unwind_rollback_stack(
    backend: &dyn FileBackend,
    mut stack: Vec<RollbackOp>,
) -> Vec<String> {
    let mut errors = Vec::new();
    while let Some(op) = stack.pop() {
        let res = match op {
            RollbackOp::Remove(ref target_path) => {
                backend.remove_file(target_path).await.map_err(|err| {
                    format!("rollback remove `{}` failed: {err:?}", target_path.as_str())
                })
            }
            RollbackOp::Write(ref target_path, bytes) => backend
                .write_file(target_path, bytes, true, true)
                .await
                .map_err(|err| {
                    format!(
                        "rollback restore `{}` failed: {err:?}",
                        target_path.as_str()
                    )
                }),
            RollbackOp::Rename(ref from, ref to) => backend
                .rename_file(from, to, true, false)
                .await
                .map_err(|err| {
                    format!(
                        "rollback rename `{}` -> `{}` failed: {err:?}",
                        from.as_str(),
                        to.as_str()
                    )
                }),
        };
        if let Err(msg) = res {
            errors.push(msg);
        }
    }
    errors
}

enum MoveStep {
    Park {
        from: RelativeResourcePath,
        temp: RelativeResourcePath,
    },
    Execute {
        staged_idx: usize,
        current_source: RelativeResourcePath,
    },
}

/// Schedule `MV` actions in topological dependency order (so `b -> c` runs before `a -> b`),
/// breaking cycles (e.g. `a <-> b`) cleanly by parking one node at a unique sibling temp path.
fn plan_move_schedule(
    staged: &[StagedAction],
    move_indices: &[usize],
) -> Result<Vec<MoveStep>, PatchExecError> {
    let mut remaining: Vec<(usize, RelativeResourcePath, RelativeResourcePath)> = Vec::new();
    let mut steps = Vec::new();

    for &idx in move_indices {
        if let Some(StagedAction::ModifyAndMove {
            from_path, to_path, ..
        }) = staged.get(idx)
        {
            if from_path.as_str() == to_path.as_str() {
                steps.push(MoveStep::Execute {
                    staged_idx: idx,
                    current_source: from_path.clone(),
                });
            } else {
                remaining.push((idx, from_path.clone(), to_path.clone()));
            }
        }
    }

    while !remaining.is_empty() {
        let active_sources: HashSet<String> = remaining
            .iter()
            .map(|(_, cur_src, _)| cur_src.as_str().to_owned())
            .collect();

        // Any move whose destination is NOT currently occupied by another pending move's source
        // can execute immediately!
        if let Some(ready_pos) = remaining
            .iter()
            .position(|(_, _, dst)| !active_sources.contains(dst.as_str()))
        {
            let (staged_idx, current_source, _) = remaining.remove(ready_pos);
            steps.push(MoveStep::Execute {
                staged_idx,
                current_source,
            });
            continue;
        }

        // Every remaining move's destination is occupied by another remaining move -> cycle!
        // Break the cycle cleanly by parking the first remaining move's source at a sibling temp path.
        let Some((_, src_to_park, _)) = remaining.first_mut() else {
            break;
        };
        let orig_src = src_to_park.clone();
        let temp_path = allocate_swap_temp_path(&orig_src)?;
        steps.push(MoveStep::Park {
            from: orig_src,
            temp: temp_path.clone(),
        });
        *src_to_park = temp_path;
    }

    Ok(steps)
}

fn allocate_swap_temp_path(src: &RelativeResourcePath) -> Result<RelativeResourcePath, EditError> {
    let pid = std::process::id();
    let seq = SWAP_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    // Must NOT start with `.oms-` (reserved host metadata prefix in `oms-platform-fs-safe`).
    let raw = match src.as_str().rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/.hashline-swap-{pid}-{seq}.tmp"),
        None => format!(".hashline-swap-{pid}-{seq}.tmp"),
    };
    RelativeResourcePath::parse(&raw).map_err(|err| {
        EditError::apply(format!(
            "failed allocating swap staging path `{raw}`: {err}"
        ))
    })
}

fn validate_staged_size(path: &str, bytes: usize) -> Result<(), EditError> {
    if bytes > MAX_EDIT_FILE_BYTES {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Staged output for `{path}` ({bytes} bytes) exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes)."
            ),
        ));
    }
    Ok(())
}

fn parse_non_root_rel(raw: &str) -> Result<RelativeResourcePath, EditError> {
    let rel = RelativeResourcePath::parse(raw).map_err(|err| {
        EditError::rejected(
            Rejection::InvalidInput,
            format!("Invalid relative file path `{raw}`: {err}"),
        )
    })?;
    if rel.is_root() {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            "File path must not be empty.",
        ));
    }
    Ok(rel)
}

async fn load_utf8_file(
    rel: &RelativeResourcePath,
    backend: &dyn FileBackend,
) -> Result<LoadedFile, PatchExecError> {
    let raw_bytes = backend.read_file(rel).await.map_err(|err| match err {
        BackendError::NotFound(_) => PatchExecError::Edit(EditError::rejected(
            Rejection::FileNotFound,
            format!(
                "File not found: `{}`. To create a new file, use `[{}#NEW]` with `PUT <1:`.",
                rel.as_str(),
                rel.as_str()
            ),
        )),
        other => map_backend_error(other),
    })?;

    let raw_str = String::from_utf8(raw_bytes.clone()).map_err(|_| {
        EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "File `{}` is not valid UTF-8 (binary files cannot be edited with hashline).",
                rel.as_str()
            ),
        )
    })?;

    let stripped = strip_bom(&raw_str);
    let (lf_text, ending_map) = normalize_to_lf_with_map(stripped.text);
    let tag = file_hash(&lf_text);

    Ok(LoadedFile {
        raw_bytes,
        lf_text,
        ending_map,
        had_bom: stripped.had_bom,
        tag,
    })
}

async fn handle_header_only(
    rel: &RelativeResourcePath,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> PatchExecError {
    match load_utf8_file(rel, backend).await {
        Ok(loaded) => {
            store.record_snapshot(rel.as_str(), &loaded.lf_text, None);
            PatchExecError::Edit(EditError::rejected(
                Rejection::HeaderOnly,
                format!(
                    "Section `{}` contains no edit operations. Current snapshot tag is {}.",
                    rel.as_str(),
                    format_hashline_header(rel.as_str(), &loaded.tag)
                ),
            ))
        }
        Err(err) => err,
    }
}

fn map_backend_error(err: BackendError) -> PatchExecError {
    match err {
        BackendError::Security(sdk) => PatchExecError::Security(sdk),
        BackendError::NotFound(msg) => {
            PatchExecError::Edit(EditError::rejected(Rejection::FileNotFound, msg))
        }
        BackendError::AlreadyExists(msg) => {
            PatchExecError::Edit(EditError::rejected(Rejection::AlreadyExists, msg))
        }
        BackendError::Io(msg) => PatchExecError::Edit(EditError::io(msg)),
    }
}

fn record_and_reject_noop(path: &str, payload_key: u64, store: &EditStore) -> EditError {
    let count = store.record_noop(path, payload_key);
    if count >= NOOP_HARD_LIMIT {
        EditError::rejected(
            Rejection::NoChangeLoop,
            format!(
                "STOP. Edits to `{path}` have been a byte-identical no-op {count} times in a row. Cease re-issuing this payload: either the intended change is already on disk, or re-read `{path}` to verify the anchor and author a different edit."
            ),
        )
    } else {
        EditError::rejected(
            Rejection::NoChange,
            format!(
                "Edits to `{path}` parsed and applied cleanly, but produced no change: payload rows are byte-identical to the targeted lines. Re-read `{path}` before issuing another edit."
            ),
        )
    }
}

fn check_seen_lines_provenance(
    path: &str,
    lf_text: &str,
    actual_tag: &str,
    edits: &[Edit],
    seen: &BTreeSet<u32>,
    store: &EditStore,
) -> Result<(), EditError> {
    let lines = split_addressable_file_lines(lf_text);
    let total = usize_to_u32(lines.len());
    let mut targeted = BTreeSet::new();

    for edit in edits {
        match edit {
            Edit::Delete { anchor, .. }
            | Edit::Block { anchor, .. }
            | Edit::CutBlock { anchor, .. }
            | Edit::Insert {
                cursor: Cursor::BeforeAnchor(anchor) | Cursor::AfterAnchor(anchor),
                ..
            }
            | Edit::Paste {
                at:
                    PasteTarget::Gap {
                        cursor: Cursor::BeforeAnchor(anchor) | Cursor::AfterAnchor(anchor),
                    },
                ..
            } if anchor.line >= 1 && anchor.line <= total => {
                targeted.insert(anchor.line);
            }
            Edit::Cut { start, end, .. }
            | Edit::Paste {
                at: PasteTarget::Span { start, end },
                ..
            } => {
                for line_no in start.line.max(1)..=end.line.min(total) {
                    targeted.insert(line_no);
                }
            }
            _ => {}
        }
    }

    let unseen: Vec<u32> = targeted
        .into_iter()
        .filter(|line_no| !seen.contains(line_no))
        .collect();

    if unseen.is_empty() {
        return Ok(());
    }

    let mut reveal_set = BTreeSet::new();
    for &line_no in unseen.iter().take(SEEN_LINE_REVEAL_CAP) {
        let lo = line_no.saturating_sub(1).max(1);
        let hi = line_no.saturating_add(1).min(total);
        for ctx_l in lo..=hi {
            reveal_set.insert(ctx_l);
        }
    }
    store.record_snapshot(path, lf_text, Some(reveal_set.clone()));

    let mut msg = format!(
        "Rejected edit to `{path}`: targeted line(s) {:?} were not displayed in prior reads. Inspect the revealed lines below and re-issue your edit with {}:\n{}",
        unseen.iter().take(12).collect::<Vec<_>>(),
        format_hashline_header(path, actual_tag),
        format_hashline_header(path, actual_tag),
    );
    let mut prev: Option<u32> = None;
    for &line_no in &reveal_set {
        if let Some(prev_no) = prev {
            if line_no > prev_no + 1 {
                msg.push_str("\n…");
            }
        }
        let text = lines.get((line_no - 1) as usize).copied().unwrap_or("");
        push_fmt(&mut msg, format_args!("\n{line_no}:{text}"));
        prev = Some(line_no);
    }

    Err(EditError::rejected(Rejection::UnseenLines, msg))
}

fn build_tag_mismatch_error(
    section: &PatchSection,
    path: &str,
    current_lf: &str,
    expected_tag: &str,
    actual_tag: &str,
    store: &EditStore,
) -> EditError {
    let current_lines = split_addressable_file_lines(current_lf);
    let total = usize_to_u32(current_lines.len());
    let authored_anchors = section.collect_anchor_lines();

    let previous = store.by_hash(path, expected_tag);
    let other_paths: Vec<String> = store
        .paths_with_hash(expected_tag)
        .into_iter()
        .filter(|other| other != path)
        .collect();
    let recognized_stale =
        previous.is_some() || (other_paths.is_empty() && store.issued_hash(path, expected_tag));

    let mut msg = String::new();
    if !other_paths.is_empty() && previous.is_none() {
        push_fmt(
            &mut msg,
            format_args!(
                "Hashline tag mismatch for `{path}`: expected `#{expected_tag}`, actual `#{actual_tag}`. Note: tag `#{expected_tag}` was issued for `{}` — check whether you pasted a tag from another file.\n",
                other_paths.join("`, `")
            ),
        );
    } else if recognized_stale {
        push_fmt(
            &mut msg,
            format_args!(
                "Stale hashline tag for `{path}`: `#{expected_tag}` is outdated; current tag is `#{actual_tag}`.\n"
            ),
        );
    } else {
        push_fmt(
            &mut msg,
            format_args!(
                "Unknown hashline tag for `{path}`: expected `#{expected_tag}`, actual `#{actual_tag}`. Re-read `{path}` or use the updated lines below.\n"
            ),
        );
    }

    let mut context_anchors: Vec<u32> = Vec::new();
    if let Some(prev_snap) = &previous {
        let old_lines = split_addressable_file_lines(&prev_snap.text);
        for &old_no in &authored_anchors {
            if let Some(&old_line) = old_lines.get(old_no.saturating_sub(1) as usize) {
                if let Some(new_no) = find_nearest_line(&current_lines, old_line, old_no) {
                    if new_no != old_no {
                        push_fmt(
                            &mut msg,
                            format_args!("  anchor line {old_no} moved -> line {new_no}\n"),
                        );
                    }
                    context_anchors.push(new_no);
                } else {
                    push_fmt(
                        &mut msg,
                        format_args!(
                            "  anchor line {old_no} was modified or removed in the current file\n"
                        ),
                    );
                    if old_no <= total {
                        context_anchors.push(old_no);
                    }
                }
            }
        }
    } else {
        for &anchor_no in &authored_anchors {
            if anchor_no >= 1 && anchor_no <= total {
                context_anchors.push(anchor_no);
            }
        }
    }

    if context_anchors.is_empty() && total > 0 {
        context_anchors.push(1);
    }
    context_anchors.sort_unstable();
    context_anchors.dedup();

    let mut display_lines = BTreeSet::new();
    for &anchor_no in &context_anchors {
        let lo = anchor_no.saturating_sub(2).max(1);
        let hi = anchor_no.saturating_add(2).min(total);
        for line_no in lo..=hi {
            display_lines.insert(line_no);
        }
    }
    store.record_snapshot(path, current_lf, Some(display_lines.clone()));

    msg.push_str(&format_hashline_header(path, actual_tag));
    let mut prev: Option<u32> = None;
    for &line_no in &display_lines {
        if let Some(prev_no) = prev {
            if line_no > prev_no + 1 {
                msg.push_str("\n…");
            }
        }
        let marker = if context_anchors.contains(&line_no) {
            "*"
        } else {
            " "
        };
        let text = current_lines
            .get((line_no - 1) as usize)
            .copied()
            .unwrap_or("");
        push_fmt(&mut msg, format_args!("\n{marker}{line_no}:{text}"));
        prev = Some(line_no);
    }

    EditError::rejected(Rejection::TagMismatch, msg)
}

fn find_nearest_line(current_lines: &[&str], needle: &str, old_line_1based: u32) -> Option<u32> {
    let old_idx = old_line_1based.saturating_sub(1) as usize;
    let mut best: Option<(usize, u32)> = None;
    for (idx, &line) in current_lines.iter().enumerate() {
        if line == needle {
            let dist = idx.abs_diff(old_idx);
            if best.is_none_or(|(best_dist, _)| dist < best_dist) {
                best = Some((dist, usize_to_u32(idx + 1)));
            }
        }
    }
    best.map(|(_, line_no)| line_no)
}

fn carry_seen_lines(
    prior_seen: Option<&BTreeSet<u32>>,
    newly_shown: &BTreeSet<u32>,
    new_lf: &str,
) -> Option<BTreeSet<u32>> {
    let total = usize_to_u32(split_addressable_file_lines(new_lf).len());
    prior_seen.map(|prev| {
        let mut merged: BTreeSet<u32> = prev
            .iter()
            .copied()
            .filter(|&line_no| line_no <= total)
            .collect();
        merged.extend(newly_shown.iter().copied());
        merged
    })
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
