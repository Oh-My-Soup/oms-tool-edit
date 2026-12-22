//! Which version and which lines of a file the author of a patch has seen, and the messages for a
//! patch that relies on others.

use std::collections::BTreeSet;

use super::{push_fmt, usize_to_u32};
use crate::{
    error::{EditError, Rejection},
    hash::{format_hashline_header, split_addressable_file_lines},
    input::PatchSection,
    store::EditStore,
    types::{Cursor, Edit, PasteTarget},
};

/// Maximum unseen lines revealed in a single unseen-line rejection response.
const SEEN_LINE_REVEAL_CAP: usize = 40;

pub(super) fn check_seen_lines_provenance(
    path: &str,
    lf_text: &str,
    actual_tag: &str,
    edits: &[Edit],
    seen: &BTreeSet<u32>,
    store: &EditStore,
) -> Result<(), EditError> {
    let lines = split_addressable_file_lines(lf_text);
    let total = usize_to_u32(lines.len());
    let mut targeted = BTreeSet::new();

    for edit in edits {
        match edit {
            Edit::Delete { anchor, .. }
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
    store.record_snapshot(path, lf_text, Some(reveal_set.clone()));

    let mut msg = format!(
        "Rejected edit to `{path}`: targeted line(s) {:?} were not displayed in prior reads. Inspect the revealed lines below and re-issue your edit with {}:\n{}",
        unseen.iter().take(12).collect::<Vec<_>>(),
        format_hashline_header(path, actual_tag),
        format_hashline_header(path, actual_tag),
    );
    let mut prev: Option<u32> = None;
    for &line_no in &reveal_set {
        if let Some(prev_no) = prev {
            if line_no > prev_no + 1 {
                msg.push_str("\n…");
            }
        }
        let text = lines.get((line_no - 1) as usize).copied().unwrap_or("");
        push_fmt(&mut msg, format_args!("\n{line_no}:{text}"));
        prev = Some(line_no);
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
) -> EditError {
    let current_lines = split_addressable_file_lines(current_lf);
    let total = usize_to_u32(current_lines.len());
    let authored_anchors = section.collect_anchor_lines();

    let previous = store.by_hash(path, expected_tag);
    let other_paths: Vec<String> = store
        .paths_with_hash(expected_tag)
        .into_iter()
        .filter(|other| other != path)
        .collect();
    let recognized_stale =
        previous.is_some() || (other_paths.is_empty() && store.issued_hash(path, expected_tag));

    let mut msg = String::new();
    if !other_paths.is_empty() && previous.is_none() {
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
        let old_lines = split_addressable_file_lines(&prev_snap.text);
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
    store.record_snapshot(path, current_lf, Some(display_lines.clone()));

    msg.push_str(&format_hashline_header(path, actual_tag));
    let mut prev: Option<u32> = None;
    for &line_no in &display_lines {
        if let Some(prev_no) = prev {
            if line_no > prev_no + 1 {
                msg.push_str("\n…");
            }
        }
        let marker = if context_anchors.contains(&line_no) {
            "*"
        } else {
            " "
        };
        let text = current_lines
            .get((line_no - 1) as usize)
            .copied()
            .unwrap_or("");
        push_fmt(&mut msg, format_args!("\n{marker}{line_no}:{text}"));
        prev = Some(line_no);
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
                best = Some((dist, usize_to_u32(idx + 1)));
            }
        }
    }
    best.map(|(_, line_no)| line_no)
}

pub(super) fn carry_seen_lines(
    prior_seen: Option<&BTreeSet<u32>>,
    newly_shown: &BTreeSet<u32>,
    new_lf: &str,
) -> Option<BTreeSet<u32>> {
    let total = usize_to_u32(split_addressable_file_lines(new_lf).len());
    prior_seen.map(|prev| {
        let mut merged: BTreeSet<u32> = prev
            .iter()
            .copied()
            .filter(|&line_no| line_no <= total)
            .collect();
        merged.extend(newly_shown.iter().copied());
        merged
    })
}
