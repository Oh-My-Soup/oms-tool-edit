//! `oms_sdk::Tool` adapter for `HashlineEditTool` (`tool_id = "edit"`).
//!
//! Mediates 100% of filesystem reads, atomic writes, renames, and deletions strictly
//! through `ctx.host_caps` (`HostCapProxy`) with live fencing epochs.

use crate::engine::{apply_patch_transactional, BrokerFileBackend, PatchExecError, MAX_EDIT_FILE_BYTES};
use crate::store::EditStore;
use async_trait::async_trait;
use oms_contracts::{
    ApprovalSeverity, CapabilityEpoch, CapabilitySpec, ContentBlock, FsConstraints, LeaseEpoch,
    MountMode, PolicyEpoch, ResourceHandleId, SchedulingClass, SpeculationClass, ToolDescriptor,
    ToolInvocation, ToolOutput,
};
use oms_sdk::{SdkError, Tool, ToolExecutionContext};
use serde::Deserialize;
use serde_json::json;

/// Default root handle advertised in `HashlineEditTool::descriptor` and used when omitted.
pub const DEFAULT_ROOT_HANDLE: &str = "workspace";

/// Concise hashline tool instructions surfaced to LLMs via `ToolDescriptor::description`.
pub const HASHLINE_TOOL_DESCRIPTION: &str = "\
Apply surgical, hash-anchored edits to workspace files using the Hashline DSL. \
Each file section starts with `[PATH#TAG]` where `TAG` is the 4-hex snapshot tag from `read_file` \
(or `[PATH#NEW]` to create a new file exclusively). Operations: \
`PUT N.=M:` replace inclusive 1-indexed lines (`N.=N` for one line) with verbatim `+TEXT` rows (lone `+` for blank line, `+-`/`++` for literal leading `-`/`+`); \
`PUT N*:` / `PUT >N*:` replace or insert after multi-line structural block N; \
`PUT <N:` / `PUT >N:` insert before/after line N (`<1` BOF, `>$` EOF); \
`CUT N.=M [@name]` / `CUT N* [@name]` delete & capture into anonymous or named register; \
`PUT <N [@name]` / `PUT >N [@name]` / `PUT N.=M @name` / `PUT N* @name` paste register (no `:` and no body); \
`REM` delete file; `MV DEST` rename/move file.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditToolInput {
    #[serde(default)]
    root_handle: Option<String>,
    patch: String,
}

/// Confined brokered hashline editing tool (`edit`).
#[derive(Debug, Clone)]
pub struct HashlineEditTool {
    store: EditStore,
    default_root_handle: String,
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
            default_root_handle: DEFAULT_ROOT_HANDLE.to_owned(),
        }
    }

    /// Create a `HashlineEditTool` sharing `store` (e.g. with a read observer in `oms-next`).
    #[must_use]
    pub fn with_store(store: EditStore) -> Self {
        Self {
            store,
            default_root_handle: DEFAULT_ROOT_HANDLE.to_owned(),
        }
    }

    /// Override the fallback root handle used when callers omit `root_handle`.
    #[must_use]
    pub fn with_default_root_handle(mut self, handle: impl Into<String>) -> Self {
        self.default_root_handle = handle.into();
        self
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

#[async_trait]
impl Tool for HashlineEditTool {
    fn descriptor(&self) -> ToolDescriptor {
        let root_handle = ResourceHandleId::new(&self.default_root_handle)
            .unwrap_or_else(|_| ResourceHandleId::new(DEFAULT_ROOT_HANDLE).expect("static handle"));
        ToolDescriptor {
            tool_id: "edit".to_owned(),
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
                    "patch": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Hashline patch script with `[PATH#TAG]` sections and `PUT`, `CUT`, `REM`, or `MV` ops."
                    }
                },
                "required": ["patch"]
            }),
            scheduling_class: SchedulingClass::Write,
            conflict_footprint: None,
            approval_severity: ApprovalSeverity::Medium,
            speculation_class: SpeculationClass::None,
            mount_mode: MountMode::TopLevel,
            required_capabilities: vec![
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
            ],
        }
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

        let input: EditToolInput =
            serde_json::from_value(invocation.arguments_json.clone()).map_err(|e| {
                SdkError::InvalidArgument(format!("invalid edit arguments: {e}"))
            })?;

        let raw_handle = input
            .root_handle
            .as_deref()
            .unwrap_or(&self.default_root_handle);
        let root_handle = ResourceHandleId::new(raw_handle)?;
        let (lease_epoch, policy_epoch, capability_epoch) = extract_fencing_epochs(&invocation);

        ctx.progress
            .emit("staging hashline patch via host capability broker", None, None)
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
        );

        match apply_patch_transactional(&input.patch, &backend, &self.store).await {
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
                    .map(|e| e.to_string());

                let files_json: Vec<serde_json::Value> = outcome
                    .files
                    .iter()
                    .map(|f| {
                        json!({
                            "path": f.path,
                            "moved_from": f.moved_from,
                            "created": f.created,
                            "removed": f.removed,
                            "old_tag": f.old_tag,
                            "new_tag": f.new_tag,
                            "warnings": f.warnings,
                        })
                    })
                    .collect();

                let mut details = json!({
                    "files": files_json,
                    "file_count": outcome.files.len(),
                });
                if let Some(pw) = progress_warning {
                    details["progress_warning"] = serde_json::Value::String(pw);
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
