//! What a patch does to each file, worked out in memory before anything is written.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use oms_contracts::RelativeResourcePath;
use oms_sdk::hashline::{ParsedSectionOps, is_not_cut, validate_file_ops};

use super::{
    BackendError, FileBackend, MAX_EDIT_FILE_BYTES, PatchExecError,
    backend::map_backend_error,
    move_order::{is_in_the_way, is_strict_ancestor},
    provenance::{build_tag_mismatch_error, carry_seen_lines, check_seen_lines_provenance},
};
use crate::{
    apply::{AppliedEdits, apply_line_edits},
    block::resolve_block_edits,
    budget::{ByteBudget, MAX_STAGED_BYTES},
    clipboard::resolve_clipboard_edits,
    error::{EditError, Rejection},
    hash::{file_hash, format_hashline_header},
    input::{PatchSection, SectionTag, parse_patch},
    store::{Clipboard, EditStore, NOOP_HARD_LIMIT},
    text::{
        LineEndingMap, canonical_text, normalize_to_lf_with_map, restore_lines_preserving_endings,
        split_lines, strip_bom, strip_leading_dot_slashes,
    },
    types::{BlockResolution, Edit, FileOp, PasteTarget, saturating_u32},
};

/// A checked patch that only has to be written.
pub(super) struct StagedPatch {
    /// In the order of the patch.
    pub(super) files: Vec<StagedFile>,
    /// The registers after the patch.
    pub(super) clipboard: Clipboard,
}

pub(super) struct StagedFile {
    /// Where the file is now, or where a new one will be.
    pub(super) path: RelativeResourcePath,
    /// The file as it was read, `None` for a new one.
    pub(super) original: Option<OriginalFile>,
    /// What to write, `None` to remove the file.
    pub(super) target: Option<StagedTarget>,
    pub(super) block_resolutions: Vec<BlockResolution>,
}

pub(super) struct OriginalFile {
    pub(super) bytes: Vec<u8>,
    pub(super) lf_text: String,
    pub(super) tag: String,
}

pub(super) struct StagedTarget {
    /// Differs from the path of the file for a move.
    pub(super) path: RelativeResourcePath,
    pub(super) bytes: Vec<u8>,
    /// `bytes` as the next read will see them.
    pub(super) lf_text: String,
    pub(super) tag: String,
    pub(super) changed_spans: Vec<(u32, u32)>,
    /// Lines of the new text that the author of the patch has seen, `None` if nobody recorded it.
    pub(super) seen: Option<BTreeSet<u32>>,
}

impl StagedFile {
    pub(super) fn is_move(&self) -> bool {
        self.target
            .as_ref()
            .is_some_and(|target| target.path != self.path)
    }

    /// Whether the bytes of the file change, apart from where it is.
    pub(super) fn content_changes(&self) -> bool {
        match (&self.original, &self.target) {
            (Some(original), Some(target)) => original.bytes != target.bytes,
            _ => true,
        }
    }
}

/// Check a patch against the files it names and work out what each of them becomes.
pub(super) async fn stage_patch(
    raw_patch: &str,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<StagedPatch, PatchExecError> {
    let empty_seen = HashMap::new();
    stage_patch_with_options(raw_patch, backend, store, true, &empty_seen).await
}

/// Check a patch against the files it names, controlling whether session `store` may be
/// mutated on rejection/no-op paths (`false` for dry-run previews) and optionally carrying
/// rebased seen-line provenance from deterministic auto-repair.
pub(super) async fn stage_patch_with_options(
    raw_patch: &str,
    backend: &dyn FileBackend,
    store: &EditStore,
    mutate_store: bool,
    repaired_seen: &HashMap<String, BTreeSet<u32>>,
) -> Result<StagedPatch, PatchExecError> {
    let mut sections = Vec::new();
    for section in parse_patch(raw_patch)?.sections {
        let path = parse_file_path(&section.path)?;
        if section.is_header_only() {
            return Err(handle_header_only(&path, backend, store, mutate_store).await);
        }
        let ops = section.parse_body()?;
        sections.push((path, section, ops));
    }

    // Sections that carry `REM` or `MV` may vacate a regular file so a `#NEW` file can be created
    // beneath that path; defer disk existence probes for those `#NEW` paths until `vacated` is
    // finalized so real filesystems do not fail staging with `ENOTDIR`.
    let maybe_vacated: Vec<RelativeResourcePath> = sections
        .iter()
        .filter(|(_, _, ops)| !ops.file_ops.is_empty())
        .map(|(path, _, _)| path.clone())
        .collect();

    // Registers go from section to section in the order of the patch, also between sections of
    // different files, so everything that reads or fills them happens in this loop.
    let mut clipboard = store.start_clipboard_batch();
    let mut budget = ByteBudget::new(MAX_STAGED_BYTES);
    let mut files: Vec<FileEdits> = Vec::new();
    let mut index_by_path: HashMap<String, usize> = HashMap::new();
    for (path, section, ops) in sections {
        let index = if let Some(&index) = index_by_path.get(path.as_str()) {
            index
        } else {
            let defer_new_check = section.tag == SectionTag::NewFile
                && maybe_vacated
                    .iter()
                    .any(|candidate| is_strict_ancestor(candidate, &path));
            let file = FileEdits::open(
                path,
                &section,
                defer_new_check,
                &mut budget,
                backend,
                store,
                mutate_store,
                repaired_seen,
            )
            .await?;
            index_by_path.insert(file.path.as_str().to_owned(), files.len());
            files.push(file);
            files.len().saturating_sub(1)
        };
        let Some(file) = files.get_mut(index) else {
            return Err(EditError::apply("internal error: missing staged file").into());
        };
        if file.expected_tag != section.tag {
            return Err(EditError::parse(format!(
                "Line {}: conflicting tags for repeated section `{}`.",
                section.header_line, section.path
            ))
            .into());
        }
        file.add_section(ops, &mut clipboard, &mut budget, store, mutate_store)?;
    }
    clipboard.check_limits()?;

    let plan = check_destinations(&files)?;
    if !backend.supports_remove_empty_dir() {
        if let Some((source, target)) = &plan.file_to_dir {
            return Err(EditError::apply(format!(
                "Cannot replace regular file `{}` with directory for `{}` in a single patch because this backend does not support removing empty directories during rollback. Split this into two patches: first remove or move `{}`, then create or move files beneath `{}/`.",
                source.as_str(),
                target.as_str(),
                source.as_str(),
                source.as_str(),
            ))
            .into());
        }
    }

    let mut staged = Vec::with_capacity(files.len());
    for file in files {
        if file.deferred_new_file_check
            && !plan
                .vacated
                .iter()
                .any(|vacated_path| is_strict_ancestor(vacated_path, &file.path))
        {
            refuse_existing_new_file(&file.path, backend, store, mutate_store).await?;
        }
        let file = file.render()?;
        if let Some(target) = &file.target {
            if !file.is_move() && !file.content_changes() {
                let err = if mutate_store {
                    record_and_reject_noop(file.path.as_str(), raw_patch, store)
                } else {
                    EditError::rejected(
                        Rejection::NoChange,
                        format!(
                            "Edits to `{}` parsed and applied cleanly, but produced no change: payload rows are byte-identical to the targeted lines. Re-read `{}` before issuing another edit.",
                            file.path.as_str(),
                            file.path.as_str()
                        ),
                    )
                };
                return Err(err.into());
            }
            if file.is_move()
                && !plan
                    .vacated
                    .iter()
                    .any(|vacated_path| is_in_the_way(vacated_path, &target.path))
            {
                refuse_existing_destination(&file.path, &target.path, backend).await?;
            }
        }
        staged.push(file);
    }

    Ok(StagedPatch {
        files: staged,
        clipboard,
    })
}

/// The edits of all sections of one file. Every line number is that of the file as it was read.
struct FileEdits {
    path: RelativeResourcePath,
    expected_tag: SectionTag,
    /// `None` for a new file.
    loaded: Option<LoadedFile>,
    deferred_new_file_check: bool,
    prior_seen: Option<Arc<BTreeSet<u32>>>,
    line_edits: Vec<Edit>,
    claimed: ClaimedLines,
    has_put_edits: bool,
    file_ops: Vec<FileOp>,
    block_resolutions: Vec<BlockResolution>,
}

impl FileEdits {
    /// Load the file that the first section of a path names, and check its tag.
    #[expect(
        clippy::too_many_arguments,
        reason = "staging open threads explicit budget, backend, store, dry-run flag, and rebased seen provenance"
    )]
    async fn open(
        path: RelativeResourcePath,
        section: &PatchSection,
        defer_new_file_check: bool,
        budget: &mut ByteBudget,
        backend: &dyn FileBackend,
        store: &EditStore,
        mutate_store: bool,
        repaired_seen: &HashMap<String, BTreeSet<u32>>,
    ) -> Result<Self, PatchExecError> {
        let (loaded, prior_seen, deferred_new_file_check) = match &section.tag {
            SectionTag::NewFile => {
                if defer_new_file_check {
                    (None, None, true)
                } else {
                    refuse_existing_new_file(&path, backend, store, mutate_store).await?;
                    (None, None, false)
                }
            }
            SectionTag::Hash(expected_tag) => {
                let loaded = load_utf8_file(&path, backend).await?;
                budget.spend(loaded.original.bytes.len())?;
                let current = &loaded.original;
                // A tag has 16 bits. If another text was shown under it, the patch can be meant for
                // that one, also when this text was shown later.
                let is_current = current.tag == *expected_tag
                    && !store.has_other_version(path.as_str(), expected_tag, &current.lf_text);
                if !is_current {
                    return Err(build_tag_mismatch_error(
                        section,
                        path.as_str(),
                        &current.lf_text,
                        expected_tag,
                        &current.tag,
                        store,
                        mutate_store,
                    )
                    .into());
                }
                let known_seen = store
                    .by_hash(path.as_str(), expected_tag)
                    .and_then(|known| known.seen_lines);
                let effective_seen = match (known_seen, repaired_seen.get(path.as_str())) {
                    (Some(existing), Some(rebased)) => {
                        let mut merged = (*existing).clone();
                        merged.extend(rebased.iter().copied());
                        Some(Arc::new(merged))
                    }
                    (Some(existing), None) => Some(existing),
                    (None, Some(rebased)) => Some(Arc::new(rebased.clone())),
                    (None, None) => None,
                };
                (Some(loaded), effective_seen, false)
            }
        };
        Ok(Self {
            path,
            expected_tag: section.tag.clone(),
            loaded,
            deferred_new_file_check,
            prior_seen,
            line_edits: Vec::new(),
            claimed: ClaimedLines::default(),
            has_put_edits: false,
            file_ops: Vec::new(),
            block_resolutions: Vec::new(),
        })
    }

    fn add_section(
        &mut self,
        ops: ParsedSectionOps,
        clipboard: &mut Clipboard,
        budget: &mut ByteBudget,
        store: &EditStore,
        mutate_store: bool,
    ) -> Result<(), EditError> {
        if self.loaded.is_none() && !ops.file_ops.is_empty() {
            return Err(EditError::parse(format!(
                "`[{}#NEW]` cannot be combined with `REM` or `MV`.",
                self.path.as_str()
            )));
        }
        if self.file_ops.iter().any(|op| matches!(op, FileOp::Remove)) {
            return Err(EditError::parse(format!(
                "No operations may follow `REM` for `{}`.",
                self.path.as_str()
            )));
        }

        self.has_put_edits |= ops.edits.iter().any(is_not_cut);
        self.file_ops.extend(ops.file_ops);
        validate_file_ops(&self.file_ops, self.has_put_edits)?;

        let lf_text = self
            .loaded
            .as_ref()
            .map_or("", |loaded| loaded.original.lf_text.as_str());
        let (edits, resolutions) = resolve_block_edits(self.path.as_str(), lf_text, ops.edits)?;
        if let (Some(loaded), Some(seen)) = (&self.loaded, &self.prior_seen) {
            check_seen_lines_provenance(
                self.path.as_str(),
                &loaded.original,
                &edits,
                &resolutions,
                seen,
                store,
                mutate_store,
            )?;
        }
        for edit in &edits {
            self.claimed.claim(edit)?;
        }
        let (lines, trailing_newline) = split_lines(lf_text);
        self.line_edits.extend(resolve_clipboard_edits(
            edits,
            &lines,
            trailing_newline,
            clipboard,
            budget,
        )?);
        self.block_resolutions.extend(resolutions);
        Ok(())
    }

    /// Where the file goes, `None` if it is removed.
    fn destination(&self) -> Result<Option<RelativeResourcePath>, EditError> {
        match self.file_ops.first() {
            Some(FileOp::Remove) => Ok(None),
            Some(FileOp::Move { dest }) => parse_file_path(dest).map(Some),
            None => Ok(Some(self.path.clone())),
        }
    }

    fn render(self) -> Result<StagedFile, EditError> {
        let destination = self.destination()?;
        let (lines, trailing_newline) =
            self.loaded.as_ref().map_or((Vec::new(), false), |loaded| {
                split_lines(&loaded.original.lf_text)
            });
        let applied = apply_line_edits(&lines, trailing_newline, &self.line_edits)?;
        let target = destination
            .map(|path| {
                let seen = self.prior_seen.as_deref();
                render_target(path, self.loaded.as_ref(), seen, applied)
            })
            .transpose()?;
        Ok(StagedFile {
            path: self.path,
            original: self.loaded.map(|loaded| loaded.original),
            target,
            block_resolutions: self.block_resolutions,
        })
    }
}

fn render_target(
    path: RelativeResourcePath,
    loaded: Option<&LoadedFile>,
    prior_seen: Option<&BTreeSet<u32>>,
    applied: AppliedEdits,
) -> Result<StagedTarget, EditError> {
    let endings = loaded.map_or_else(LineEndingMap::default, |file| file.endings.clone());
    let content = restore_lines_preserving_endings(
        &applied.lines,
        &applied.origins,
        applied.trailing_newline,
        &endings,
        loaded.is_some_and(|file| file.had_bom),
    );
    if content.len() > MAX_EDIT_FILE_BYTES {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Staged output for `{}` ({} bytes) exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes).",
                path.as_str(),
                content.len()
            ),
        ));
    }

    // A row of the patch can contain a byte order mark or a carriage return, which the next read
    // will not number as this patch did. The tag and the lines have to be those of that read.
    let lf_text = canonical_text(&content);
    let line_count = split_lines(&lf_text).0.len();
    let seen = if loaded.is_none() {
        Some((1..=saturating_u32(line_count)).collect())
    } else {
        prior_seen.map(|prior| {
            if line_count == applied.lines.len() {
                carry_seen_lines(prior, &applied.origins)
            } else {
                BTreeSet::new()
            }
        })
    };
    Ok(StagedTarget {
        path,
        bytes: content.into_bytes(),
        tag: file_hash(&lf_text),
        lf_text,
        changed_spans: applied.changed_spans,
        seen,
    })
}

/// The lines of a file that its edits replace or delete, as ranges from the first to the last
/// line that do not overlap.
#[derive(Debug, Default)]
struct ClaimedLines(BTreeMap<u32, u32>);

impl ClaimedLines {
    /// Add the lines of `edit`, and refuse a line that another edit has already.
    fn claim(&mut self, edit: &Edit) -> Result<(), EditError> {
        let (start, end) = match edit {
            Edit::Delete { anchor } => (anchor.line, anchor.line),
            Edit::Cut { start, end, .. }
            | Edit::Replace { start, end, .. }
            | Edit::Paste {
                at: PasteTarget::Span { start, end },
                ..
            } => (start.line, end.line),
            _ => return Ok(()),
        };
        if let Some((&other_start, &other_end)) = self.0.range(..=end).next_back() {
            if other_end >= start {
                return Err(EditError::rejected(
                    Rejection::Overlap,
                    format!(
                        "Overlapping edits target line {} more than once in the same file. Split or tighten overlapping operations.",
                        other_start.max(start)
                    ),
                ));
            }
        }
        self.0.insert(start, end);
        Ok(())
    }
}

struct DestinationPlan {
    vacated: Vec<RelativeResourcePath>,
    file_to_dir: Option<(RelativeResourcePath, RelativeResourcePath)>,
}

/// Refuse two files whose final paths collide (same path, or one is an ancestor directory of the
/// other). Returns the existing paths that the patch leaves empty via `REM` or `MV`, plus the
/// first file-to-directory transition `(vacated_source, descendant_target)` in deterministic
/// order if any.
fn check_destinations(files: &[FileEdits]) -> Result<DestinationPlan, EditError> {
    let mut vacated = Vec::new();
    let mut destinations = Vec::with_capacity(files.len());
    let mut claimed = BTreeSet::new();
    for file in files {
        let destination = file.destination()?;
        if destination.as_ref() != Some(&file.path) {
            vacated.push(file.path.clone());
        }
        let Some(destination) = destination else {
            continue;
        };
        if !claimed.insert(destination.as_str().to_owned()) {
            return Err(EditError::rejected(
                Rejection::DestinationCollision,
                format!(
                    "Multiple sections target the same destination path `{}`.",
                    destination.as_str()
                ),
            ));
        }
        destinations.push(destination);
    }

    for dest in &claimed {
        let mut parent = dest.as_str();
        while let Some((ancestor, _)) = parent.rsplit_once('/') {
            if claimed.contains(ancestor) {
                return Err(EditError::rejected(
                    Rejection::DestinationCollision,
                    format!(
                        "Conflicting destination paths `{ancestor}` and `{dest}` cannot coexist as both file and directory."
                    ),
                ));
            }
            parent = ancestor;
        }
    }

    let file_to_dir = vacated.iter().find_map(|source| {
        destinations
            .iter()
            .find(|dest| is_strict_ancestor(source, dest))
            .map(|dest| (source.clone(), dest.clone()))
    });
    Ok(DestinationPlan {
        vacated,
        file_to_dir,
    })
}

pub(super) async fn refuse_existing_new_file(
    path: &RelativeResourcePath,
    backend: &dyn FileBackend,
    store: &EditStore,
    mutate_store: bool,
) -> Result<(), PatchExecError> {
    match load_utf8_file(path, backend).await {
        Ok(existing) => {
            let already_tracked = store
                .by_hash(path.as_str(), &existing.original.tag)
                .is_some();
            if mutate_store {
                store.record_snapshot(
                    path.as_str(),
                    &existing.original.lf_text,
                    Some(BTreeSet::new()),
                );
            }
            let message = if mutate_store || already_tracked {
                format!(
                    "File `{}` already exists ({}). Read it and edit using its 4-hex tag instead of `#NEW`.",
                    path.as_str(),
                    format_hashline_header(path.as_str(), &existing.original.tag)
                )
            } else {
                format!(
                    "File `{}` already exists. Read it and edit using its 4-hex tag instead of `#NEW` (dry-run preview does not disclose tags for unread files).",
                    path.as_str()
                )
            };
            Err(EditError::rejected(Rejection::AlreadyExists, message).into())
        }
        Err(PatchExecError::Edit(err)) if err.kind == Rejection::FileNotFound => Ok(()),
        Err(other) => Err(other),
    }
}

pub(super) async fn refuse_existing_destination(
    from: &RelativeResourcePath,
    to: &RelativeResourcePath,
    backend: &dyn FileBackend,
) -> Result<(), PatchExecError> {
    match backend.read_file(to).await {
        Ok(_) => Err(EditError::rejected(
            Rejection::DestinationCollision,
            format!(
                "Cannot `MV` `{}` to `{}`: destination file already exists.",
                from.as_str(),
                to.as_str()
            ),
        )
        .into()),
        Err(BackendError::NotFound(_)) => Ok(()),
        Err(other) => Err(map_backend_error(other)),
    }
}

pub(super) fn parse_file_path(raw: &str) -> Result<RelativeResourcePath, EditError> {
    let trimmed = strip_leading_dot_slashes(raw);
    let rel = RelativeResourcePath::parse(trimmed).map_err(|err| {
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

pub(super) struct LoadedFile {
    pub(super) original: OriginalFile,
    pub(super) endings: LineEndingMap,
    pub(super) had_bom: bool,
}

pub(super) async fn load_utf8_file(
    rel: &RelativeResourcePath,
    backend: &dyn FileBackend,
) -> Result<LoadedFile, PatchExecError> {
    let bytes = backend.read_file(rel).await.map_err(|err| match err {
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

    let content = std::str::from_utf8(&bytes).map_err(|error| {
        EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "File `{}` is not valid UTF-8 (binary files cannot be edited with hashline): {error}.",
                rel.as_str()
            ),
        )
    })?;

    let stripped = strip_bom(content);
    let (lf_text, endings) = normalize_to_lf_with_map(stripped.text);
    let had_bom = stripped.had_bom;
    Ok(LoadedFile {
        original: OriginalFile {
            tag: file_hash(&lf_text),
            bytes,
            lf_text,
        },
        endings,
        had_bom,
    })
}

async fn handle_header_only(
    rel: &RelativeResourcePath,
    backend: &dyn FileBackend,
    store: &EditStore,
    mutate_store: bool,
) -> PatchExecError {
    match load_utf8_file(rel, backend).await {
        Ok(LoadedFile { original, .. }) => {
            let already_tracked = store.by_hash(rel.as_str(), &original.tag).is_some();
            if mutate_store {
                store.record_snapshot(rel.as_str(), &original.lf_text, Some(BTreeSet::new()));
            }
            let message = if mutate_store || already_tracked {
                format!(
                    "Section `{}` contains no edit operations. Current snapshot tag is {}.",
                    rel.as_str(),
                    format_hashline_header(rel.as_str(), &original.tag)
                )
            } else {
                format!(
                    "Section `{}` contains no edit operations. Read `{}` before editing (dry-run preview does not disclose tags for unread files).",
                    rel.as_str(),
                    rel.as_str()
                )
            };
            PatchExecError::Edit(EditError::rejected(Rejection::HeaderOnly, message))
        }
        Err(err) => err,
    }
}

pub(super) fn record_and_reject_noop(path: &str, raw_patch: &str, store: &EditStore) -> EditError {
    let count = store.record_noop(path, raw_patch);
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
