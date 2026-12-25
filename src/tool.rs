//! `oms_sdk::Tool` adapter for `HashlineEditTool` (`tool_id = "edit"`).
//!
//! Mediates 100% of filesystem reads, atomic writes, renames, and deletions strictly
//! through `ctx.host_caps` (`HostCapProxy`) with live fencing epochs.
//!
//! Preserves 100% backwards compatibility with Wave 1 `{ "patch": "..." }` invocations while
//! supporting Wave 2 alternate edit modes (`hashline`, `replace`, `patch`, `sloppy`, `magic`),
//! structured [`crate::diff::EditDiffPreview`] dry-run/post-commit previews, deterministic
//! `auto_repair`, and structured `.ipynb` `notebook_edit` operations.

use async_trait::async_trait;
use oms_contracts::{
    ApprovalSeverity, CapabilityEpoch, CapabilitySpec, ConflictFootprint, ContentBlock,
    FsConstraints, LeaseEpoch, MountMode, PolicyEpoch, ResourceHandleId, SchedulingClass,
    SpeculationClass, ToolDescriptor, ToolInvocation, ToolOutput,
};
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use serde::Deserialize;
use serde_json::json;

use crate::{
    diff::EditDiffPreviewOptions,
    engine::{
        BrokerFileBackend, EditInput, MAX_EDIT_FILE_BYTES, PatchExecError,
        apply_edit_transactional, apply_patch_transactional, preview_edit_with_meta,
    },
    modes::{DEFAULT_FUZZY_THRESHOLD, EditMode, EditOptions, ReplaceEdit, ReplaceRequest},
    notebook::NotebookCellEditOp,
    store::EditStore,
};

/// Canonical tool identifier for the hashline editor.
pub const EDIT_TOOL_ID: &str = "edit";

/// Default root handle advertised in `HashlineEditTool::descriptor` and used when omitted.
pub(crate) const DEFAULT_ROOT_HANDLE: &str = "workspace";

/// Concise tool instructions surfaced to LLMs via `ToolDescriptor::description`.
const HASHLINE_TOOL_DESCRIPTION: &str = "\
Apply surgical, brokered atomic edits to workspace files. Default mode (`hashline`) uses the Hashline DSL: \
each file section starts with `[PATH#TAG]` (4-hex snapshot tag from `read_file`, or `[PATH#NEW]` to create exclusively) \
with `PUT N.=M:`, `PUT N*:`, `PUT >N*:`, `PUT <N:`, `PUT >N:`, `PUT <1:`, `PUT >$:`, `CUT`, `REM`, `MV`. \
Optional Wave 2 modes via `mode`: `replace` (exact/fuzzy unique `old_string`/`new_string` or `edits`), \
`patch` (unified diff / `*** Begin Patch` multi-file hunks), `sloppy` (`@@:open`/`@@:find`/`@@:rep`), \
and `magic` (auto-detecting format). Also supports `auto_repair`, `preview_only`, and `.ipynb` `notebook_edit`.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditToolInput {
    #[serde(default)]
    root_handle: Option<String>,
    #[serde(default)]
    mode: Option<EditMode>,
    #[serde(default)]
    patch: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    old_string: Option<String>,
    #[serde(default)]
    new_string: Option<String>,
    #[serde(default)]
    replace_all: bool,
    #[serde(default)]
    edits: Option<Vec<ReplaceEdit>>,
    #[serde(default)]
    allow_fuzzy: Option<bool>,
    #[serde(default)]
    fuzzy_threshold: Option<f64>,
    #[serde(default)]
    auto_repair: bool,
    #[serde(default)]
    preview_only: bool,
    #[serde(default)]
    notebook_edit: Option<NotebookCellEditOp>,
}

/// Confined brokered multi-mode editing tool (`edit`), defaulting to Hashline.
#[derive(Debug, Clone)]
pub struct HashlineEditTool {
    store: EditStore,
}

impl Default for HashlineEditTool {
    fn default() -> Self {
        Self::new()
    }
}

impl HashlineEditTool {
    /// Create a new `HashlineEditTool` with its own session-scoped [`EditStore`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            store: EditStore::new(),
        }
    }

    /// Create a `HashlineEditTool` sharing `store` (e.g. with a read observer in `oms-next`).
    #[must_use]
    pub fn with_store(store: EditStore) -> Self {
        Self { store }
    }

    /// Borrow the underlying [`EditStore`].
    #[must_use]
    pub fn store(&self) -> &EditStore {
        &self.store
    }
}

fn extract_fencing_epochs(
    invocation: &ToolInvocation,
) -> (LeaseEpoch, PolicyEpoch, CapabilityEpoch) {
    match &invocation.binding {
        Some(binding) => (
            binding.lease_epoch,
            binding.policy_epoch,
            binding.capability_epoch,
        ),
        None => (
            LeaseEpoch::initial(),
            PolicyEpoch::initial(),
            CapabilityEpoch::initial(),
        ),
    }
}

#[expect(
    clippy::expect_used,
    reason = "DEFAULT_ROOT_HANDLE is a constant valid handle id"
)]
fn default_root_handle() -> ResourceHandleId {
    ResourceHandleId::new(DEFAULT_ROOT_HANDLE).expect("static handle")
}

fn edit_capabilities(root_handle: ResourceHandleId) -> Vec<CapabilitySpec> {
    vec![
        CapabilitySpec::FsRead {
            root_handle: root_handle.clone(),
            subpath: None,
            constraints: FsConstraints {
                max_read_bytes: Some(MAX_EDIT_FILE_BYTES as u64),
                allow_list_dir: false,
                allow_subdirectories: true,
                allowed_extensions: Vec::new(),
            },
        },
        CapabilitySpec::FsWrite {
            root_handle,
            subpath: None,
            max_write_bytes: Some(MAX_EDIT_FILE_BYTES as u64),
        },
    ]
}

fn workspace_write_footprint(root_handle: ResourceHandleId) -> ConflictFootprint {
    ConflictFootprint {
        read_resources: vec![root_handle.clone()],
        write_resources: vec![root_handle],
        ..ConflictFootprint::default()
    }
}

fn resolve_tool_request(input: EditToolInput) -> Result<(EditInput, EditOptions, bool), SdkError> {
    let allow_fuzzy = input.allow_fuzzy.unwrap_or(true);
    let fuzzy_threshold = input.fuzzy_threshold.unwrap_or(DEFAULT_FUZZY_THRESHOLD);

    if let Some(op) = input.notebook_edit {
        if input.mode.is_some()
            || input.patch.is_some()
            || input.old_string.is_some()
            || input.new_string.is_some()
            || input.edits.is_some()
            || input.replace_all
            || input.allow_fuzzy.is_some()
            || input.fuzzy_threshold.is_some()
            || input.auto_repair
        {
            return Err(SdkError::InvalidArgument(
                "invalid edit arguments: `notebook_edit` cannot be combined with `mode`, `patch`, `old_string`/`new_string`/`edits`, `replace_all`, `allow_fuzzy`, `fuzzy_threshold`, or `auto_repair`"
                    .into(),
            ));
        }
        let path = input
            .path
            .filter(|val| !val.trim().is_empty())
            .ok_or_else(|| {
                SdkError::InvalidArgument(
                    "invalid edit arguments: `notebook_edit` requires `path`".into(),
                )
            })?;
        let options = EditOptions {
            mode: EditMode::Notebook,
            allow_fuzzy,
            fuzzy_threshold,
            auto_repair: input.auto_repair,
            diff_preview: EditDiffPreviewOptions::default(),
        };
        return Ok((
            EditInput::NotebookCell { path, op },
            options,
            input.preview_only,
        ));
    }

    let has_replace_fields = input.old_string.is_some()
        || input.new_string.is_some()
        || input.edits.is_some()
        || input.replace_all;
    if has_replace_fields {
        if input.patch.is_some() {
            return Err(SdkError::InvalidArgument(
                "invalid edit arguments: `patch` cannot be combined with `old_string`, `new_string`, `edits`, or `replace_all`"
                    .into(),
            ));
        }
        if input.edits.is_some()
            && (input.old_string.is_some() || input.new_string.is_some() || input.replace_all)
        {
            return Err(SdkError::InvalidArgument(
                "invalid edit arguments: `edits` cannot be combined with `old_string`, `new_string`, or `replace_all`"
                    .into(),
            ));
        }
        let mode = input.mode.unwrap_or(EditMode::Replace);
        if !matches!(mode, EditMode::Replace | EditMode::Magic) {
            return Err(SdkError::InvalidArgument(format!(
                "invalid edit arguments: `old_string`/`edits` cannot be combined with mode `{}`",
                mode.as_str()
            )));
        }
        let path = input
            .path
            .filter(|val| !val.trim().is_empty())
            .ok_or_else(|| {
                SdkError::InvalidArgument(
                    "invalid edit arguments: `replace` mode requires `path`".into(),
                )
            })?;
        let edits = if let Some(batch) = input.edits {
            batch
        } else if let (Some(old_string), Some(new_string)) = (input.old_string, input.new_string) {
            vec![ReplaceEdit {
                old_string,
                new_string,
                replace_all: input.replace_all,
            }]
        } else {
            return Err(SdkError::InvalidArgument(
                "invalid edit arguments: provide both `old_string` and `new_string`, or `edits`"
                    .into(),
            ));
        };
        let options = EditOptions {
            mode: EditMode::Replace,
            allow_fuzzy,
            fuzzy_threshold,
            auto_repair: input.auto_repair,
            diff_preview: EditDiffPreviewOptions::default(),
        };
        return Ok((
            EditInput::Replace(ReplaceRequest {
                path,
                edits,
                allow_fuzzy,
                fuzzy_threshold,
            }),
            options,
            input.preview_only,
        ));
    }

    let patch = input.patch.ok_or_else(|| {
        SdkError::InvalidArgument(
            "invalid edit arguments: provide `patch`, `old_string`/`new_string`, `edits`, or `notebook_edit`"
                .into(),
        )
    })?;
    let mode = input.mode.unwrap_or(EditMode::Hashline);
    if mode == EditMode::Notebook {
        return Err(SdkError::InvalidArgument(
            "invalid edit arguments: `mode: \"notebook\"` cannot be used with `patch`; provide `notebook_edit` and `path` instead"
                .into(),
        ));
    }
    let options = EditOptions {
        mode,
        allow_fuzzy,
        fuzzy_threshold,
        auto_repair: input.auto_repair,
        diff_preview: EditDiffPreviewOptions::default(),
    };
    Ok((
        EditInput::Script {
            content: patch,
            default_path: input.path,
        },
        options,
        input.preview_only,
    ))
}

#[async_trait]
impl Tool for HashlineEditTool {
    fn descriptor(&self) -> ToolDescriptor {
        let root_handle = default_root_handle();
        ToolDescriptor {
            tool_id: EDIT_TOOL_ID.to_owned(),
            description: HASHLINE_TOOL_DESCRIPTION.to_owned(),
            input_schema_json: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "root_handle": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Opaque host-authorized workspace root handle (defaults to \"workspace\")."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["hashline", "replace", "patch", "sloppy", "magic"],
                        "description": "Edit mode (defaults to \"hashline\")."
                    },
                    "patch": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Patch script for hashline, unified/apply_patch, sloppy, replace, or magic modes."
                    },
                    "path": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Relative target path for replace, single-file sloppy, or notebook_edit operations."
                    },
                    "old_string": {
                        "type": "string",
                        "description": "Target snippet to replace in `replace` mode."
                    },
                    "new_string": {
                        "type": "string",
                        "description": "Replacement text in `replace` mode."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace all exact occurrences in `replace` mode."
                    },
                    "edits": {
                        "type": "array",
                        "description": "Batch of `{old_string, new_string, replace_all?}` replacements."
                    },
                    "allow_fuzzy": {
                        "type": "boolean",
                        "description": "Allow bounded fuzzy matching in `replace`/`patch` modes (default true)."
                    },
                    "fuzzy_threshold": {
                        "type": "number",
                        "minimum": 0.5,
                        "maximum": 1.0,
                        "description": "Minimum Levenshtein similarity threshold for fuzzy matches (default 0.95)."
                    },
                    "auto_repair": {
                        "type": "boolean",
                        "description": "Enable bounded deterministic anchor/whitespace auto-repair when unambiguous."
                    },
                    "preview_only": {
                        "type": "boolean",
                        "description": "Dry-run mode: compute structured diff previews without writing to disk."
                    },
                    "notebook_edit": {
                        "type": "object",
                        "description": "Structured `.ipynb` cell edit (`replace`, `insert`, or `delete`)."
                    }
                }
            }),
            scheduling_class: SchedulingClass::Write,
            conflict_footprint: Some(workspace_write_footprint(root_handle.clone())),
            approval_severity: ApprovalSeverity::Medium,
            speculation_class: SpeculationClass::None,
            mount_mode: MountMode::TopLevel,
            required_capabilities: edit_capabilities(root_handle),
        }
    }

    fn invocation_capabilities(
        &self,
        arguments: &serde_json::Value,
    ) -> Result<Vec<CapabilitySpec>, SdkError> {
        let handle = match arguments
            .get("root_handle")
            .and_then(serde_json::Value::as_str)
        {
            Some(raw) => ResourceHandleId::new(raw)?,
            None => default_root_handle(),
        };
        Ok(edit_capabilities(handle))
    }

    fn invocation_footprint(&self, arguments: &serde_json::Value) -> Option<ConflictFootprint> {
        let handle = arguments
            .get("root_handle")
            .and_then(serde_json::Value::as_str)
            .and_then(|raw| ResourceHandleId::new(raw).ok())
            .unwrap_or_else(default_root_handle);
        Some(workspace_write_footprint(handle))
    }

    async fn execute(
        &self,
        invocation: ToolInvocation,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, SdkError> {
        if ctx.cancel.is_cancelled() {
            return Err(SdkError::Cancelled(
                "edit cancelled before execution".into(),
            ));
        }

        let raw_input: EditToolInput = serde_json::from_value(invocation.arguments_json.clone())
            .map_err(|err| SdkError::InvalidArgument(format!("invalid edit arguments: {err}")))?;

        let root_handle = match raw_input.root_handle.as_deref() {
            Some(raw) => ResourceHandleId::new(raw)?,
            None => default_root_handle(),
        };
        let is_plain_wave1_hashline = raw_input.mode.is_none()
            && raw_input.patch.is_some()
            && raw_input.path.is_none()
            && raw_input.old_string.is_none()
            && raw_input.new_string.is_none()
            && raw_input.edits.is_none()
            && raw_input.notebook_edit.is_none()
            && !raw_input.auto_repair
            && !raw_input.preview_only;

        let (edit_input, options, preview_only) = resolve_tool_request(raw_input)?;
        let (lease_epoch, policy_epoch, capability_epoch) = extract_fencing_epochs(&invocation);

        ctx.progress
            .emit("staging edit via host capability broker", None, None)
            .await?;

        if ctx.cancel.is_cancelled() {
            return Err(SdkError::Cancelled(
                "edit cancelled before broker host calls".into(),
            ));
        }

        let backend = BrokerFileBackend::new(
            ctx.host_caps,
            root_handle,
            lease_epoch,
            policy_epoch,
            capability_epoch,
            ctx.cancel,
        );

        if preview_only {
            return match preview_edit_with_meta(&edit_input, &options, &backend, &self.store).await
            {
                Ok(preview_outcome) => {
                    let rendered = preview_outcome
                        .diff_previews
                        .iter()
                        .map(|preview| preview.rendered_unified.as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let mut details = json!({
                        "preview_only": true,
                        "mode": preview_outcome.resolved_mode.as_str(),
                        "diff_previews": preview_outcome.diff_previews,
                    });
                    if !preview_outcome.repair_notes.is_empty() {
                        if let Some(map) = details.as_object_mut() {
                            map.insert(
                                "repair_notes".to_owned(),
                                json!(preview_outcome.repair_notes),
                            );
                        }
                    }
                    Ok(ToolOutput {
                        content_blocks: vec![ContentBlock::Text { text: rendered }],
                        details_json: details,
                        is_error: false,
                        artifacts: Vec::new(),
                    })
                }
                Err(PatchExecError::Security(sdk_err)) => Err(sdk_err),
                Err(PatchExecError::Edit(edit_err)) => Ok(ToolOutput {
                    content_blocks: vec![ContentBlock::Text {
                        text: edit_err.message.clone(),
                    }],
                    details_json: json!({
                        "error_kind": format!("{:?}", edit_err.kind),
                        "error": edit_err.message,
                    }),
                    is_error: true,
                    artifacts: Vec::new(),
                }),
            };
        }

        let outcome_result = if is_plain_wave1_hashline {
            if let EditInput::Script { ref content, .. } = edit_input {
                apply_patch_transactional(content, &backend, &self.store).await
            } else {
                apply_edit_transactional(&edit_input, &options, &backend, &self.store).await
            }
        } else {
            apply_edit_transactional(&edit_input, &options, &backend, &self.store).await
        };

        match outcome_result {
            Ok(outcome) => {
                // Post-commit progress notifications are best-effort: never convert an already
                // committed edit into a tool error if the progress sink closed!
                let progress_warning = ctx
                    .progress
                    .emit(
                        format!("committed {} file(s)", outcome.files.len()),
                        Some(outcome.files.len() as u64),
                        Some(outcome.files.len() as u64),
                    )
                    .await
                    .err()
                    .map(|err| err.to_string());

                let files_json: Vec<serde_json::Value> = outcome
                    .files
                    .iter()
                    .map(|file| {
                        json!({
                            "path": file.path,
                            "moved_from": file.moved_from,
                            "created": file.created,
                            "removed": file.removed,
                            "old_tag": file.old_tag,
                            "new_tag": file.new_tag,
                            // Part of the output format. An edit either applies or is refused.
                            "warnings": [],
                        })
                    })
                    .collect();

                let mut details = json!({
                    "files": files_json,
                    "file_count": outcome.files.len(),
                    "mode": outcome.resolved_mode().as_str(),
                    "diff_previews": outcome.diff_previews(),
                });
                if !outcome.repair_notes().is_empty() {
                    if let Some(map) = details.as_object_mut() {
                        map.insert("repair_notes".to_owned(), json!(outcome.repair_notes()));
                    }
                }
                if let Some(warning) = progress_warning {
                    if let Some(map) = details.as_object_mut() {
                        map.insert(
                            "progress_warning".to_owned(),
                            serde_json::Value::String(warning),
                        );
                    }
                }

                Ok(ToolOutput {
                    content_blocks: vec![ContentBlock::Text {
                        text: outcome.rendered_summary,
                    }],
                    details_json: details,
                    is_error: false,
                    artifacts: Vec::new(),
                })
            }
            Err(PatchExecError::Security(sdk_err)) => Err(sdk_err),
            Err(PatchExecError::Edit(edit_err)) => Ok(ToolOutput {
                content_blocks: vec![ContentBlock::Text {
                    text: edit_err.message.clone(),
                }],
                details_json: json!({
                    "error_kind": format!("{:?}", edit_err.kind),
                    "error": edit_err.message,
                }),
                is_error: true,
                artifacts: Vec::new(),
            }),
        }
    }
}
