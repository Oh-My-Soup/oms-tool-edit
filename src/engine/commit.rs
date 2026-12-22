//! Order of the file operations of a patch, and their rollback.

use std::{
    collections::HashSet,
    sync::atomic::{AtomicU64, Ordering},
};

use oms_contracts::RelativeResourcePath;

use super::{FileBackend, PatchExecError, staging::StagedAction};
use crate::error::EditError;

static SWAP_TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Compensating rollback instruction recorded after each committed Phase 2 I/O step.
pub(super) enum RollbackOp {
    Remove(RelativeResourcePath),
    Write(RelativeResourcePath, Vec<u8>),
    Rename(RelativeResourcePath, RelativeResourcePath),
}

pub(super) async fn unwind_rollback_stack(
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

pub(super) enum MoveStep {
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
pub(super) fn plan_move_schedule(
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
