//! What a patch does to each file, held in memory before anything is written.

use std::{collections::BTreeSet, sync::Arc};

use oms_contracts::RelativeResourcePath;

use super::{
    BackendError, FileBackend, MAX_EDIT_FILE_BYTES, PatchExecError, backend::map_backend_error,
};
use crate::{
    error::{EditError, Rejection},
    hash::{file_hash, format_hashline_header},
    store::{EditStore, NOOP_HARD_LIMIT},
    text::{LineEndingMap, normalize_to_lf_with_map, strip_bom},
    types::{BlockResolution, Edit, FileOp},
};

pub(super) struct LoadedFile {
    pub(super) raw_bytes: Vec<u8>,
    pub(super) lf_text: String,
    pub(super) ending_map: LineEndingMap,
    pub(super) had_bom: bool,
    pub(super) tag: String,
}

pub(super) struct FileAccumulator {
    pub(super) rel: RelativeResourcePath,
    pub(super) is_new: bool,
    pub(super) loaded: Option<LoadedFile>,
    pub(super) prior_seen: Option<Arc<BTreeSet<u32>>>,
    /// Concrete `Insert` / `Delete` edits accumulated in authored document order.
    pub(super) concrete_edits: Vec<Edit>,
    /// True if any authored edit in any section for this path was NOT a `CUT` / `CUT N*`.
    pub(super) has_non_cut_edit: bool,
    pub(super) file_ops: Vec<FileOp>,
    pub(super) block_resolutions: Vec<BlockResolution>,
    pub(super) warnings: Vec<String>,
}

pub(super) enum StagedAction {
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

pub(super) fn validate_staged_size(path: &str, bytes: usize) -> Result<(), EditError> {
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

pub(super) fn parse_non_root_rel(raw: &str) -> Result<RelativeResourcePath, EditError> {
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

pub(super) async fn load_utf8_file(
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

pub(super) async fn handle_header_only(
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

pub(super) fn record_and_reject_noop(path: &str, payload_key: u64, store: &EditStore) -> EditError {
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
