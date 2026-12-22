//! File access of the edit engine: the [`FileBackend`] trait and its implementation over the
//! host capability broker.

use std::sync::Arc;

use async_trait::async_trait;
use oms_contracts::{
    CapabilityEpoch, LeaseEpoch, PolicyEpoch, RelativeResourcePath, ResourceHandleId,
};
use oms_sdk::{
    HostCapProxy, HostFsReadRequest, HostFsRemoveRequest, HostFsRenameRequest, HostFsWriteRequest,
    SdkError,
};

use super::{MAX_EDIT_FILE_BYTES, PatchExecError};
use crate::error::{EditError, Rejection};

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
