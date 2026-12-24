//! Writes a staged patch, and undoes the steps that were made if one of them fails.
//!
//! The order is: all operations that do not replace a regular file with a directory run first
//! (exact-path parks, moves, in-place overwrites, and new files), then file-to-directory
//! transitions (parking replaced regular files, moving/creating files beneath them while tracking
//! created directories for rollback), then removals. A removal is the only step that cannot be
//! undone completely, because a file that is written again gets new permissions, so it comes last.

use std::collections::HashSet;

use oms_contracts::RelativeResourcePath;
use oms_sdk::SdkError;

use super::{
    BackendError, FileBackend, PatchExecError,
    backend::map_backend_error,
    move_order::{
        MoveStep, PendingMove, is_in_the_way, is_strict_ancestor, parking_place, plan_moves,
    },
    staging::{OriginalFile, StagedFile},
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
        created_dirs: HashSet::new(),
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
    /// Remove an empty directory that replaced a vacated regular file.
    RemoveEmptyDir(RelativeResourcePath),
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
    /// Newly created ancestor directories already pushed onto `undo`, shallowest-first.
    created_dirs: HashSet<String>,
}

impl Commit<'_> {
    async fn run(&mut self, files: &[StagedFile]) -> Result<(), PatchExecError> {
        // Existing regular files vacated by this patch that must become directories for another
        // target in the same patch (e.g. `REM a` + `a/b#NEW`, or `MV a -> a/a`).
        let dir_replacing_sources: Vec<RelativeResourcePath> = files
            .iter()
            .filter(|file| {
                file.original.is_some()
                    && file.target.as_ref().map(|target| &target.path) != Some(&file.path)
            })
            .filter(|file| {
                files
                    .iter()
                    .filter_map(|other| other.target.as_ref())
                    .any(|target| is_strict_ancestor(&file.path, &target.path))
            })
            .map(|file| file.path.clone())
            .collect();

        let is_dir_dependent = |file: &StagedFile| {
            file.target.as_ref().is_some_and(|target| {
                dir_replacing_sources
                    .iter()
                    .any(|source| is_strict_ancestor(source, &target.path))
            })
        };

        let phase1_targets: Vec<&RelativeResourcePath> = files
            .iter()
            .filter(|file| !is_dir_dependent(file))
            .filter_map(|file| file.target.as_ref().map(|target| &target.path))
            .collect();

        // Partition removals into:
        // - Phase 1 exact-path parks (blocking a non-dir-dependent target),
        // - Phase 2 dir-replacing parks (blocking a dir-dependent descendant),
        // - Unparked removals (executed in Phase 3).
        let mut removals = Vec::new();
        let mut phase2_park_removals = Vec::new();
        let mut unparked_removals = Vec::new();
        for file in files {
            let (Some(original), None) = (&file.original, &file.target) else {
                continue;
            };
            let blocks_phase1 = phase1_targets
                .iter()
                .any(|target| is_in_the_way(&file.path, target));
            if blocks_phase1 {
                let parked = parking_place(&file.path)?;
                self.expect_unchanged(&file.path, original).await?;
                self.rename(&file.path, &parked).await?;
                removals.push((parked, original));
            } else if dir_replacing_sources
                .iter()
                .any(|source| source == &file.path)
            {
                phase2_park_removals.push((&file.path, original));
            } else {
                unparked_removals.push((&file.path, original));
            }
        }

        // Split moves into Phase 1 (do not create directories over vacated files) and Phase 2
        // (target a path beneath a vacated regular file).
        let mut phase1_moves = Vec::new();
        let mut phase2_moves = Vec::new();
        for (index, file) in files.iter().enumerate().filter(|(_, file)| file.is_move()) {
            let Some(target) = &file.target else {
                continue;
            };
            let pending = PendingMove {
                index,
                from: file.path.clone(),
                to: target.path.clone(),
            };
            if is_dir_dependent(file) {
                phase2_moves.push(pending);
            } else {
                phase1_moves.push(pending);
            }
        }

        // If a Phase 2 move's source path is needed by a Phase 1 target (e.g. `MV y -> x` while
        // `MV x -> a/b`), park `x` aside now so Phase 1 can finish before any directory is created.
        for pending in &mut phase2_moves {
            if !phase1_targets
                .iter()
                .any(|target| is_in_the_way(&pending.from, target))
            {
                continue;
            }
            let Some(original) = files
                .get(pending.index)
                .and_then(|file| file.original.as_ref())
            else {
                continue;
            };
            let parked = parking_place(&pending.from)?;
            self.expect_unchanged(&pending.from, original).await?;
            self.rename(&pending.from, &parked).await?;
            pending.from = parked;
        }

        // Phase 1: all moves, in-place overwrites, and new files that do not trigger a
        // file-to-directory transition. Failures here roll back without leaving any directory.
        self.move_files(files, phase1_moves, &[], None).await?;

        for file in files.iter().filter(|file| !file.is_move()) {
            let (Some(original), Some(target)) = (&file.original, &file.target) else {
                continue;
            };
            self.expect_unchanged(&target.path, original).await?;
            self.overwrite(&target.path, &target.bytes, &original.bytes)
                .await?;
        }

        for file in files
            .iter()
            .filter(|file| !file.is_move() && file.original.is_none() && !is_dir_dependent(file))
        {
            let Some(target) = &file.target else {
                continue;
            };
            self.backend
                .write_file(&target.path, target.bytes.clone(), true, false)
                .await
                .map_err(map_backend_error)?;
            self.undo.push(Undo::Remove(target.path.clone()));
        }

        // Phase 2: file-to-directory transitions (runs only when a regular file becomes a
        // directory). Verify all remaining untouched files and apply content edits of moved files
        // BEFORE creating any directory over a vacated regular file.
        if !dir_replacing_sources.is_empty() {
            for (path, original) in phase2_park_removals.iter().chain(&unparked_removals) {
                self.expect_unchanged(path, original).await?;
            }
            for pending in &phase2_moves {
                let Some(original) = files
                    .get(pending.index)
                    .and_then(|file| file.original.as_ref())
                else {
                    continue;
                };
                self.expect_unchanged(&pending.from, original).await?;
            }

            let mut overwritten_phase2 = HashSet::new();
            for pending in &phase2_moves {
                let Some(file) = files.get(pending.index) else {
                    continue;
                };
                let (Some(original), Some(target)) = (&file.original, &file.target) else {
                    continue;
                };
                if file.content_changes() {
                    self.expect_unchanged(&pending.from, original).await?;
                    self.overwrite(&pending.from, &target.bytes, &original.bytes)
                        .await?;
                    overwritten_phase2.insert(pending.index);
                }
            }

            for (path, original) in phase2_park_removals {
                let parked = parking_place(path)?;
                self.expect_unchanged(path, original).await?;
                self.rename(path, &parked).await?;
                removals.push((parked, original));
            }

            self.move_files(
                files,
                phase2_moves,
                &dir_replacing_sources,
                Some(&overwritten_phase2),
            )
            .await?;

            for file in files
                .iter()
                .filter(|file| !file.is_move() && file.original.is_none() && is_dir_dependent(file))
            {
                let Some(target) = &file.target else {
                    continue;
                };
                self.record_created_dirs(&target.path, &dir_replacing_sources)?;
                self.backend
                    .write_file(&target.path, target.bytes.clone(), true, false)
                    .await
                    .map_err(map_backend_error)?;
                self.undo.push(Undo::Remove(target.path.clone()));
            }
        }

        // Phase 3: removals come last so removed files keep their permissions on earlier failures.
        for (path, original) in unparked_removals {
            removals.push((path.clone(), original));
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

    async fn move_files(
        &mut self,
        files: &[StagedFile],
        moves: Vec<PendingMove>,
        dir_replacing_sources: &[RelativeResourcePath],
        pre_overwritten: Option<&HashSet<usize>>,
    ) -> Result<(), PatchExecError> {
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
            let already_overwritten = pre_overwritten.is_some_and(|set| set.contains(&index));
            let expected_bytes = if already_overwritten {
                &target.bytes
            } else {
                &original.bytes
            };
            self.expect_unchanged_bytes(&from, expected_bytes).await?;
            if let Some(parked) = parked {
                self.rename(&from, &parked).await?;
            } else {
                if !dir_replacing_sources.is_empty() {
                    self.record_created_dirs(&target.path, dir_replacing_sources)?;
                }
                self.rename(&from, &target.path).await?;
                if file.content_changes() && !already_overwritten {
                    self.overwrite(&target.path, &target.bytes, &original.bytes)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// Record every newly created ancestor directory from a vacated regular file down to the
    /// immediate parent of `target`, shallowest-first so reverse rollback removes deepest-first.
    fn record_created_dirs(
        &mut self,
        target: &RelativeResourcePath,
        dir_replacing_sources: &[RelativeResourcePath],
    ) -> Result<(), PatchExecError> {
        let Some(root) = dir_replacing_sources
            .iter()
            .find(|source| is_strict_ancestor(source, target))
        else {
            return Ok(());
        };
        let Some(rest) = target
            .as_str()
            .strip_prefix(root.as_str())
            .and_then(|suffix| suffix.strip_prefix('/'))
        else {
            return Ok(());
        };

        let mut current = root.as_str().to_owned();
        if self.created_dirs.insert(current.clone()) {
            self.undo.push(Undo::RemoveEmptyDir(root.clone()));
        }
        let mut segments = rest.split('/').peekable();
        while let Some(segment) = segments.next() {
            if segments.peek().is_none() {
                break;
            }
            current.push('/');
            current.push_str(segment);
            if self.created_dirs.insert(current.clone()) {
                let dir = RelativeResourcePath::parse(&current).map_err(|err| {
                    EditError::apply(format!(
                        "internal error tracking created directory `{current}`: {err}"
                    ))
                })?;
                self.undo.push(Undo::RemoveEmptyDir(dir));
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
        self.expect_unchanged_bytes(path, &original.bytes).await
    }

    async fn expect_unchanged_bytes(
        &self,
        path: &RelativeResourcePath,
        expected: &[u8],
    ) -> Result<(), PatchExecError> {
        let current = self
            .backend
            .read_file(path)
            .await
            .map_err(map_backend_error)?;
        if current == expected {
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
        path: &RelativeResourcePath,
        new_bytes: &[u8],
        original_bytes: &[u8],
    ) -> Result<(), PatchExecError> {
        self.backend
            .write_file(path, new_bytes.to_vec(), false, true)
            .await
            .map_err(map_backend_error)?;
        self.undo
            .push(Undo::Overwrite(path.clone(), original_bytes.to_vec()));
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
                Undo::RemoveEmptyDir(path) => (
                    format!("remove directory `{}`", path.as_str()),
                    match self.backend.remove_empty_dir(&path).await {
                        Err(BackendError::NotFound(_)) => Ok(()),
                        other => other,
                    },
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
