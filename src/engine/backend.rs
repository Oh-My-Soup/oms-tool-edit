//! File access of the edit engine: the [`FileBackend`] trait and its implementation over the
//! host capability broker.

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::{
    CapabilityEpoch, LeaseEpoch, PolicyEpoch, RelativeResourcePath, ResourceHandleId,
};
use oms_sdk::{
    CancelSignal, HostCapProxy, HostFsReadRequest, HostFsRemoveRequest, HostFsRenameRequest,
    HostFsWriteRequest, SdkError,
};

use super::PatchExecError;
use crate::error::{EditError, Rejection};

/// Maximum single file size read or written by the hashline edit engine (4 MiB).
pub const MAX_EDIT_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Per-chunk read size used when streaming files from `HostCapProxy::fs_read`.
const READ_CHUNK_BYTES: u32 = 512 * 1024;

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

    /// Whether this backend can remove empty directories created during a file-to-directory
    /// transition so a failed commit can roll back cleanly.
    ///
    /// Backends that do not support empty-directory removal return `false` by default, causing
    /// single-patch file-to-directory transitions to be refused before mutating disk.
    fn supports_remove_empty_dir(&self) -> bool {
        false
    }

    /// Remove an empty directory that this commit created during rollback.
    ///
    /// Backends that return `true` from [`Self::supports_remove_empty_dir`] must override this
    /// to remove newly created empty directories before renaming a vacated regular file back into
    /// place. Backends without directory removal inherit this explicit error rather than silently
    /// succeeding.
    async fn remove_empty_dir(&self, path: &RelativeResourcePath) -> Result<(), BackendError> {
        Err(BackendError::Io(format!(
            "cannot remove empty directory `{}`: backend does not support empty-directory removal",
            path.as_str()
        )))
    }
}

/// Production [`FileBackend`] routing 100% of reads, writes, renames, and deletes through
/// [`HostCapProxy`] with live fencing epochs (`lease_epoch`, `policy_epoch`, `capability_epoch`).
///
/// [`HostCapProxy`] currently exposes only regular-file mutations (no empty-directory removal),
/// so `BrokerFileBackend` inherits `supports_remove_empty_dir() == false` and fail-closed
/// `remove_empty_dir`.
pub(crate) struct BrokerFileBackend {
    host_caps: Arc<dyn HostCapProxy>,
    root_handle: ResourceHandleId,
    lease_epoch: LeaseEpoch,
    policy_epoch: PolicyEpoch,
    capability_epoch: CapabilityEpoch,
    cancel: CancelSignal,
}

impl BrokerFileBackend {
    pub(crate) fn new(
        host_caps: Arc<dyn HostCapProxy>,
        root_handle: ResourceHandleId,
        lease_epoch: LeaseEpoch,
        policy_epoch: PolicyEpoch,
        capability_epoch: CapabilityEpoch,
        cancel: CancelSignal,
    ) -> Self {
        Self {
            host_caps,
            root_handle,
            lease_epoch,
            policy_epoch,
            capability_epoch,
            cancel,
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
        // Every file is read right before it is changed, so this also stops a patch between two
        // files. The rollback only writes, so it still runs.
        if self.cancel.is_cancelled() {
            return Err(BackendError::Security(SdkError::Cancelled(
                "edit cancelled; the patch was not applied".into(),
            )));
        }
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            let remaining = MAX_EDIT_FILE_BYTES.saturating_sub(out.len());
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

            if resp.total_size > MAX_EDIT_FILE_BYTES as u64 {
                return Err(BackendError::Io(format!(
                    "File `{}` ({} bytes) exceeds maximum editable size ({} bytes).",
                    path.as_str(),
                    resp.total_size,
                    MAX_EDIT_FILE_BYTES
                )));
            }

            let n = resp.content.len();
            if out.len().saturating_add(n) > MAX_EDIT_FILE_BYTES {
                return Err(BackendError::Io(format!(
                    "File `{}` exceeds maximum editable size ({} bytes).",
                    path.as_str(),
                    MAX_EDIT_FILE_BYTES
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

pub(super) fn map_backend_error(err: BackendError) -> PatchExecError {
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
