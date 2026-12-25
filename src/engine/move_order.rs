//! The order in which the files of a patch can move, so that every destination is free in time.

use std::sync::atomic::{AtomicU64, Ordering};

use oms_contracts::RelativeResourcePath;

use crate::error::EditError;

/// Makes the names of parked files unique in this process.
static PARKED_COUNTER: AtomicU64 = AtomicU64::new(1);

/// One file that moves, as its index in the staged patch and its two paths.
pub(super) struct PendingMove {
    pub(super) index: usize,
    pub(super) from: RelativeResourcePath,
    pub(super) to: RelativeResourcePath,
}

pub(super) enum MoveStep {
    /// Move a file aside because another one needs its path first.
    Park {
        index: usize,
        from: RelativeResourcePath,
        parked: RelativeResourcePath,
    },
    /// Move a file from where it is now, which may be a parking place, to its destination.
    Finish {
        index: usize,
        from: RelativeResourcePath,
    },
}

/// Whether a file at `occupied` is in the way of a file at `wanted`: it is the same path, or a
/// directory of `wanted`.
pub(super) fn is_in_the_way(
    occupied: &RelativeResourcePath,
    wanted: &RelativeResourcePath,
) -> bool {
    wanted
        .as_str()
        .strip_prefix(occupied.as_str())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether `ancestor` is a strict parent directory of `descendant` (`descendant` starts with
/// `ancestor/`).
pub(super) fn is_strict_ancestor(
    ancestor: &RelativeResourcePath,
    descendant: &RelativeResourcePath,
) -> bool {
    descendant
        .as_str()
        .strip_prefix(ancestor.as_str())
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Order `moves` so that `b -> c` runs before `a -> b`. A cycle such as `a <-> b` is broken by
/// parking one of its files.
pub(super) fn plan_moves(moves: Vec<PendingMove>) -> Result<Vec<MoveStep>, EditError> {
    let mut waiting = moves;
    let mut steps = Vec::new();
    while !waiting.is_empty() {
        let blocked = |to: &RelativeResourcePath| {
            waiting
                .iter()
                .position(|other| is_in_the_way(&other.from, to))
        };
        if let Some(ready) = waiting.iter().position(|next| blocked(&next.to).is_none()) {
            let PendingMove { index, from, .. } = waiting.remove(ready);
            steps.push(MoveStep::Finish { index, from });
            continue;
        }

        // Every destination is taken, so this one is too. Nothing wants the path of a parked
        // file, which means that each round parks another file and the loop ends.
        let Some(in_the_way) = waiting
            .first()
            .and_then(|first| blocked(&first.to))
            .and_then(|position| waiting.get_mut(position))
        else {
            break;
        };
        let parked = parking_place(&in_the_way.from)?;
        steps.push(MoveStep::Park {
            index: in_the_way.index,
            from: std::mem::replace(&mut in_the_way.from, parked.clone()),
            parked,
        });
    }
    Ok(steps)
}

/// A free name next to `path`.
pub(super) fn parking_place(
    path: &RelativeResourcePath,
) -> Result<RelativeResourcePath, EditError> {
    let pid = std::process::id();
    let sequence = PARKED_COUNTER.fetch_add(1, Ordering::Relaxed);
    // Must NOT start with `.oms-` (reserved host metadata prefix in `oms-platform-fs-safe`).
    let raw = match path.as_str().rsplit_once('/') {
        Some((directory, _)) => format!("{directory}/.hashline-swap-{pid}-{sequence}.tmp"),
        None => format!(".hashline-swap-{pid}-{sequence}.tmp"),
    };
    RelativeResourcePath::parse(&raw).map_err(|err| {
        EditError::apply(format!(
            "failed allocating swap staging path `{raw}`: {err}"
        ))
    })
}
