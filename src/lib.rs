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

mod apply;
mod block;
mod budget;
mod clipboard;
mod diff;
mod engine;
mod error;
mod hash;
mod input;
mod listing;
mod parser;
mod store;
mod text;
mod tokenizer;
mod tool;
mod types;

use std::sync::Arc;

pub use apply::apply_edits;
pub use block::resolve_block_at;
pub use diff::unified_diff;
pub use engine::{
    BackendError, FileBackend, MAX_EDIT_FILE_BYTES, PatchExecError, PatchOutcome,
    apply_patch_transactional,
};
pub use error::{EditError, Rejection};
pub use hash::{Xxh32, file_hash, format_hashline_header, xxh32};
pub use input::{Patch, PatchSection, parse_patch};
use oms_contracts::{ContractSlot, TrustClass};
use oms_sdk::{RpcToolServer, default_handshake_info};
use oms_wire::{WireLimits, proto::HandshakeInfo};
pub use parser::ParsedSectionOps;
pub use store::{Clipboard, EditStore, NOOP_HARD_LIMIT, Snapshot};
pub use tool::{EDIT_TOOL_ID, HashlineEditTool};
pub use types::{Anchor, ApplyResult, BlockMode, BlockSpan, Cursor, Edit, PasteTarget};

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
