//! Writes a staged patch, and undoes the steps that were made if one of them fails.
//!
//! The order is: files whose path another file needs are parked, then moves, then writes and new
//! files, then removals. A removal is the only step that cannot be undone completely, because a
//! file that is written again gets new permissions, so it comes last.

use oms_contracts::RelativeResourcePath;
use oms_sdk::SdkError;

use super::{
    FileBackend, PatchExecError,
    backend::map_backend_error,
    move_order::{MoveStep, PendingMove, is_in_the_way, parking_place, plan_moves},
    staging::{OriginalFile, StagedFile, StagedTarget},
};
use crate::{
    error::{EditError, Rejection},
    text::push_fmt,
};

/// Write `files`. After an error every file is as before, or the error says what is not.
pub(super) async fn commit_files(
    files: &[StagedFile],
    backend: &dyn FileBackend,
) -> Result<(), PatchExecError> {
    let mut commit = Commit {
        backend,
        undo: Vec::new(),
    };
    match commit.run(files).await {
        Ok(()) => Ok(()),
        Err(error) => Err(match commit.roll_back().await {
            Some(leftover) => with_detail(error, &leftover),
            None => error,
        }),
    }
}

/// The inverse of a step that was made.
enum Undo {
    /// Remove a file that was created.
    Remove(RelativeResourcePath),
    /// Write the bytes back that were replaced.
    Overwrite(RelativeResourcePath, Vec<u8>),
    /// Write a file again that was removed.
    Recreate(RelativeResourcePath, Vec<u8>),
    Rename {
        from: RelativeResourcePath,
        to: RelativeResourcePath,
    },
}

struct Commit<'a> {
    backend: &'a dyn FileBackend,
    undo: Vec<Undo>,
}

impl Commit<'_> {
    async fn run(&mut self, files: &[StagedFile]) -> Result<(), PatchExecError> {
        let mut removals = Vec::new();
        for file in files {
            let (Some(original), None) = (&file.original, &file.target) else {
                continue;
            };
            let is_needed = files
                .iter()
                .filter_map(|other| other.target.as_ref())
                .any(|target| is_in_the_way(&file.path, &target.path));
            if is_needed {
                let parked = parking_place(&file.path)?;
                self.expect_unchanged(&file.path, original).await?;
                self.rename(&file.path, &parked).await?;
                removals.push((parked, original));
            } else {
                removals.push((file.path.clone(), original));
            }
        }

        self.move_files(files).await?;

        for file in files.iter().filter(|file| !file.is_move()) {
            let Some(target) = &file.target else {
                continue;
            };
            if let Some(original) = &file.original {
                self.expect_unchanged(&target.path, original).await?;
                self.overwrite(target, original).await?;
            } else {
                self.backend
                    .write_file(&target.path, target.bytes.clone(), true, false)
                    .await
                    .map_err(map_backend_error)?;
                self.undo.push(Undo::Remove(target.path.clone()));
            }
        }

        for (path, original) in removals {
            self.expect_unchanged(&path, original).await?;
            self.backend
                .remove_file(&path)
                .await
                .map_err(map_backend_error)?;
            self.undo.push(Undo::Recreate(path, original.bytes.clone()));
        }
        Ok(())
    }

    async fn move_files(&mut self, files: &[StagedFile]) -> Result<(), PatchExecError> {
        let moves = files
            .iter()
            .enumerate()
            .filter(|(_, file)| file.is_move())
            .filter_map(|(index, file)| {
                Some(PendingMove {
                    index,
                    from: file.path.clone(),
                    to: file.target.as_ref()?.path.clone(),
                })
            })
            .collect();
        for step in plan_moves(moves)? {
            let (index, from, parked) = match step {
                MoveStep::Park {
                    index,
                    from,
                    parked,
                } => (index, from, Some(parked)),
                MoveStep::Finish { index, from } => (index, from, None),
            };
            let Some(file) = files.get(index) else {
                continue;
            };
            let (Some(original), Some(target)) = (&file.original, &file.target) else {
                continue;
            };
            self.expect_unchanged(&from, original).await?;
            if let Some(parked) = parked {
                self.rename(&from, &parked).await?;
            } else {
                self.rename(&from, &target.path).await?;
                if file.content_changes() {
                    self.overwrite(target, original).await?;
                }
            }
        }
        Ok(())
    }

    /// Refuse to touch a file that is no longer what the patch was checked against: it was saved
    /// by somebody else, or an earlier section changed it under another spelling of its name on a
    /// file system that ignores case.
    ///
    /// The host has no write that compares, so a change right after this read is still lost.
    async fn expect_unchanged(
        &self,
        path: &RelativeResourcePath,
        original: &OriginalFile,
    ) -> Result<(), PatchExecError> {
        let current = self
            .backend
            .read_file(path)
            .await
            .map_err(map_backend_error)?;
        if current == original.bytes {
            return Ok(());
        }
        Err(EditError::rejected(
            Rejection::TagMismatch,
            format!(
                "`{}` changed while this patch was being applied, so the patch was not applied. Read the file again.",
                path.as_str()
            ),
        )
        .into())
    }

    async fn overwrite(
        &mut self,
        target: &StagedTarget,
        original: &OriginalFile,
    ) -> Result<(), PatchExecError> {
        self.backend
            .write_file(&target.path, target.bytes.clone(), false, true)
            .await
            .map_err(map_backend_error)?;
        self.undo
            .push(Undo::Overwrite(target.path.clone(), original.bytes.clone()));
        Ok(())
    }

    async fn rename(
        &mut self,
        from: &RelativeResourcePath,
        to: &RelativeResourcePath,
    ) -> Result<(), PatchExecError> {
        self.backend
            .rename_file(from, to, true, false)
            .await
            .map_err(map_backend_error)?;
        self.undo.push(Undo::Rename {
            from: to.clone(),
            to: from.clone(),
        });
        Ok(())
    }

    /// Undo every step, the last one first. Returns what is still different from before.
    async fn roll_back(self) -> Option<String> {
        let mut errors = Vec::new();
        let mut recreated = Vec::new();
        for undo in self.undo.into_iter().rev() {
            let (action, result) = match undo {
                Undo::Remove(path) => (
                    format!("remove `{}`", path.as_str()),
                    self.backend.remove_file(&path).await,
                ),
                Undo::Overwrite(path, bytes) => (
                    format!("restore `{}`", path.as_str()),
                    self.backend.write_file(&path, bytes, true, true).await,
                ),
                Undo::Recreate(path, bytes) => {
                    let result = self.backend.write_file(&path, bytes, true, false).await;
                    if result.is_ok() {
                        recreated.push(format!("`{}`", path.as_str()));
                    }
                    (format!("restore `{}`", path.as_str()), result)
                }
                Undo::Rename { from, to } => (
                    format!("rename `{}` -> `{}`", from.as_str(), to.as_str()),
                    self.backend.rename_file(&from, &to, true, false).await,
                ),
            };
            if let Err(error) = result {
                errors.push(format!("rollback {action} failed: {error:?}"));
            }
        }

        let mut leftover = String::new();
        if !errors.is_empty() {
            push_fmt(
                &mut leftover,
                format_args!(
                    " (rollback encountered {} error(s); workspace state may require inspection: {})",
                    errors.len(),
                    errors.join("; ")
                ),
            );
        }
        if !recreated.is_empty() {
            push_fmt(
                &mut leftover,
                format_args!(
                    " (removed and written again, so the permissions may differ: {})",
                    recreated.join(", ")
                ),
            );
        }
        (!leftover.is_empty()).then_some(leftover)
    }
}

/// Add `detail` to the message of `error` and keep its kind.
fn with_detail(error: PatchExecError, detail: &str) -> PatchExecError {
    let sdk = match error {
        PatchExecError::Edit(mut edit) => {
            edit.message.push_str(detail);
            return PatchExecError::Edit(edit);
        }
        PatchExecError::Security(sdk) => sdk,
    };
    PatchExecError::Security(match sdk {
        SdkError::CapabilityDenied(text) => SdkError::CapabilityDenied(text + detail),
        SdkError::StaleEpoch(text) => SdkError::StaleEpoch(text + detail),
        SdkError::Cancelled(text) => SdkError::Cancelled(text + detail),
        SdkError::TimedOut(text) => SdkError::TimedOut(text + detail),
        other => SdkError::Internal(format!("{other}{detail}")),
    })
}
