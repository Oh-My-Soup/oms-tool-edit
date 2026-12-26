//! Structured Jupyter Notebook (`.ipynb`) cell editing (`edit_notebook_cell`).
//!
//! Supports replacing, inserting, and deleting `code`, `markdown`, and `raw` cells by 0-based
//! index or cell ID while preserving top-level notebook metadata, cell metadata, execution
//! state/outputs, nbformat 4.5 cell IDs, and deterministic 1-space JSON formatting.

use std::{collections::HashSet, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    diff::{EditDiffPreview, EditDiffPreviewOptions, build_edit_diff_preview},
    engine::MAX_EDIT_FILE_BYTES,
    error::{EditError, Rejection},
    hash::xxh32,
    text::{normalize_to_lf_with_map, push_fmt, restore_lines_preserving_endings, strip_bom},
};

/// Maximum number of cells permitted in one edited notebook.
pub const MAX_NOTEBOOK_CELLS: usize = 10_000;

/// Maximum cell ID length defined by nbformat 4.5 (`1..=64`).
const MAX_CELL_ID_LEN: usize = 64;

/// Cell kind in a Jupyter `.ipynb` document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotebookCellType {
    Code,
    Markdown,
    Raw,
}

impl NotebookCellType {
    /// Canonical nbformat `cell_type` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Markdown => "markdown",
            Self::Raw => "raw",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "code" => Some(Self::Code),
            "markdown" => Some(Self::Markdown),
            "raw" => Some(Self::Raw),
            _ => None,
        }
    }
}

/// Identifies a target cell inside a notebook either by 0-based index or by cell `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CellSelector {
    Index(usize),
    Id(String),
}

/// Structured `.ipynb` cell edit operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum NotebookCellEditOp {
    /// Replace the source (and optionally cell type) of an existing cell.
    Replace {
        selector: CellSelector,
        source: String,
        #[serde(default)]
        cell_type: Option<NotebookCellType>,
    },
    /// Insert a new cell at `index`, immediately after `after_id`, or at the end if both are `None`.
    Insert {
        #[serde(default)]
        index: Option<usize>,
        #[serde(default)]
        after_id: Option<String>,
        cell_type: NotebookCellType,
        source: String,
        #[serde(default)]
        cell_id: Option<String>,
    },
    /// Delete an existing cell selected by index or cell ID.
    Delete { selector: CellSelector },
}

/// Outcome of a structured [`edit_notebook_cell`] transformation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookCellEditResult {
    pub json: String,
    pub cell_count: usize,
    pub affected_index: usize,
    pub affected_cell_id: Option<String>,
    pub diff_preview: EditDiffPreview,
}

/// Return `true` when `path` has a `.ipynb` extension (case-insensitive).
#[must_use]
pub fn is_notebook_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ipynb"))
}

/// Split cell source text into nbformat `source` line arrays (each line keeps its trailing `\n`).
#[must_use]
pub fn split_notebook_source(source: &str) -> Vec<String> {
    if source.is_empty() {
        Vec::new()
    } else {
        source.split_inclusive('\n').map(str::to_owned).collect()
    }
}

/// Join an nbformat `source` field (`string` or `string[]`) into a single LF string.
pub fn join_notebook_source(source: &Value) -> Result<String, EditError> {
    match source {
        Value::String(text) => Ok(text.clone()),
        Value::Array(items) => {
            let mut joined = String::new();
            for item in items {
                let Some(part) = item.as_str() else {
                    return Err(EditError::rejected(
                        Rejection::InvalidNotebook,
                        "Notebook cell `source` array contains a non-string entry.",
                    ));
                };
                joined.push_str(part);
            }
            Ok(joined)
        }
        Value::Null => Ok(String::new()),
        _ => Err(EditError::rejected(
            Rejection::InvalidNotebook,
            "Notebook cell `source` must be a string or array of strings.",
        )),
    }
}

/// Apply one structured [`NotebookCellEditOp`] (replace, insert, or delete) to a `.ipynb`
/// document while preserving top-level metadata, cell metadata, execution outputs, and
/// deterministic atomic JSON formatting.
pub fn edit_notebook_cell(
    path: &str,
    original_json: &str,
    op: &NotebookCellEditOp,
) -> Result<NotebookCellEditResult, EditError> {
    let stripped = strip_bom(original_json);
    let (old_lf, endings) = normalize_to_lf_with_map(stripped.text);
    let had_trailing_nl = old_lf.ends_with('\n');
    let mut root: Value = serde_json::from_str(stripped.text).map_err(|err| {
        EditError::rejected(
            Rejection::InvalidNotebook,
            format!("Invalid JSON in notebook `{path}`: {err}"),
        )
    })?;

    let root_obj = root.as_object_mut().ok_or_else(|| {
        EditError::rejected(
            Rejection::InvalidNotebook,
            format!("Invalid notebook structure in `{path}`: top-level JSON must be an object."),
        )
    })?;

    let needs_cell_ids = root_obj.get("nbformat").and_then(Value::as_u64) == Some(4)
        && root_obj
            .get("nbformat_minor")
            .and_then(Value::as_u64)
            .is_some_and(|minor| minor >= 5);

    let cells = root_obj
        .get_mut("cells")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| {
            EditError::rejected(
                Rejection::InvalidNotebook,
                format!("Invalid notebook structure in `{path}`: missing `cells` array."),
            )
        })?;

    validate_cells_array(cells, path)?;
    if cells.len() > MAX_NOTEBOOK_CELLS {
        return Err(EditError::rejected(
            Rejection::InvalidNotebook,
            format!(
                "Notebook `{path}` has {} cells (maximum supported is {MAX_NOTEBOOK_CELLS}).",
                cells.len()
            ),
        ));
    }

    let (affected_index, affected_cell_id) = match op {
        NotebookCellEditOp::Replace {
            selector,
            source,
            cell_type,
        } => {
            let idx = resolve_cell_selector(cells, selector, path)?;
            let Some(cell_obj) = cells.get_mut(idx).and_then(Value::as_object_mut) else {
                return Err(EditError::rejected(
                    Rejection::InvalidNotebook,
                    format!("Cell {idx} in `{path}` is not a JSON object."),
                ));
            };

            let prev_type = cell_obj
                .get("cell_type")
                .and_then(Value::as_str)
                .and_then(NotebookCellType::parse)
                .ok_or_else(|| {
                    EditError::rejected(
                        Rejection::InvalidNotebook,
                        format!("Cell {idx} in `{path}` has invalid `cell_type`."),
                    )
                })?;
            let prev_source = cell_obj
                .get("source")
                .map(join_notebook_source)
                .transpose()?
                .unwrap_or_default();
            let next_type = cell_type.unwrap_or(prev_type);

            if prev_type == next_type && prev_source == *source {
                return Err(EditError::rejected(
                    Rejection::NoChange,
                    format!(
                        "Replacing cell {idx} in `{path}` produced no change (source and cell_type are identical)."
                    ),
                ));
            }

            cell_obj.insert(
                "cell_type".to_owned(),
                Value::String(next_type.as_str().to_owned()),
            );
            cell_obj.insert(
                "source".to_owned(),
                Value::Array(
                    split_notebook_source(source)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ),
            );
            if next_type == NotebookCellType::Code {
                if !cell_obj.contains_key("execution_count") {
                    cell_obj.insert("execution_count".to_owned(), Value::Null);
                }
                if !cell_obj.contains_key("outputs") {
                    cell_obj.insert("outputs".to_owned(), Value::Array(Vec::new()));
                }
            } else {
                cell_obj.remove("execution_count");
                cell_obj.remove("outputs");
            }
            let cell_id = cell_obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            (idx, cell_id)
        }
        NotebookCellEditOp::Insert {
            index,
            after_id,
            cell_type,
            source,
            cell_id,
        } => {
            if cells.len() >= MAX_NOTEBOOK_CELLS {
                return Err(EditError::rejected(
                    Rejection::InvalidNotebook,
                    format!(
                        "Cannot insert into `{path}`: notebook already has {MAX_NOTEBOOK_CELLS} cells."
                    ),
                ));
            }
            if index.is_some() && after_id.is_some() {
                return Err(EditError::rejected(
                    Rejection::InvalidInput,
                    format!(
                        "Notebook insert for `{path}` cannot specify both `index` and `after_id`."
                    ),
                ));
            }
            let insert_at = if let Some(ref anchor_id) = after_id {
                let anchor_idx =
                    resolve_cell_selector(cells, &CellSelector::Id(anchor_id.clone()), path)?;
                anchor_idx.saturating_add(1)
            } else if let Some(explicit_idx) = index {
                if *explicit_idx > cells.len() {
                    return Err(EditError::rejected(
                        Rejection::OutOfRange,
                        format!(
                            "Insert index {explicit_idx} is out of range for `{path}` (notebook has {} cells).",
                            cells.len()
                        ),
                    ));
                }
                *explicit_idx
            } else {
                cells.len()
            };

            let existing_ids: HashSet<String> = cells
                .iter()
                .filter_map(|cell| cell.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();

            let assigned_id = if let Some(ref custom_id) = cell_id {
                validate_cell_id(custom_id, path)?;
                if existing_ids.contains(custom_id) {
                    return Err(EditError::rejected(
                        Rejection::AlreadyExists,
                        format!("Cell ID `{custom_id}` already exists in notebook `{path}`."),
                    ));
                }
                Some(custom_id.clone())
            } else if needs_cell_ids {
                Some(generate_deterministic_cell_id(
                    insert_at,
                    source,
                    &existing_ids,
                ))
            } else {
                None
            };

            let new_cell = build_new_cell(*cell_type, source, assigned_id.as_deref());
            cells.insert(insert_at, new_cell);
            (insert_at, assigned_id)
        }
        NotebookCellEditOp::Delete { selector } => {
            let idx = resolve_cell_selector(cells, selector, path)?;
            let removed = cells.remove(idx);
            let cell_id = removed.get("id").and_then(Value::as_str).map(str::to_owned);
            (idx, cell_id)
        }
    };

    let cell_count = cells.len();
    let rendered_lf_body = stringify_notebook_json(&root);
    let mut rendered_lf = rendered_lf_body.clone();
    if had_trailing_nl {
        rendered_lf.push('\n');
    }
    let owned_lines: Vec<String> = rendered_lf_body.split('\n').map(str::to_owned).collect();
    let origins: Vec<Option<usize>> = vec![None; owned_lines.len()];
    let rendered = restore_lines_preserving_endings(
        &owned_lines,
        &origins,
        had_trailing_nl,
        &endings,
        stripped.had_bom,
    );
    if rendered.len() > MAX_EDIT_FILE_BYTES {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Edited notebook `{path}` ({} bytes) exceeds maximum editable size ({MAX_EDIT_FILE_BYTES} bytes).",
                rendered.len()
            ),
        ));
    }

    let diff_preview = build_edit_diff_preview(
        path,
        path,
        &old_lf,
        &rendered_lf,
        &EditDiffPreviewOptions {
            include_enclosing_header: false,
            ..EditDiffPreviewOptions::default()
        },
    );

    Ok(NotebookCellEditResult {
        json: rendered,
        cell_count,
        affected_index,
        affected_cell_id,
        diff_preview,
    })
}

fn validate_cells_array(cells: &[Value], path: &str) -> Result<(), EditError> {
    for (idx, cell) in cells.iter().enumerate() {
        let valid = cell
            .as_object()
            .and_then(|obj| obj.get("cell_type"))
            .and_then(Value::as_str)
            .and_then(NotebookCellType::parse)
            .is_some();
        if !valid {
            return Err(EditError::rejected(
                Rejection::InvalidNotebook,
                format!("Invalid notebook cell at index {idx} in `{path}`."),
            ));
        }
    }
    Ok(())
}

fn resolve_cell_selector(
    cells: &[Value],
    selector: &CellSelector,
    path: &str,
) -> Result<usize, EditError> {
    match selector {
        CellSelector::Index(idx) => {
            if *idx >= cells.len() {
                return Err(EditError::rejected(
                    Rejection::OutOfRange,
                    format!(
                        "Cell index {idx} is out of range for `{path}` (notebook has {} cells).",
                        cells.len()
                    ),
                ));
            }
            Ok(*idx)
        }
        CellSelector::Id(target_id) => {
            if target_id.trim().is_empty() {
                return Err(EditError::rejected(
                    Rejection::InvalidInput,
                    format!("Cell ID selector for `{path}` must not be empty."),
                ));
            }
            let matches: Vec<usize> = cells
                .iter()
                .enumerate()
                .filter_map(|(idx, cell)| {
                    (cell.get("id").and_then(Value::as_str) == Some(target_id.as_str()))
                        .then_some(idx)
                })
                .collect();
            match matches.as_slice() {
                [] => Err(EditError::rejected(
                    Rejection::NoMatch,
                    format!("Cell ID `{target_id}` not found in notebook `{path}`."),
                )),
                [only] => Ok(*only),
                many => Err(EditError::rejected(
                    Rejection::AmbiguousMatch,
                    format!(
                        "Ambiguous cell ID `{target_id}` in `{path}`: matched {} cells (indices {:?}).",
                        many.len(),
                        many
                    ),
                )),
            }
        }
    }
}

fn validate_cell_id(id: &str, path: &str) -> Result<(), EditError> {
    let valid = !id.is_empty()
        && id.len() <= MAX_CELL_ID_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if !valid {
        return Err(EditError::rejected(
            Rejection::InvalidInput,
            format!(
                "Invalid nbformat cell ID `{id}` for `{path}` (expected 1..={MAX_CELL_ID_LEN} ASCII alphanumeric/`-`/`_` characters)."
            ),
        ));
    }
    Ok(())
}

fn generate_deterministic_cell_id(
    insert_at: usize,
    source: &str,
    existing_ids: &HashSet<String>,
) -> String {
    let seed = u32::try_from(insert_at).unwrap_or(0);
    for attempt in 0u32..10_000 {
        let digest = xxh32(
            source.as_bytes(),
            seed.wrapping_add(attempt.wrapping_mul(31)),
        );
        let candidate = format!("cell-{digest:08x}");
        if !existing_ids.contains(&candidate) {
            return candidate;
        }
    }
    format!("cell-{}", existing_ids.len())
}

fn build_new_cell(cell_type: NotebookCellType, source: &str, cell_id: Option<&str>) -> Value {
    let mut cell = Map::new();
    cell.insert(
        "cell_type".to_owned(),
        Value::String(cell_type.as_str().to_owned()),
    );
    if cell_type == NotebookCellType::Code {
        cell.insert("execution_count".to_owned(), Value::Null);
    }
    if let Some(id) = cell_id {
        cell.insert("id".to_owned(), Value::String(id.to_owned()));
    }
    cell.insert("metadata".to_owned(), Value::Object(Map::new()));
    if cell_type == NotebookCellType::Code {
        cell.insert("outputs".to_owned(), Value::Array(Vec::new()));
    }
    cell.insert(
        "source".to_owned(),
        Value::Array(
            split_notebook_source(source)
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    Value::Object(cell)
}

/// Deterministic 1-space-indented JSON serialization matching Jupyter `.ipynb` conventions.
#[must_use]
pub fn stringify_notebook_json(value: &Value) -> String {
    let mut out = String::new();
    write_json_indented(&mut out, value, 0);
    out
}

fn write_json_indented(out: &mut String, value: &Value, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(num) => push_fmt(out, format_args!("{num}")),
        Value::String(text) => write_json_string(out, text),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            let child_depth = depth.saturating_add(1);
            for (idx, item) in items.iter().enumerate() {
                push_spaces(out, child_depth);
                write_json_indented(out, item, child_depth);
                if idx.saturating_add(1) < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_spaces(out, depth);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            let child_depth = depth.saturating_add(1);
            for (idx, (key, val)) in map.iter().enumerate() {
                push_spaces(out, child_depth);
                write_json_string(out, key);
                out.push_str(": ");
                write_json_indented(out, val, child_depth);
                if idx.saturating_add(1) < map.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_spaces(out, depth);
            out.push('}');
        }
    }
}

fn push_spaces(out: &mut String, count: usize) {
    for _ in 0..count {
        out.push(' ');
    }
}

fn write_json_string(out: &mut String, text: &str) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0000}'..='\u{001F}' => push_fmt(out, format_args!("\\u{:04x}", u32::from(ch))),
            other => out.push(other),
        }
    }
    out.push('"');
}
