//! `oms-tool-edit` — Pure-Rust, zero-unsafe Hashline anchored code editing tool (`edit`)
//! for OMS v2 (`oms-next`).
//!
//! # Security Architecture
//! - `#![forbid(unsafe_code)]`
//! - Never opens host files directly: every read, atomic write, rename, and deletion is
//!   mediated through [`oms_sdk::HostCapProxy`] with live fencing epochs.
//! - Multi-file transactional staging: every section is parsed, path-validated, tag-verified,
//!   block-resolved, clipboard-resolved, and boundary-checked in memory before any mutation is
//!   committed.

#![forbid(unsafe_code)]

pub mod apply;
pub mod block;
pub mod clipboard;
pub mod diff;
pub mod engine;
pub mod error;
pub mod hash;
pub mod input;
pub mod parser;
pub mod store;
pub mod text;
pub mod tokenizer;
pub mod tool;
pub mod types;

use std::sync::Arc;

pub use apply::{DetailedApplyResult, apply_edits, apply_edits_detailed};
pub use block::{resolve_block_at, resolve_block_edits};
pub use diff::{format_updated_hunks, unified_diff};
pub use engine::{
    BackendError, BrokerFileBackend, FileBackend, FileOutcome, MAX_EDIT_FILE_BYTES, PatchExecError,
    PatchOutcome, apply_patch_transactional,
};
pub use error::{EditError, Rejection};
pub use hash::{
    FILE_HASH_LENGTH, NEW_FILE_TAG, Xxh32, file_hash, format_hashline_header, format_numbered_line,
    format_numbered_lines, is_snapshot_tag, payload_hash, split_addressable_file_lines, xxh32,
    xxh64,
};
pub use input::{Patch, PatchSection, SectionTag, parse_patch};
use oms_contracts::{ContractSlot, TrustClass};
use oms_sdk::{RpcToolServer, default_handshake_info};
use oms_wire::{WireLimits, proto::HandshakeInfo};
pub use store::{
    Clipboard, DEFAULT_MAX_PATHS, DEFAULT_MAX_TOTAL_BYTES, DEFAULT_MAX_VERSIONS_PER_PATH,
    EditStore, MAX_SNAPSHOT_FILE_BYTES, NOOP_HARD_LIMIT, Snapshot,
};
pub use text::{
    BomStrip, LineEnding, LineEndingMap, detect_line_ending, normalize_to_lf,
    normalize_to_lf_with_map, restore_lines_preserving_endings, restore_text, strip_bom,
};
pub use tool::{DEFAULT_ROOT_HANDLE, EDIT_TOOL_ID, HASHLINE_TOOL_DESCRIPTION, HashlineEditTool};
pub use types::{
    Anchor, ApplyResult, BlockMode, BlockOpKind, BlockResolution, BlockSpan, Cursor, Edit, FileOp,
    PasteTarget,
};

/// Canonical OMS module identifier advertised in `oms-module.toml` and RPC `Hello`.
pub const MODULE_ID: &str = "oms/tool-edit";

/// Canonical OMS publisher identifier advertised in `oms-module.toml`.
pub const PUBLISHER_ID: &str = "oms-dev";

/// Semantic package version of `oms-tool-edit`.
pub const MODULE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Embedded `oms-module.toml` manifest for this tool module.
#[must_use]
pub fn module_manifest_toml() -> &'static str {
    include_str!("../oms-module.toml")
}

/// Build the RPC [`HandshakeInfo`] advertised by `oms-tool-edit`.
#[must_use]
pub fn handshake_info(limits: &WireLimits) -> HandshakeInfo {
    default_handshake_info(
        MODULE_ID,
        MODULE_VERSION,
        TrustClass::ConfinedNative,
        &[ContractSlot::Tool],
        limits,
    )
}

/// Build a ready-to-serve [`RpcToolServer`] hosting the `edit` tool.
#[must_use]
pub fn build_rpc_server() -> RpcToolServer {
    let limits = WireLimits::default();
    RpcToolServer::new(handshake_info(&limits))
        .with_limits(limits)
        .with_tool(Arc::new(HashlineEditTool::new()))
}
