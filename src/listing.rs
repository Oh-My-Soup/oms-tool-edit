//! Numbered lines of a file in messages for the model.

use std::collections::BTreeSet;

use crate::text::push_fmt;

/// Bytes of numbered lines in one message (64 KiB). A single line of a minified file can have
/// megabytes.
pub(crate) const MAX_LISTED_BYTES: usize = 64 * 1024;

/// Append the `wanted` lines (1-indexed) as `N:TEXT`, with `…` where lines are left out.
///
/// Every line begins with what `marker` returns for it. The text and the numbers are taken from
/// `budget`, because a file can have millions of empty lines. Returns the lines that were written,
/// which are all of `wanted` unless the budget ran out.
pub(crate) fn push_numbered_lines(
    out: &mut String,
    lines: &[&str],
    wanted: &BTreeSet<u32>,
    marker: impl Fn(u32) -> &'static str,
    budget: &mut usize,
) -> BTreeSet<u32> {
    let mut shown = BTreeSet::new();
    let mut previous: Option<u32> = None;
    for &number in wanted {
        let Some(text) = number
            .checked_sub(1)
            .and_then(|index| lines.get(index as usize))
        else {
            continue;
        };
        if previous.is_some_and(|previous| number > previous.saturating_add(1)) {
            out.push_str("\n…");
        }
        let start = out.len();
        push_fmt(out, format_args!("\n{}{number}:{text}", marker(number)));
        let Some(left) = budget.checked_sub(out.len().saturating_sub(start)) else {
            out.truncate(start);
            push_fmt(
                out,
                format_args!(
                    "\n… ({} more line(s) from line {number} on are too long to show here; read them from the file)",
                    wanted.range(number..).count()
                ),
            );
            break;
        };
        *budget = left;
        shown.insert(number);
        previous = Some(number);
    }
    shown
}

/// Take `text` from `budget`, cut at the end of a line if it does not fit.
pub(crate) fn clip_lines(mut text: String, budget: &mut usize) -> String {
    if let Some(left) = budget.checked_sub(text.len()) {
        *budget = left;
        return text;
    }
    let fits = text.floor_char_boundary(*budget);
    let end = text
        .get(..fits)
        .and_then(|head| head.rfind('\n'))
        .map_or(0, |newline| newline.saturating_add(1));
    let hidden = text.get(end..).unwrap_or("").lines().count();
    text.truncate(end);
    push_fmt(
        &mut text,
        format_args!("… ({hidden} more line(s) of this diff are not shown)\n"),
    );
    *budget = 0;
    text
}
