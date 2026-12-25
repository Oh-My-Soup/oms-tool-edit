//! Which version and which lines of a file the author of a patch has seen, and the messages for a
//! patch that relies on others.

use std::collections::BTreeSet;

use super::staging::OriginalFile;
use crate::{
    error::{EditError, Rejection},
    hash::format_hashline_header,
    input::PatchSection,
    listing::{MAX_LISTED_BYTES, push_numbered_lines},
    store::EditStore,
    text::{push_fmt, split_lines},
    types::{BlockResolution, Cursor, Edit, PasteTarget, line_number, saturating_u32},
};

/// Maximum unseen lines revealed in a single unseen-line rejection response.
const SEEN_LINE_REVEAL_CAP: usize = 40;

/// Collect every 1-indexed line targeted by resolved edits and block anchors within `1..=total`.
pub(crate) fn collect_targeted_lines(
    edits: &[Edit],
    resolutions: &[BlockResolution],
    total: u32,
) -> BTreeSet<u32> {
    let mut targeted = BTreeSet::new();

    for resolution in resolutions {
        if resolution.anchor_line >= 1 && resolution.anchor_line <= total {
            targeted.insert(resolution.anchor_line);
        }
    }

    for edit in edits {
        match edit {
            Edit::Delete { anchor }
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
            | Edit::Replace { start, end, .. }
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

    targeted
}

pub(super) fn check_seen_lines_provenance(
    path: &str,
    original: &OriginalFile,
    edits: &[Edit],
    resolutions: &[BlockResolution],
    seen: &BTreeSet<u32>,
    store: &EditStore,
    mutate_store: bool,
) -> Result<(), EditError> {
    let lf_text = original.lf_text.as_str();
    let actual_tag = original.tag.as_str();
    let lines = split_lines(lf_text).0;
    let total = saturating_u32(lines.len());
    let targeted = collect_targeted_lines(edits, resolutions, total);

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
    let mut msg = format!(
        "Rejected edit to `{path}`: targeted line(s) {:?} were not displayed in prior reads. Inspect the revealed lines below and re-issue your edit with {}:\n{}",
        unseen.iter().take(12).collect::<Vec<_>>(),
        format_hashline_header(path, actual_tag),
        format_hashline_header(path, actual_tag),
    );
    let mut budget = MAX_LISTED_BYTES;
    let shown = push_numbered_lines(&mut msg, &lines, &reveal_set, |_| "", &mut budget);
    if mutate_store {
        store.record_snapshot(path, lf_text, Some(shown));
    }

    Err(EditError::rejected(Rejection::UnseenLines, msg))
}

pub(super) fn build_tag_mismatch_error(
    section: &PatchSection,
    path: &str,
    current_lf: &str,
    expected_tag: &str,
    actual_tag: &str,
    store: &EditStore,
    mutate_store: bool,
) -> EditError {
    let current_lines = split_lines(current_lf).0;
    let total = saturating_u32(current_lines.len());
    let authored_anchors = section.collect_anchor_lines();

    let previous = store.by_hash(path, expected_tag);
    let already_tracked = store.by_hash(path, actual_tag).is_some();
    let other_paths: Vec<String> = store
        .paths_with_hash(expected_tag)
        .into_iter()
        .filter(|other| other != path)
        .collect();
    let recognized_stale =
        previous.is_some() || (other_paths.is_empty() && store.issued_hash(path, expected_tag));

    // Never disclose an untracked file's real 4-hex tag during a non-mutating dry-run preview:
    // without recording a seen-lines snapshot in `store`, leaking the tag would allow a follow-up
    // real edit to skip seen-lines provenance checks.
    if !mutate_store && !already_tracked {
        let msg = if expected_tag == actual_tag {
            format!(
                "Two versions of `{path}` share this tag; re-read `{path}` or run a non-preview edit to reconcile."
            )
        } else if !other_paths.is_empty() && previous.is_none() {
            format!(
                "Hashline tag mismatch for `{path}`: expected `#{expected_tag}` (which was issued for `{}`). Read `{path}` before editing (dry-run preview does not disclose tags for unread files).",
                other_paths.join("`, `")
            )
        } else if recognized_stale {
            format!(
                "Stale hashline tag for `{path}`: `#{expected_tag}` is outdated. Re-read `{path}` before editing (dry-run preview does not disclose tags for unread files)."
            )
        } else {
            format!(
                "Unknown hashline tag for `{path}`: expected `#{expected_tag}` does not match the current file. Read `{path}` before editing (dry-run preview does not disclose tags for unread files)."
            )
        };
        return EditError::rejected(Rejection::TagMismatch, msg);
    }

    let mut msg = String::new();
    if expected_tag == actual_tag {
        push_fmt(
            &mut msg,
            format_args!(
                "Two versions of `{path}` have the tag `#{actual_tag}`, so this patch can be meant for the other one. Check the lines below, and send it again if it is right for them.\n"
            ),
        );
    } else if !other_paths.is_empty() && previous.is_none() {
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
        let old_lines = split_lines(&prev_snap.text).0;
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
    msg.push_str(&format_hashline_header(path, actual_tag));
    let anchors: BTreeSet<u32> = context_anchors.into_iter().collect();
    let marker = |line_no: u32| {
        if anchors.contains(&line_no) { "*" } else { " " }
    };
    let mut budget = MAX_LISTED_BYTES;
    let shown = push_numbered_lines(
        &mut msg,
        &current_lines,
        &display_lines,
        marker,
        &mut budget,
    );
    if mutate_store {
        store.record_snapshot(path, current_lf, Some(shown));
        if expected_tag == actual_tag {
            store.settle_tag(path, actual_tag, current_lf);
        }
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
                best = Some((dist, line_number(idx)));
            }
        }
    }
    best.map(|(_, line_no)| line_no)
}

/// The lines of the new text that were seen in the old one, where `origins` has the old index of
/// each new line.
pub(super) fn carry_seen_lines(
    prior_seen: &BTreeSet<u32>,
    origins: &[Option<usize>],
) -> BTreeSet<u32> {
    origins
        .iter()
        .enumerate()
        .filter(|(_, origin)| origin.is_some_and(|old| prior_seen.contains(&line_number(old))))
        .map(|(new, _)| line_number(new))
        .collect()
}
