//! Behavior-named regression tests covering snippet auto-repair strictness, sloppy gap scoping,
//! fuzzy patch context preservation, seen-line provenance across edit modes, canonical/coalesced
//! hashline auto-repair, self-move no-op rejection, pure-insertion fuzzy controls, and notebook
//! telemetry reporting.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use oms_contracts::{
    ArtifactDigest, AuthorizationBinding, BranchId, ContentDigest, LogicalCallId,
    RelativeResourcePath, ResourceHandleId, SessionId, ToolInvocation, TurnId,
};
use oms_sdk::{CancelSignal, ProgressReporter, SdkError, Tool, ToolExecutionContext};
use oms_security_runtime::{
    BrokeredRoot, ConfinedFsCapBroker, DEFAULT_MAX_WRITE_BYTES, LiveEpochFence,
};
use oms_tool_edit::{
    AutoRepairConfig, AutoRepairOutcome, BackendError, CellSelector, DEFAULT_FUZZY_THRESHOLD,
    EditAutoRepair, EditInput, EditMode, EditOptions, EditStore, FileBackend, HashlineEditTool,
    NOOP_HARD_LIMIT, NotebookCellEditOp, PatchExecError, Rejection, RepairChangeKind, ReplaceEdit,
    ReplaceRequest, apply_edit_transactional, apply_patch_transactional, apply_replace_edits,
    apply_sloppy_operations, apply_unified_hunks, edit_notebook_cell_transactional, file_hash,
    parse_patch, parse_sloppy_sections, parse_unified_or_apply_patch, preview_edit_transactional,
};
use serde_json::{Value, json};

struct TempWorkspace {
    dir: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "oms-tool-edit-match-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "best-effort temp workspace cleanup in Drop"
        )]
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn make_broker(dir: &std::path::Path) -> (LiveEpochFence, Arc<ConfinedFsCapBroker>) {
    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );
    (fence, broker)
}

fn make_tool_invocation(args: Value, fence: &LiveEpochFence) -> ToolInvocation {
    let cur = fence.current();
    let digest_bytes = serde_json::to_vec(&args).unwrap();
    ToolInvocation {
        logical_call_id: LogicalCallId::new(1),
        tool_id: "edit".to_owned(),
        arguments_json: args,
        session_id: SessionId::initial(),
        branch_id: BranchId::initial(),
        turn_id: TurnId::initial(),
        binding: Some(AuthorizationBinding {
            module_digest: ArtifactDigest::sha256_of(b"oms-tool-edit"),
            tool_id: "edit".to_owned(),
            finalized_op_digest: ContentDigest::sha256_of(&digest_bytes),
            resolved_resource_ids: vec![ResourceHandleId::new("workspace").unwrap()],
            logical_call_id: LogicalCallId::new(1),
            session_id: SessionId::initial(),
            branch_id: BranchId::initial(),
            lease_epoch: cur.lease_epoch,
            policy_epoch: cur.policy_epoch,
            capability_epoch: cur.capability_epoch,
        }),
        granted_capabilities: Vec::new(),
    }
}

fn make_ctx(broker: Arc<ConfinedFsCapBroker>) -> ToolExecutionContext {
    ToolExecutionContext {
        host_caps: broker,
        progress: ProgressReporter::noop(LogicalCallId::new(1)),
        cancel: CancelSignal::never(),
        earlier_settled: oms_sdk::EarlierSettled::default(),
    }
}

#[derive(Default)]
struct CountingBackend {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    writes: AtomicUsize,
    renames: AtomicUsize,
}

impl CountingBackend {
    fn new(entries: &[(&str, &str)]) -> Self {
        let mut files = BTreeMap::new();
        for &(path, text) in entries {
            files.insert(path.to_owned(), text.as_bytes().to_vec());
        }
        Self {
            files: Mutex::new(files),
            writes: AtomicUsize::new(0),
            renames: AtomicUsize::new(0),
        }
    }

    fn text(&self, path: &str) -> Option<String> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
    }

    fn write_count(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    fn rename_count(&self) -> usize {
        self.renames.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl FileBackend for CountingBackend {
    async fn read_file(&self, path: &RelativeResourcePath) -> Result<Vec<u8>, BackendError> {
        self.files
            .lock()
            .unwrap()
            .get(path.as_str())
            .cloned()
            .ok_or_else(|| BackendError::NotFound(path.as_str().to_owned()))
    }

    async fn write_file(
        &self,
        path: &RelativeResourcePath,
        content: Vec<u8>,
        _create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        let mut guard = self.files.lock().unwrap();
        if !overwrite && guard.contains_key(path.as_str()) {
            return Err(BackendError::AlreadyExists(path.as_str().to_owned()));
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        guard.insert(path.as_str().to_owned(), content);
        Ok(())
    }

    async fn remove_file(&self, path: &RelativeResourcePath) -> Result<(), BackendError> {
        self.files
            .lock()
            .unwrap()
            .remove(path.as_str())
            .map(|_| ())
            .ok_or_else(|| BackendError::NotFound(path.as_str().to_owned()))
    }

    async fn rename_file(
        &self,
        from: &RelativeResourcePath,
        to: &RelativeResourcePath,
        _create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        let mut guard = self.files.lock().unwrap();
        if !overwrite && guard.contains_key(to.as_str()) {
            return Err(BackendError::AlreadyExists(to.as_str().to_owned()));
        }
        let data = guard
            .remove(from.as_str())
            .ok_or_else(|| BackendError::NotFound(from.as_str().to_owned()))?;
        self.renames.fetch_add(1, Ordering::SeqCst);
        guard.insert(to.as_str().to_owned(), data);
        Ok(())
    }
}

fn numbered_lines(count: usize) -> String {
    let mut out = String::new();
    for line in 1..=count {
        writeln!(&mut out, "let item_{line} = {line};").unwrap();
    }
    out
}

#[tokio::test]
async fn replace_auto_repair_refuses_semantic_drift_respects_fuzzy_bounds_and_tracks_evolving_buffer()
 {
    let repairer = EditAutoRepair::new(AutoRepairConfig::default());

    // Long single-line snippet with a single differing digit scores >= 0.98 under Levenshtein,
    // but whitespace auto-repair must strictly refuse semantic differences.
    let long_file = "const MAXIMUM_REQUEST_TIMEOUT_MILLISECONDS_DEFAULT_VALUE: u64 = 1000;\n";
    let semantic_digit_err = repairer
        .repair_replace_snippet(
            "cfg.rs",
            long_file,
            "const MAXIMUM_REQUEST_TIMEOUT_MILLISECONDS_DEFAULT_VALUE: u64 = 2000;",
            "const MAXIMUM_REQUEST_TIMEOUT_MILLISECONDS_DEFAULT_VALUE: u64 = 3000;",
        )
        .unwrap_err();
    assert_eq!(semantic_digit_err.kind, Rejection::NoMatch);

    // Multi-line block (>= 200 chars) with 4 differing semantic characters must also be refused.
    let long_block = "\
pub fn validate_request_permissions(user_id: u64, scope_level: u32) -> bool {
    let allowed_baseline = user_id > 0 && scope_level >= 1;
    let secondary_check = scope_level <= 9 && user_id < 999_999;
    allowed_baseline && secondary_check
}
";
    let mutated_old = "\
pub fn validate_request_permissions(user_id: u64, scope_level: u32) -> bool {
    let allowed_baseline = user_id > 5 && scope_level >= 2;
    let secondary_check = scope_level <= 7 && user_id < 899_999;
    allowed_baseline && secondary_check
}
";
    let semantic_block_err = repairer
        .repair_replace_snippet("perm.rs", long_block, mutated_old, "pub fn stub() {}\n")
        .unwrap_err();
    assert_eq!(semantic_block_err.kind, Rejection::NoMatch);

    // Genuine whitespace/indentation drift still repairs cleanly.
    let ws_repaired = repairer
        .repair_replace_snippet(
            "ws.rs",
            "fn demo() {\n    let   count = 10;\n}\n",
            "let count = 10;",
            "let count = 20;",
        )
        .unwrap()
        .expect("whitespace drift should repair");
    assert_eq!(ws_repaired.old_string, "    let   count = 10;");
    assert_eq!(ws_repaired.new_string, "    let count = 20;");

    // Transactional replace with `auto_repair: true` must honor `allow_fuzzy: false` and `threshold: 1.0`.
    let source = "fn demo() {\n    let   alpha = 1;\n}\n";
    let backend = CountingBackend::new(&[("demo.rs", source)]);
    let store = EditStore::new();
    let mut repair_opts = EditOptions::with_mode(EditMode::Replace);
    repair_opts.auto_repair = true;

    let strict_false_err = apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "demo.rs".to_owned(),
            edits: vec![ReplaceEdit {
                old_string: "let alpha = 1;".to_owned(),
                new_string: "let alpha = 2;".to_owned(),
                replace_all: false,
            }],
            allow_fuzzy: false,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
        }),
        &repair_opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        strict_false_err,
        PatchExecError::Edit(err) if err.kind == Rejection::NoMatch
    ));

    let strict_threshold_err = apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "demo.rs".to_owned(),
            edits: vec![ReplaceEdit {
                old_string: "let alpha = 1;".to_owned(),
                new_string: "let alpha = 2;".to_owned(),
                replace_all: false,
            }],
            allow_fuzzy: true,
            fuzzy_threshold: 1.0,
        }),
        &repair_opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        strict_threshold_err,
        PatchExecError::Edit(err) if err.kind == Rejection::NoMatch
    ));
    assert_eq!(backend.text("demo.rs").unwrap(), source);

    // Threshold 0.99 permits trailing-whitespace/Unicode normalization but refuses indentation drift.
    let high_threshold_err = apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "demo.rs".to_owned(),
            edits: vec![ReplaceEdit {
                old_string: "let alpha = 1;".to_owned(),
                new_string: "let alpha = 2;".to_owned(),
                replace_all: false,
            }],
            allow_fuzzy: true,
            fuzzy_threshold: 0.99,
        }),
        &repair_opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        high_threshold_err,
        PatchExecError::Edit(err) if err.kind == Rejection::NoMatch
    ));

    // Multi-edit ReplaceRequest with `auto_repair: true` evaluates subsequent edits against the
    // evolving working buffer rather than the original pre-edit snapshot.
    let multi_source = "fn pipeline() {\n    let stage = 0;\n    let done = false;\n}\n";
    let multi_backend = CountingBackend::new(&[("pipe.rs", multi_source)]);
    let multi_outcome = apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "pipe.rs".to_owned(),
            edits: vec![
                ReplaceEdit {
                    old_string: "    let stage = 0;".to_owned(),
                    new_string:
                        "    let stage = 1;\n    let extra = 2;\n    let   synthesized = 3;"
                            .to_owned(),
                    replace_all: false,
                },
                ReplaceEdit {
                    old_string: "let synthesized = 3;".to_owned(),
                    new_string: "let synthesized = 4;".to_owned(),
                    replace_all: false,
                },
            ],
            allow_fuzzy: true,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
        }),
        &repair_opts,
        &multi_backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(
        multi_backend.text("pipe.rs").unwrap(),
        "fn pipeline() {\n    let stage = 1;\n    let extra = 2;\n    let synthesized = 4;\n    let done = false;\n}\n"
    );
    assert_eq!(multi_outcome.repair_notes().len(), 1);
    assert_eq!(
        multi_outcome.repair_notes()[0].kind,
        RepairChangeKind::WhitespaceNormalized { line: 4 }
    );

    // When an earlier edit introduces a duplicate line, the next edit sees the ambiguity in the
    // evolving buffer and refuses instead of falsely repairing against the pre-edit snapshot.
    let dup_source = "fn dup() {\n    let header = 0;\n    let   shared = 1;\n}\n";
    let dup_backend = CountingBackend::new(&[("dup.rs", dup_source)]);
    let dup_err = apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "dup.rs".to_owned(),
            edits: vec![
                ReplaceEdit {
                    old_string: "    let header = 0;".to_owned(),
                    new_string: "    let   shared = 1;".to_owned(),
                    replace_all: false,
                },
                ReplaceEdit {
                    old_string: "let shared = 1;".to_owned(),
                    new_string: "let shared = 2;".to_owned(),
                    replace_all: false,
                },
            ],
            allow_fuzzy: true,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
        }),
        &repair_opts,
        &dup_backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        dup_err,
        PatchExecError::Edit(err) if err.kind == Rejection::AmbiguousMatch
    ));
    assert_eq!(dup_backend.text("dup.rs").unwrap(), dup_source);
}

#[test]
fn sloppy_gap_matching_stops_at_indented_block_closer_without_swallowing_outer_scope() {
    let source = "\
mod demo {
    fn target() {
        let a = 1;
        let b = 2;
    }

    fn keeper() {
        let c = 3;
    }
}
";
    let script = "\
@@:open demo.rs
@@:find
fn target() {
…
}
@@:rep
fn target() {
    let a = 99;
}
";
    let sections = parse_sloppy_sections(script, None).unwrap();
    let (updated, _) = apply_sloppy_operations("demo.rs", source, &sections[0].operations).unwrap();
    assert_eq!(
        updated,
        "\
mod demo {
    fn target() {
        let a = 99;
    }

    fn keeper() {
        let c = 3;
    }
}
"
    );

    // Nested inner block inside the indented target function must not truncate early either:
    // relative indentation pairs `    fn target() {` with its own `    }`, skipping inner `        }`
    // and outer column-0 `}`.
    let nested_source = "\
mod demo {
    fn target() {
        if enabled {
            run_inner();
        }
    }

    fn keeper() {
        let c = 3;
    }
}
";
    let (nested_updated, _) =
        apply_sloppy_operations("demo.rs", nested_source, &sections[0].operations).unwrap();
    assert_eq!(
        nested_updated,
        "\
mod demo {
    fn target() {
        let a = 99;
    }

    fn keeper() {
        let c = 3;
    }
}
"
    );

    // Two indented matching blocks with an unindented gap anchor must still refuse ambiguity.
    let ambig_source = "\
mod a {
    fn dup() {
        let x = 1;
    }
}
mod b {
    fn dup() {
        let x = 2;
    }
}
";
    let ambig_script = "\
@@:open dup.rs
@@:find
fn dup() {
…
}
@@:rep
fn dup() {}
";
    let ambig_sections = parse_sloppy_sections(ambig_script, None).unwrap();
    let ambig_err =
        apply_sloppy_operations("dup.rs", ambig_source, &ambig_sections[0].operations).unwrap_err();
    assert_eq!(ambig_err.kind, Rejection::AmbiguousMatch);
}

#[test]
fn patch_fuzzy_matching_preserves_untouched_context_lines_across_all_tiers() {
    // Trailing-whitespace & Unicode tier: preserve Markdown trailing spaces and curly quotes on context lines.
    let md_source =
        "Intro line with hard break  \nSaying \u{201C}keep quotes\u{201D}\nold_value\nOutro  \n";
    let md_patch = "\
--- a/doc.md
+++ b/doc.md
@@ -1,4 +1,4 @@
 Intro line with hard break
 Saying \"keep quotes\"
-old_value
+new_value
 Outro
";
    let md_parsed = parse_unified_or_apply_patch(md_patch).unwrap();
    let (md_after, _) = apply_unified_hunks(
        "doc.md",
        md_source,
        &md_parsed[0].hunks,
        true,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(
        md_after,
        "Intro line with hard break  \nSaying \u{201C}keep quotes\u{201D}\nnew_value\nOutro  \n"
    );

    // Whitespace/indentation tier: preserve internal alignment and original indentation on context
    // lines while aligning added lines to the file's indentation.
    let align_source = "\
mod m {
    fn work() {
        let   aligned_one = 1;
        let old_step = 2;
        let   aligned_two = 3;
    }
}
";
    let align_patch = "\
*** Begin Patch
*** Update File: lib.rs
@@
 fn work() {
     let aligned_one = 1;
-    let old_step = 2;
+    let new_step = 20;
     let aligned_two = 3;
 }
*** End Patch
";
    let align_parsed = parse_unified_or_apply_patch(align_patch).unwrap();
    let (align_after, _) = apply_unified_hunks(
        "lib.rs",
        align_source,
        &align_parsed[0].hunks,
        true,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(
        align_after,
        "\
mod m {
    fn work() {
        let   aligned_one = 1;
        let new_step = 20;
        let   aligned_two = 3;
    }
}
"
    );

    // Levenshtein fuzzy tier at default threshold 0.95: slight 1-char drift in a long context line
    // must NOT overwrite the untouched context line in the file.
    let lev_source = "\
const CONFIGURATION_RETRY_LIMIT_PER_OPERATION_BUDGET: usize = 5;
let target_action = old_call();
const CONFIGURATION_BACKOFF_DELAY_MILLISECONDS_VALUE: usize = 250;
";
    let lev_patch = "\
--- a/cfg.rs
+++ b/cfg.rs
@@ -1,3 +1,3 @@
 const CONFIGURATION_RETRY_LIMIT_PER_OPERATION_BUDGET: usize = 3;
-let target_action = old_call();
+let target_action = new_call();
 const CONFIGURATION_BACKOFF_DELAY_MILLISECONDS_VALUE: usize = 250;
";
    let lev_parsed = parse_unified_or_apply_patch(lev_patch).unwrap();
    let (lev_after, _) = apply_unified_hunks(
        "cfg.rs",
        lev_source,
        &lev_parsed[0].hunks,
        true,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(
        lev_after,
        "\
const CONFIGURATION_RETRY_LIMIT_PER_OPERATION_BUDGET: usize = 5;
let target_action = new_call();
const CONFIGURATION_BACKOFF_DELAY_MILLISECONDS_VALUE: usize = 250;
"
    );

    // Drifted context line paired with a no-op remove/add must reject as NoChange rather than
    // overwriting the untouched context line.
    let noop_patch = "\
--- a/cfg.rs
+++ b/cfg.rs
@@ -1,3 +1,3 @@
 const CONFIGURATION_RETRY_LIMIT_PER_OPERATION_BUDGET: usize = 3;
-let target_action = old_call();
+let target_action = old_call();
 const CONFIGURATION_BACKOFF_DELAY_MILLISECONDS_VALUE: usize = 250;
";
    let noop_parsed = parse_unified_or_apply_patch(noop_patch).unwrap();
    let noop_err = apply_unified_hunks(
        "cfg.rs",
        lev_source,
        &noop_parsed[0].hunks,
        true,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap_err();
    assert_eq!(noop_err.kind, Rejection::NoChange);
}

#[tokio::test]
async fn alternate_modes_and_notebook_edits_enforce_seen_line_provenance_for_followup_hashline() {
    let long_file = numbered_lines(60);

    // Replace mode on an unread file records only displayed hunk lines as seen.
    let rep_backend = CountingBackend::new(&[("rep.rs", &long_file)]);
    let rep_store = EditStore::new();
    apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "rep.rs".to_owned(),
            edits: vec![ReplaceEdit {
                old_string: "let item_2 = 2;".to_owned(),
                new_string: "let item_2 = 200;".to_owned(),
                replace_all: false,
            }],
            allow_fuzzy: false,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
        }),
        &EditOptions::with_mode(EditMode::Replace),
        &rep_backend,
        &rep_store,
    )
    .await
    .unwrap();
    let rep_tag = file_hash(&rep_backend.text("rep.rs").unwrap());
    let rep_unseen = apply_patch_transactional(
        &format!("[rep.rs#{rep_tag}]\nCUT 50.=50\n"),
        &rep_backend,
        &rep_store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        rep_unseen,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));
    // Displayed line 2 remains editable in a follow-up hashline edit.
    apply_patch_transactional(
        &format!("[rep.rs#{rep_tag}]\nPUT 2.=2:\n+let item_2 = 201;\n"),
        &rep_backend,
        &rep_store,
    )
    .await
    .unwrap();

    // Partially read file carries previously seen lines across shifted line numbers while
    // continuing to reject undisplayed lines.
    let partial_backend = CountingBackend::new(&[("partial.rs", &long_file)]);
    let partial_store = EditStore::new();
    partial_store.record_read("partial.rs", &long_file, Some(&[1, 2, 50, 51]));
    apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "partial.rs".to_owned(),
            edits: vec![ReplaceEdit {
                old_string: "let item_2 = 2;".to_owned(),
                new_string:
                    "let item_2a = 2;\nlet item_2b = 2;\nlet item_2c = 2;\nlet item_2d = 2;"
                        .to_owned(),
                replace_all: false,
            }],
            allow_fuzzy: false,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
        }),
        &EditOptions::with_mode(EditMode::Replace),
        &partial_backend,
        &partial_store,
    )
    .await
    .unwrap();
    let partial_tag = file_hash(&partial_backend.text("partial.rs").unwrap());
    // Old line 47 shifted to line 50 (never displayed) -> refused.
    let shifted_unseen = apply_patch_transactional(
        &format!("[partial.rs#{partial_tag}]\nPUT 50.=50:\n+let item_47 = 0;\n"),
        &partial_backend,
        &partial_store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        shifted_unseen,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));
    // Old line 50 shifted to line 53 (previously displayed) -> allowed.
    apply_patch_transactional(
        &format!("[partial.rs#{partial_tag}]\nPUT 53.=53:\n+let item_50 = 500;\n"),
        &partial_backend,
        &partial_store,
    )
    .await
    .unwrap();

    // Patch mode (both in-place update and pure move) enforces seen-line provenance.
    let patch_backend = CountingBackend::new(&[("p.rs", &long_file), ("mv_src.rs", &long_file)]);
    let patch_store = EditStore::new();
    let patch_script = "\
*** Begin Patch
*** Update File: p.rs
@@
 let item_1 = 1;
-let item_2 = 2;
+let item_2 = 222;
 let item_3 = 3;
*** Update File: mv_src.rs
*** Move to: mv_dst.rs
*** End Patch
";
    apply_edit_transactional(
        &EditInput::Script {
            content: patch_script.to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Patch),
        &patch_backend,
        &patch_store,
    )
    .await
    .unwrap();
    let p_tag = file_hash(&patch_backend.text("p.rs").unwrap());
    let p_unseen = apply_patch_transactional(
        &format!("[p.rs#{p_tag}]\nCUT 55.=55\n"),
        &patch_backend,
        &patch_store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        p_unseen,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));
    let mv_tag = file_hash(&patch_backend.text("mv_dst.rs").unwrap());
    let mv_unseen = apply_patch_transactional(
        &format!("[mv_dst.rs#{mv_tag}]\nCUT 55.=55\n"),
        &patch_backend,
        &patch_store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        mv_unseen,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));

    // Sloppy mode enforces seen-line provenance on undisplayed lines.
    let sloppy_backend = CountingBackend::new(&[("s.rs", &long_file)]);
    let sloppy_store = EditStore::new();
    apply_edit_transactional(
        &EditInput::Script {
            content: "@@:open s.rs\n@@:find\nlet item_2 = 2;\n@@:rep\nlet item_2 = 22;\n"
                .to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Sloppy),
        &sloppy_backend,
        &sloppy_store,
    )
    .await
    .unwrap();
    let s_tag = file_hash(&sloppy_backend.text("s.rs").unwrap());
    let s_unseen = apply_patch_transactional(
        &format!("[s.rs#{s_tag}]\nPUT 55.=55:\n+let tampered = 1;\n"),
        &sloppy_backend,
        &sloppy_store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        s_unseen,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));

    // Notebook mode enforces seen-line provenance for follow-up hashline edits on distant lines.
    let mut cells = Vec::new();
    for idx in 0..8 {
        cells.push(json!({
            "cell_type": "code",
            "execution_count": null,
            "id": format!("cell-{idx}"),
            "metadata": {},
            "outputs": [],
            "source": [format!("value_{idx} = {idx}\n")]
        }));
    }
    let nb_json = format!(
        "{}\n",
        serde_json::to_string_pretty(&json!({
            "cells": cells,
            "metadata": {},
            "nbformat": 4,
            "nbformat_minor": 5
        }))
        .unwrap()
    );
    let nb_backend = CountingBackend::new(&[("exp.ipynb", &nb_json)]);
    let nb_store = EditStore::new();
    edit_notebook_cell_transactional(
        "exp.ipynb",
        &NotebookCellEditOp::Replace {
            selector: CellSelector::Index(0),
            source: "value_0 = 999\n".to_owned(),
            cell_type: None,
        },
        &nb_backend,
        &nb_store,
    )
    .await
    .unwrap();
    let nb_after = nb_backend.text("exp.ipynb").unwrap();
    let nb_line_count = nb_after.lines().count();
    assert!(nb_line_count > 60);
    let nb_tag = file_hash(&nb_after);
    let far_line = nb_line_count.saturating_sub(5);
    let nb_unseen = apply_patch_transactional(
        &format!("[exp.ipynb#{nb_tag}]\nCUT {far_line}.={far_line}\n"),
        &nb_backend,
        &nb_store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        nb_unseen,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));
}

#[tokio::test]
async fn hashline_auto_repair_handles_non_canonical_paths_and_coalesced_duplicate_sections() {
    let original = "\
fn alpha() {
    let first = 1;
}

fn beta() {
    let second = 2;
}
";
    let drifted = format!("// header one\n// header two\n{original}");
    let store = EditStore::new();
    let old_tag = store.record_read("main.rs", original, None);
    let repairer = EditAutoRepair::new(AutoRepairConfig::default());

    // Non-canonical relative path `./main.rs` repairs cleanly when queried via canonical `main.rs`.
    let non_canonical_patch = format!("[./main.rs#{old_tag}]\nPUT 2.=2:\n+    let first = 10;\n");
    let direct = repairer.repair_hashline_patch(&non_canonical_patch, "main.rs", &drifted, &store);
    let AutoRepairOutcome::Repaired {
        repaired_patch,
        notes,
    } = direct
    else {
        panic!("expected Repaired outcome for non-canonical path, got {direct:?}");
    };
    assert!(repaired_patch.starts_with(&format!("[main.rs#{}]", file_hash(&drifted))));
    assert!(notes.len() >= 2);

    // Transactional execution with `auto_repair: true` repairs and commits `./main.rs` cleanly.
    let backend = CountingBackend::new(&[("main.rs", &drifted)]);
    let mut opts = EditOptions::with_mode(EditMode::Hashline);
    opts.auto_repair = true;
    let outcome = apply_edit_transactional(
        &EditInput::Script {
            content: non_canonical_patch,
            default_path: None,
        },
        &opts,
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_ne!(outcome.repair_notes(), []);
    assert!(backend.text("main.rs").unwrap().contains("let first = 10;"));

    // Consecutive coalesced duplicate headers (including mixed `./main.rs` and `main.rs` spellings)
    // rewrite EVERY coalesced header line so re-parsing succeeds and both drifted operations apply.
    let coalesced_patch = format!(
        "\
[./main.rs#{old_tag}]
PUT 2.=2:
+    let first = 111;
[main.rs#{old_tag}]
PUT 6.=6:
+    let second = 222;
"
    );
    let coalesced_direct =
        repairer.repair_hashline_patch(&coalesced_patch, "main.rs", &drifted, &store);
    let AutoRepairOutcome::Repaired {
        repaired_patch: coalesced_repaired,
        ..
    } = coalesced_direct
    else {
        panic!("expected Repaired outcome for coalesced sections, got {coalesced_direct:?}");
    };
    let reparsed = parse_patch(&coalesced_repaired).unwrap();
    assert_eq!(reparsed.sections.len(), 1);
    assert!(!coalesced_repaired.contains(&old_tag));

    let coalesced_backend = CountingBackend::new(&[("main.rs", &drifted)]);
    apply_edit_transactional(
        &EditInput::Script {
            content: coalesced_patch,
            default_path: None,
        },
        &opts,
        &coalesced_backend,
        &store,
    )
    .await
    .unwrap();
    let final_text = coalesced_backend.text("main.rs").unwrap();
    assert!(final_text.contains("let first = 111;"));
    assert!(final_text.contains("let second = 222;"));

    // Conflicting tags across `./main.rs` and `main.rs` are rejected, and traversal paths remain
    // strictly refused.
    let conflicting =
        format!("[./main.rs#{old_tag}]\nPUT 2.=2:\n+x\n[main.rs#BEEF]\nPUT 6.=6:\n+y\n");
    assert_eq!(
        parse_patch(&conflicting).unwrap_err().kind,
        Rejection::Parse
    );

    for bad_path in ["./../escape.rs", "./", ".//main.rs", "dir/./main.rs"] {
        let bad_patch = format!("[{bad_path}#{old_tag}]\nPUT 1.=1:\n+x\n");
        let bad_err = apply_edit_transactional(
            &EditInput::Script {
                content: bad_patch,
                default_path: None,
            },
            &opts,
            &coalesced_backend,
            &store,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(bad_err, PatchExecError::Edit(ref err) if err.kind == Rejection::InvalidInput),
            "expected InvalidInput for `{bad_path}`, got {bad_err:?}"
        );
    }
}

#[tokio::test]
async fn unified_patch_rejects_self_move_noop_without_rewriting_file() {
    let source = "alpha\nbeta\n";
    let backend = CountingBackend::new(&[("a.txt", source)]);
    let store = EditStore::new();
    let patch_opts = EditOptions::with_mode(EditMode::Patch);

    let self_moves = [
        "*** Begin Patch\n*** Update File: a.txt\n*** Move to: a.txt\n*** End Patch\n",
        "*** Begin Patch\n*** Update File: a.txt\n*** Move to: ./a.txt\n*** End Patch\n",
        "diff --git a/a.txt b/./a.txt\nrename from a.txt\nrename to ./a.txt\n",
    ];

    for payload in self_moves {
        // Dry-run preview rejects NoChange without mutating store.
        let preview_err = preview_edit_transactional(
            &EditInput::Script {
                content: payload.to_owned(),
                default_path: None,
            },
            &patch_opts,
            &backend,
            &store,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            preview_err,
            PatchExecError::Edit(err) if err.kind == Rejection::NoChange
        ));

        let err = apply_edit_transactional(
            &EditInput::Script {
                content: payload.to_owned(),
                default_path: None,
            },
            &patch_opts,
            &backend,
            &store,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PatchExecError::Edit(edit_err) if edit_err.kind == Rejection::NoChange
        ));
    }

    assert_eq!(backend.write_count(), 0);
    assert_eq!(backend.rename_count(), 0);
    assert_eq!(backend.text("a.txt").unwrap(), source);

    // Repeating the identical live self-move escalates to NoChangeLoop.
    let repeated = "*** Begin Patch\n*** Update File: a.txt\n*** Move to: ./a.txt\n*** End Patch\n";
    let loop_store = EditStore::new();
    for attempt in 1..=NOOP_HARD_LIMIT {
        let err = apply_edit_transactional(
            &EditInput::Script {
                content: repeated.to_owned(),
                default_path: None,
            },
            &patch_opts,
            &backend,
            &loop_store,
        )
        .await
        .unwrap_err();
        let expected = if attempt >= NOOP_HARD_LIMIT {
            Rejection::NoChangeLoop
        } else {
            Rejection::NoChange
        };
        assert!(matches!(err, PatchExecError::Edit(edit_err) if edit_err.kind == expected));
    }

    // Genuine rename to a different canonical path still succeeds.
    apply_edit_transactional(
        &EditInput::Script {
            content: "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n*** End Patch\n"
                .to_owned(),
            default_path: None,
        },
        &patch_opts,
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(backend.text("a.txt"), None);
    assert_eq!(backend.text("b.txt").as_deref(), Some(source));
}

#[test]
fn pure_insertion_hunk_anchor_respects_fuzzy_controls() {
    let source = "fn target(value: i32) {\n    let keep = value;\n}\n";

    let prefix_patch = "\
*** Begin Patch
*** Update File: ins.rs
@@ fn target
+    let inserted = 1;
*** End Patch
";
    let prefix_parsed = parse_unified_or_apply_patch(prefix_patch).unwrap();

    // Fuzzy disabled rejects prefix header anchor.
    let disabled_err = apply_unified_hunks(
        "ins.rs",
        source,
        &prefix_parsed[0].hunks,
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap_err();
    assert_eq!(disabled_err.kind, Rejection::NoMatch);

    // Threshold == 1.0 also rejects prefix header anchor.
    let strict_err =
        apply_unified_hunks("ins.rs", source, &prefix_parsed[0].hunks, true, 1.0).unwrap_err();
    assert_eq!(strict_err.kind, Rejection::NoMatch);

    // Whitespace-drifted header anchor is likewise rejected when fuzzy is disabled.
    let ws_patch = "\
*** Begin Patch
*** Update File: ins.rs
@@ fn   target(value: i32) {
+    let inserted = 1;
*** End Patch
";
    let ws_parsed = parse_unified_or_apply_patch(ws_patch).unwrap();
    let ws_err = apply_unified_hunks(
        "ins.rs",
        source,
        &ws_parsed[0].hunks,
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap_err();
    assert_eq!(ws_err.kind, Rejection::NoMatch);

    // Exact header match succeeds even with `allow_fuzzy: false`.
    let exact_patch = "\
*** Begin Patch
*** Update File: ins.rs
@@ fn target(value: i32) {
+    let inserted = 1;
*** End Patch
";
    let exact_parsed = parse_unified_or_apply_patch(exact_patch).unwrap();
    let (exact_after, _) = apply_unified_hunks(
        "ins.rs",
        source,
        &exact_parsed[0].hunks,
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(
        exact_after,
        "fn target(value: i32) {\n    let inserted = 1;\n    let keep = value;\n}\n"
    );

    // Prefix header anchor succeeds when fuzzy matching is enabled with threshold < 1.0.
    let (fuzzy_after, _) = apply_unified_hunks(
        "ins.rs",
        source,
        &prefix_parsed[0].hunks,
        true,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(fuzzy_after, exact_after);
}

#[tokio::test]
async fn notebook_edit_reports_notebook_mode_in_live_preview_and_outcome_telemetry() {
    let nb_text = "\
{
 \"cells\": [
  {
   \"cell_type\": \"code\",
   \"execution_count\": 1,
   \"id\": \"c0\",
   \"metadata\": {},
   \"outputs\": [],
   \"source\": [
    \"x = 1\\n\"
   ]
  }
 ],
 \"metadata\": {},
 \"nbformat\": 4,
 \"nbformat_minor\": 5
}
";

    // Transactional API reports `EditMode::Notebook`.
    let mem = CountingBackend::new(&[("nb.ipynb", nb_text)]);
    let store = EditStore::new();
    let outcome = edit_notebook_cell_transactional(
        "nb.ipynb",
        &NotebookCellEditOp::Replace {
            selector: CellSelector::Id("c0".to_owned()),
            source: "x = 2\n".to_owned(),
            cell_type: None,
        },
        &mem,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(outcome.resolved_mode(), EditMode::Notebook);
    assert_eq!(outcome.resolved_mode().as_str(), "notebook");

    // Passing `EditMode::Notebook` with a text script fails closed cleanly.
    let script_err = apply_edit_transactional(
        &EditInput::Script {
            content: "[nb.ipynb#0000]\nPUT 1.=1:\n+x\n".to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Notebook),
        &mem,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        script_err,
        PatchExecError::Edit(err) if err.kind == Rejection::InvalidInput
    ));

    // Brokered `HashlineEditTool` reports `"mode": "notebook"` for both `preview_only` and live runs,
    // and rejects `"mode": "notebook"` when combined with `"patch"`.
    let ws = TempWorkspace::new("nb-mode");
    fs::write(ws.dir.join("nb.ipynb"), nb_text).unwrap();
    let (fence, broker) = make_broker(&ws.dir);
    let tool = HashlineEditTool::new();

    let preview_out = tool
        .execute(
            make_tool_invocation(
                json!({
                    "path": "nb.ipynb",
                    "preview_only": true,
                    "notebook_edit": {
                        "op": "replace",
                        "selector": { "id": "c0" },
                        "source": "x = 7\n"
                    }
                }),
                &fence,
            ),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!preview_out.is_error);
    assert_eq!(preview_out.details_json["preview_only"], true);
    assert_eq!(preview_out.details_json["mode"], "notebook");
    assert_eq!(
        fs::read_to_string(ws.dir.join("nb.ipynb")).unwrap(),
        nb_text
    );

    let live_out = tool
        .execute(
            make_tool_invocation(
                json!({
                    "path": "nb.ipynb",
                    "notebook_edit": {
                        "op": "replace",
                        "selector": { "id": "c0" },
                        "source": "x = 7\n"
                    }
                }),
                &fence,
            ),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!live_out.is_error);
    assert_eq!(live_out.details_json["mode"], "notebook");
    let saved: Value =
        serde_json::from_str(&fs::read_to_string(ws.dir.join("nb.ipynb")).unwrap()).unwrap();
    assert_eq!(saved["cells"][0]["source"], json!(["x = 7\n"]));

    let invalid_mode_err = tool
        .execute(
            make_tool_invocation(
                json!({
                    "mode": "notebook",
                    "patch": "[nb.ipynb#0000]\nPUT 1.=1:\n+x\n"
                }),
                &fence,
            ),
            make_ctx(broker),
        )
        .await
        .unwrap_err();
    assert!(matches!(invalid_mode_err, SdkError::InvalidArgument(_)));
}

#[tokio::test]
async fn tool_descriptor_and_schema_describe_modes_cleanly_for_direct_and_alternate_edits() {
    let tool = HashlineEditTool::new();
    let descriptor = tool.descriptor();
    assert_eq!(descriptor.tool_id, "edit");

    let expected_description = "\
Apply surgical, brokered atomic edits to workspace files. Default mode (`hashline`) uses the Hashline DSL: \
each file section starts with `[PATH#TAG]` (4-hex snapshot tag from `read_file`, or `[PATH#NEW]` to create exclusively) \
with `PUT N.=M:`, `PUT N*:`, `PUT >N*:`, `PUT <N:`, `PUT >N:`, `PUT <1:`, `PUT >$:`, `CUT`, `REM`, `MV`. \
Alternate modes via `mode`: `replace` (exact/fuzzy unique `old_string`/`new_string` or `edits`), \
`patch` (unified diff / `*** Begin Patch` multi-file hunks), `sloppy` (`@@:open`/`@@:find`/`@@:rep`), \
and `magic` (auto-detecting format). Also supports `auto_repair`, `preview_only`, and `.ipynb` `notebook_edit`.";
    assert_eq!(descriptor.description, expected_description);

    assert_eq!(
        descriptor.input_schema_json["properties"]["mode"]["enum"],
        json!(["hashline", "replace", "patch", "sloppy", "magic"])
    );
    let props = descriptor.input_schema_json["properties"]
        .as_object()
        .expect("input_schema_json must expose object properties");
    for (name, spec) in props {
        let desc = spec["description"]
            .as_str()
            .unwrap_or_else(|| panic!("property `{name}` must include a description"));
        assert!(
            !desc.trim().is_empty(),
            "property `{name}` description must be non-empty"
        );
    }

    // Direct `{ "patch": "..." }` Hashline invocation continues to commit cleanly.
    let ws = TempWorkspace::new("plain-hashline");
    let initial = "alpha\nbeta\n";
    fs::write(ws.dir.join("notes.txt"), initial).unwrap();
    let (fence, broker) = make_broker(&ws.dir);
    let tag = file_hash(initial);
    let output = tool
        .execute(
            make_tool_invocation(
                json!({
                    "patch": format!("[notes.txt#{tag}]\nPUT 2.=2:\n+gamma\n")
                }),
                &fence,
            ),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(!output.is_error);
    assert_eq!(output.details_json["mode"], "hashline");
    assert_eq!(
        fs::read_to_string(ws.dir.join("notes.txt")).unwrap(),
        "alpha\ngamma\n"
    );
}

#[tokio::test]
async fn fuzzy_threshold_above_trim_end_scores_raw_lines_in_replace_and_patch() {
    // 1. Short line with trailing whitespace: accepted at 0.99, rejected at 0.995 in Replace & Patch.
    let trailing_source = "fn demo() {\n    let label = \"hello\";  \n}\n";
    let trailing_edit = [ReplaceEdit {
        old_string: "    let label = \"hello\";\n".to_owned(),
        new_string: "    let label = \"world\";\n".to_owned(),
        replace_all: false,
    }];
    let rep_trim_at_99 =
        apply_replace_edits("trim.rs", trailing_source, &trailing_edit, true, 0.99).unwrap();
    assert!(rep_trim_at_99.matches[0].fuzzy);
    assert!((rep_trim_at_99.matches[0].confidence - 0.99).abs() < f64::EPSILON);

    let rep_trim_at_995 =
        apply_replace_edits("trim.rs", trailing_source, &trailing_edit, true, 0.995).unwrap_err();
    assert_eq!(rep_trim_at_995.kind, Rejection::NoMatch);

    let trailing_patch = "\
*** Begin Patch
*** Update File: trim.rs
@@
-    let label = \"hello\";
+    let label = \"world\";
*** End Patch
";
    let parsed_trailing = parse_unified_or_apply_patch(trailing_patch).unwrap();
    assert!(
        apply_unified_hunks(
            "trim.rs",
            trailing_source,
            &parsed_trailing[0].hunks,
            true,
            0.99
        )
        .is_ok()
    );
    assert_eq!(
        apply_unified_hunks(
            "trim.rs",
            trailing_source,
            &parsed_trailing[0].hunks,
            true,
            0.995
        )
        .unwrap_err()
        .kind,
        Rejection::NoMatch
    );

    // 2. Short line with Unicode punctuation differences (curly quotes and en-dash):
    // accepted at 0.99, rejected at 0.995 in Replace & Patch.
    let quote_source = "fn demo() {\n    let label = \u{201C}hello\u{201D};\n}\n";
    let quote_edit = [ReplaceEdit {
        old_string: "    let label = \"hello\";".to_owned(),
        new_string: "    let label = \"world\";".to_owned(),
        replace_all: false,
    }];
    assert!(apply_replace_edits("quote.rs", quote_source, &quote_edit, true, 0.99).is_ok());
    assert_eq!(
        apply_replace_edits("quote.rs", quote_source, &quote_edit, true, 0.995)
            .unwrap_err()
            .kind,
        Rejection::NoMatch
    );
    assert!(
        apply_unified_hunks(
            "quote.rs",
            quote_source,
            &parsed_trailing[0].hunks,
            true,
            0.99
        )
        .is_ok()
    );
    assert_eq!(
        apply_unified_hunks(
            "quote.rs",
            quote_source,
            &parsed_trailing[0].hunks,
            true,
            0.995
        )
        .unwrap_err()
        .kind,
        Rejection::NoMatch
    );

    let dash_source = "let total = alpha \u{2013} beta;\n";
    let dash_edit = [ReplaceEdit {
        old_string: "let total = alpha - beta;".to_owned(),
        new_string: "let total = alpha + beta;".to_owned(),
        replace_all: false,
    }];
    assert!(apply_replace_edits("dash.rs", dash_source, &dash_edit, true, 0.99).is_ok());
    assert_eq!(
        apply_replace_edits("dash.rs", dash_source, &dash_edit, true, 0.995)
            .unwrap_err()
            .kind,
        Rejection::NoMatch
    );
    let dash_patch = "\
*** Begin Patch
*** Update File: dash.rs
@@
-let total = alpha - beta;
+let total = alpha + beta;
*** End Patch
";
    let parsed_dash = parse_unified_or_apply_patch(dash_patch).unwrap();
    assert!(apply_unified_hunks("dash.rs", dash_source, &parsed_dash[0].hunks, true, 0.99).is_ok());
    assert_eq!(
        apply_unified_hunks("dash.rs", dash_source, &parsed_dash[0].hunks, true, 0.995)
            .unwrap_err()
            .kind,
        Rejection::NoMatch
    );

    // 3. Transactional Replace with `auto_repair: true` at 0.995 also refuses trailing-whitespace
    // and Unicode-punctuation drift without touching the file.
    let repair_backend =
        CountingBackend::new(&[("trim.rs", trailing_source), ("quote.rs", quote_source)]);
    let repair_store = EditStore::new();
    let mut repair_opts = EditOptions::with_mode(EditMode::Replace);
    repair_opts.auto_repair = true;
    for (file_path, edits) in [
        ("trim.rs", trailing_edit.to_vec()),
        ("quote.rs", quote_edit.to_vec()),
    ] {
        let err = apply_edit_transactional(
            &EditInput::Replace(ReplaceRequest {
                path: file_path.to_owned(),
                edits,
                allow_fuzzy: true,
                fuzzy_threshold: 0.995,
            }),
            &repair_opts,
            &repair_backend,
            &repair_store,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            PatchExecError::Edit(edit_err) if edit_err.kind == Rejection::NoMatch
        ));
    }
    assert_eq!(repair_backend.write_count(), 0);

    // 4. In the (0.99, 1.0) band, raw Levenshtein DP still admits genuinely high-similarity long
    // blocks (>= 250 chars with 1 differing char -> 249/250 = 0.996 >= 0.995, confidence < 1.0),
    // while refusing 2 trailing spaces or 2 curly quotes on the same length (248/250 = 0.992 < 0.995).
    let long_prefix = "const VERY_LONG_CONFIGURATION_IDENTIFIER_FOR_STRICT_THRESHOLD_CHECKING_SEGMENT_ONE: &str = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\";";
    assert!(long_prefix.len() >= 250);

    let one_char_source = format!("{long_prefix} \nlet target = old_call();\n");
    let one_char_old = format!("{long_prefix}\nlet target = old_call();\n");
    let one_char_new = format!("{long_prefix}\nlet target = new_call();\n");
    let rep_long_one = apply_replace_edits(
        "long.rs",
        &one_char_source,
        &[ReplaceEdit {
            old_string: one_char_old.clone(),
            new_string: one_char_new,
            replace_all: false,
        }],
        true,
        0.995,
    )
    .unwrap();
    assert!(rep_long_one.matches[0].fuzzy);
    assert!(rep_long_one.matches[0].confidence >= 0.995);
    assert!(rep_long_one.matches[0].confidence < 1.0);
    assert!(rep_long_one.text.contains("let target = new_call();"));

    let long_patch = format!(
        "--- a/long.rs\n+++ b/long.rs\n@@ -1,2 +1,2 @@\n {long_prefix}\n-let target = old_call();\n+let target = new_call();\n"
    );
    let parsed_long_patch = parse_unified_or_apply_patch(&long_patch).unwrap();
    let (patch_long_one, _) = apply_unified_hunks(
        "long.rs",
        &one_char_source,
        &parsed_long_patch[0].hunks,
        true,
        0.995,
    )
    .unwrap();
    // Context line retains its exact original trailing space verbatim.
    assert_eq!(
        patch_long_one,
        format!("{long_prefix} \nlet target = new_call();\n")
    );

    // 2 differing trailing spaces on the same ~278-char block score ~278/280 = 0.9928 < 0.995 -> refused.
    let two_space_source = format!("{long_prefix}  \nlet target = old_call();\n");
    assert_eq!(
        apply_replace_edits(
            "long.rs",
            &two_space_source,
            &[ReplaceEdit {
                old_string: one_char_old.clone(),
                new_string: format!("{long_prefix}\nlet target = new_call();\n"),
                replace_all: false,
            }],
            true,
            0.995,
        )
        .unwrap_err()
        .kind,
        Rejection::NoMatch
    );
    assert_eq!(
        apply_unified_hunks(
            "long.rs",
            &two_space_source,
            &parsed_long_patch[0].hunks,
            true,
            0.995,
        )
        .unwrap_err()
        .kind,
        Rejection::NoMatch
    );

    // 2 differing Unicode curly quotes on the same ~278-char block also score ~0.9928 < 0.995 -> refused.
    let two_quote_prefix = long_prefix.replacen('"', "\u{201C}", 1);
    let two_quote_prefix = two_quote_prefix.replacen('"', "\u{201D}", 1);
    let two_quote_source = format!("{two_quote_prefix}\nlet target = old_call();\n");
    assert_eq!(
        apply_replace_edits(
            "long.rs",
            &two_quote_source,
            &[ReplaceEdit {
                old_string: one_char_old,
                new_string: format!("{long_prefix}\nlet target = new_call();\n"),
                replace_all: false,
            }],
            true,
            0.995,
        )
        .unwrap_err()
        .kind,
        Rejection::NoMatch
    );
    assert_eq!(
        apply_unified_hunks(
            "long.rs",
            &two_quote_source,
            &parsed_long_patch[0].hunks,
            true,
            0.995,
        )
        .unwrap_err()
        .kind,
        Rejection::NoMatch
    );
}
