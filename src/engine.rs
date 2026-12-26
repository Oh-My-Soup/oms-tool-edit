//! Applies edits to one or more files across all supported modes: everything is checked and
//! worked out in memory (`staging` / `multi_mode`), then written with a rollback (`commit`),
//! then reported and recorded (`report`).

mod backend;
mod commit;
mod move_order;
mod multi_mode;
mod provenance;
mod report;
mod staging;

use oms_sdk::SdkError;

pub(crate) use self::{
    backend::BrokerFileBackend, multi_mode::preview_edit_with_meta,
    provenance::collect_targeted_lines,
};
pub use self::{
    backend::{BackendError, FileBackend, MAX_EDIT_FILE_BYTES},
    multi_mode::{
        EditInput, apply_edit_transactional, edit_notebook_cell_transactional,
        preview_edit_transactional,
    },
    report::PatchOutcome,
};
use self::{commit::commit_files, report::publish_files, staging::stage_patch};
use crate::{error::EditError, store::EditStore};

/// Error returned by [`apply_patch_transactional`] and [`apply_edit_transactional`]: either a
/// hard security/fencing `SdkError` or a semantic/recoverable `EditError`.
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

/// Apply a multi-file hashline patch.
///
/// Nothing is written before the whole patch was checked. If a write fails, the files that were
/// written are restored. `store` learns the new versions and the named registers only after every
/// file was written.
pub async fn apply_patch_transactional(
    raw_patch: &str,
    backend: &dyn FileBackend,
    store: &EditStore,
) -> Result<PatchOutcome, PatchExecError> {
    let staged = stage_patch(raw_patch, backend, store).await?;
    commit_files(&staged.files, backend).await?;
    store.commit_clipboard(staged.clipboard);
    Ok(publish_files(staged.files, store))
}
