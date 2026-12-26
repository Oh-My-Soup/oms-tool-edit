//! Integration tests for alternate edit modes (`Hashline`, `Replace`, `Patch`, `Sloppy`,
//! `Magic`), structural block classification & enclosing resolution, structured diff previews,
//! deterministic auto-repair, Jupyter `.ipynb` cell editing, and TOCTOU safety.

use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use oms_contracts::{
    ArtifactDigest, AuthorizationBinding, BranchId, ContentBlock, ContentDigest, LogicalCallId,
    RelativeResourcePath, ResourceHandleId, SessionId, ToolInvocation, TurnId,
};
use oms_sdk::{CancelSignal, ProgressReporter, Tool, ToolExecutionContext};
use oms_security_runtime::{
    BrokeredRoot, ConfinedFsCapBroker, DEFAULT_MAX_WRITE_BYTES, LiveEpochFence,
};
use oms_tool_edit::{
    AutoRepairConfig, AutoRepairOutcome, BackendError, CellSelector, DEFAULT_FUZZY_THRESHOLD,
    DetectedEditFormat, DiffLineKind, EditAutoRepair, EditDiffPreviewOptions, EditInput, EditMode,
    EditOptions, EditStore, FileBackend, HashlineEditTool, NotebookCellEditOp, NotebookCellType,
    PatchExecError, Rejection, RepairChangeKind, ReplaceEdit, ReplaceRequest, StructuralBlockKind,
    apply_edit_transactional, apply_replace_edits, apply_sloppy_operations,
    build_edit_diff_preview, detect_edit_format, edit_notebook_cell,
    edit_notebook_cell_transactional, file_hash, parse_sloppy_sections,
    parse_unified_or_apply_patch, preview_edit_transactional, resolve_block_at,
    resolve_enclosing_block_at,
};
use serde_json::{Value, json};

struct TempWorkspace {
    dir: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "oms-tool-edit-modes-{label}-{}-{}",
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

fn first_text(output: &oms_contracts::ToolOutput) -> &str {
    match output.content_blocks.first() {
        Some(ContentBlock::Text { text }) => text.as_str(),
        other => panic!("expected text content block, got {other:?}"),
    }
}

#[derive(Default)]
struct ToctouMemoryBackend {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    mutate_after_first_read: Mutex<Option<(String, Vec<u8>)>>,
    fail_write_path: Option<String>,
}

impl ToctouMemoryBackend {
    fn new(entries: &[(&str, &str)]) -> Self {
        let mut files = BTreeMap::new();
        for &(path, text) in entries {
            files.insert(path.to_owned(), text.as_bytes().to_vec());
        }
        Self {
            files: Mutex::new(files),
            mutate_after_first_read: Mutex::new(None),
            fail_write_path: None,
        }
    }

    fn text(&self, path: &str) -> Option<String> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
    }
}

#[async_trait]
impl FileBackend for ToctouMemoryBackend {
    async fn read_file(&self, path: &RelativeResourcePath) -> Result<Vec<u8>, BackendError> {
        let mut guard = self.files.lock().unwrap();
        let data = guard
            .get(path.as_str())
            .cloned()
            .ok_or_else(|| BackendError::NotFound(path.as_str().to_owned()))?;
        let mut race = self.mutate_after_first_read.lock().unwrap();
        if race
            .as_ref()
            .is_some_and(|(target, _)| target == path.as_str())
        {
            if let Some((_, concurrent_bytes)) = race.take() {
                guard.insert(path.as_str().to_owned(), concurrent_bytes);
            }
        }
        Ok(data)
    }

    async fn write_file(
        &self,
        path: &RelativeResourcePath,
        content: Vec<u8>,
        _create_parents: bool,
        overwrite: bool,
    ) -> Result<(), BackendError> {
        if self.fail_write_path.as_deref() == Some(path.as_str()) {
            return Err(BackendError::Io("simulated write failure".to_owned()));
        }
        let mut guard = self.files.lock().unwrap();
        if !overwrite && guard.contains_key(path.as_str()) {
            return Err(BackendError::AlreadyExists(path.as_str().to_owned()));
        }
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
        guard.insert(to.as_str().to_owned(), data);
        Ok(())
    }
}

#[tokio::test]
async fn replace_mode_applies_exact_fuzzy_and_replace_all_with_indentation_preservation() {
    let ws = TempWorkspace::new("replace-ok");
    let source = "fn greet() {\n    let msg = \"hello\";\n    println!(\"{msg}\");\n}\n\nfn repeat() {\n    let tag = \"old\";\n    let copy = \"old\";\n}\n";
    fs::write(ws.dir.join("lib.rs"), source).unwrap();

    let (fence, broker) = make_broker(&ws.dir);
    let tool = HashlineEditTool::new();

    // 1. Exact single replacement + replace_all via tool JSON batch.
    let args = json!({
        "mode": "replace",
        "path": "lib.rs",
        "edits": [
            {
                "old_string": "    let msg = \"hello\";",
                "new_string": "    let msg = \"bonjour\";"
            },
            {
                "old_string": "\"old\"",
                "new_string": "\"fresh\"",
                "replace_all": true
            }
        ]
    });
    let out = tool
        .execute(make_tool_invocation(args, &fence), make_ctx(broker.clone()))
        .await
        .unwrap();
    assert!(!out.is_error, "replace failed: {}", first_text(&out));
    assert_eq!(out.details_json["mode"], "replace");
    assert_eq!(out.details_json["diff_previews"][0]["added_lines"], 3);
    assert_eq!(out.details_json["diff_previews"][0]["removed_lines"], 3);

    let after = fs::read_to_string(ws.dir.join("lib.rs")).unwrap();
    assert!(after.contains("let msg = \"bonjour\";"));
    assert!(!after.contains("\"old\""));
    assert_eq!(after.matches("\"fresh\"").count(), 2);

    // 2. Bounded fuzzy indentation-shifted replacement preserves file indentation!
    let fuzzy_args = json!({
        "mode": "replace",
        "path": "lib.rs",
        "old_string": "let msg = \"bonjour\";\nprintln!(\"{msg}\");",
        "new_string": "let msg = \"salut\";\nprintln!(\"msg={msg}\");",
        "allow_fuzzy": true
    });
    let fuzzy_out = tool
        .execute(make_tool_invocation(fuzzy_args, &fence), make_ctx(broker))
        .await
        .unwrap();
    assert!(
        !fuzzy_out.is_error,
        "fuzzy replace failed: {}",
        first_text(&fuzzy_out)
    );
    let after_fuzzy = fs::read_to_string(ws.dir.join("lib.rs")).unwrap();
    assert!(
        after_fuzzy.contains("    let msg = \"salut\";\n    println!(\"msg={msg}\");"),
        "expected indentation preserved, got:\n{after_fuzzy}"
    );
}

#[test]
fn replace_mode_refuses_ambiguous_exact_and_fuzzy_matches_with_line_previews() {
    let dup_source = "fn alpha() {\n    let value = 1;\n}\n\nfn beta() {\n    let value = 1;\n}\n";
    let err = apply_replace_edits(
        "dup.rs",
        dup_source,
        &[ReplaceEdit {
            old_string: "    let value = 1;".to_owned(),
            new_string: "    let value = 2;".to_owned(),
            replace_all: false,
        }],
        true,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap_err();
    assert_eq!(err.kind, Rejection::AmbiguousMatch);
    assert!(err.message.contains("found 2 exact occurrences"));
    assert!(err.message.contains("lines: 2, 6"));
    assert!(err.message.contains("> 2 |"));

    // Ambiguous fuzzy match (two near-identical lines without dominant winner) must also refuse!
    let fuzzy_dup = "let configuration_alpha = compute_value(100);\nlet configuration_bravo = compute_value(100);\n";
    let fuzzy_err = apply_replace_edits(
        "fuzzy.rs",
        fuzzy_dup,
        &[ReplaceEdit {
            old_string: "let configuration_charl = compute_value(100);".to_owned(),
            new_string: "let replaced = 0;".to_owned(),
            replace_all: false,
        }],
        true,
        0.80,
    )
    .unwrap_err();
    assert_eq!(fuzzy_err.kind, Rejection::AmbiguousMatch);

    // Missing snippet reports closest line hint.
    let miss_err = apply_replace_edits(
        "dup.rs",
        dup_source,
        &[ReplaceEdit {
            old_string: "let value = 99999;".to_owned(),
            new_string: "let value = 0;".to_owned(),
            replace_all: false,
        }],
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap_err();
    assert_eq!(miss_err.kind, Rejection::NoMatch);
    assert!(miss_err.message.contains("Closest match is around line"));
}

#[tokio::test]
async fn patch_mode_applies_codex_multi_file_and_standard_unified_diff_atomically() {
    let ws = TempWorkspace::new("patch-multi");
    fs::write(
        ws.dir.join("keep.rs"),
        "fn a() -> i32 {\n    1\n}\n\nfn b() -> i32 {\n    2\n}\n",
    )
    .unwrap();
    fs::write(ws.dir.join("old.txt"), "obsolete\n").unwrap();
    fs::write(ws.dir.join("rename_me.txt"), "hello world\n").unwrap();

    let (fence, broker) = make_broker(&ws.dir);
    let tool = HashlineEditTool::new();

    // 1. Codex multi-file `*** Begin Patch` envelope (update multi-hunk + move + create + delete).
    let codex_patch = "\
*** Begin Patch
*** Update File: keep.rs
@@ fn a() -> i32 {
-    1
+    10
@@ fn b() -> i32 {
-    2
+    20
*** Update File: rename_me.txt
*** Move to: renamed/file.txt
@@
-hello world
+hello moved world
*** Add File: created.txt
+brand new line 1
+brand new line 2
*** Delete File: old.txt
*** End Patch
";
    let out = tool
        .execute(
            make_tool_invocation(json!({ "mode": "patch", "patch": codex_patch }), &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "codex patch failed: {}", first_text(&out));
    assert_eq!(out.details_json["mode"], "patch");
    assert_eq!(out.details_json["file_count"], 4);

    assert_eq!(
        fs::read_to_string(ws.dir.join("keep.rs")).unwrap(),
        "fn a() -> i32 {\n    10\n}\n\nfn b() -> i32 {\n    20\n}\n"
    );
    assert!(!ws.dir.join("old.txt").exists());
    assert!(!ws.dir.join("rename_me.txt").exists());
    assert_eq!(
        fs::read_to_string(ws.dir.join("renamed/file.txt")).unwrap(),
        "hello moved world\n"
    );
    assert_eq!(
        fs::read_to_string(ws.dir.join("created.txt")).unwrap(),
        "brand new line 1\nbrand new line 2\n"
    );

    // 2. Standard unified diff (`diff --git` with `@@ -old +new @@` coordinates).
    let unified = "\
diff --git a/created.txt b/created.txt
--- a/created.txt
+++ b/created.txt
@@ -1,2 +1,3 @@
 brand new line 1
-brand new line 2
+updated line 2
+added line 3
";
    let out_u = tool
        .execute(
            make_tool_invocation(json!({ "mode": "patch", "patch": unified }), &fence),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(
        !out_u.is_error,
        "unified diff failed: {}",
        first_text(&out_u)
    );
    assert_eq!(
        fs::read_to_string(ws.dir.join("created.txt")).unwrap(),
        "brand new line 1\nupdated line 2\nadded line 3\n"
    );
}

#[tokio::test]
async fn patch_mode_refuses_ambiguous_hunk_and_rolls_back_on_partial_commit_failure() {
    let backend = ToctouMemoryBackend::new(&[
        ("first.rs", "let x = 1;\n"),
        ("second.rs", "let y = 1;\n"),
        ("dup.rs", "step();\nother();\nstep();\n"),
    ]);
    let store = EditStore::new();

    // Ambiguous hunk without unique line hint must be refused cleanly.
    let ambig = "\
*** Begin Patch
*** Update File: dup.rs
@@
-step();
+replaced();
*** End Patch
";
    let err = apply_edit_transactional(
        &EditInput::Script {
            content: ambig.to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Patch),
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    let PatchExecError::Edit(edit_err) = err else {
        panic!("expected semantic AmbiguousMatch");
    };
    assert_eq!(edit_err.kind, Rejection::AmbiguousMatch);
    assert_eq!(
        backend.text("dup.rs").unwrap(),
        "step();\nother();\nstep();\n"
    );

    // Partial write failure rolls back earlier file in multi-file patch.
    let mut failing =
        ToctouMemoryBackend::new(&[("first.rs", "let x = 1;\n"), ("second.rs", "let y = 1;\n")]);
    failing.fail_write_path = Some("second.rs".to_owned());
    let multi = "\
*** Begin Patch
*** Update File: first.rs
@@
-let x = 1;
+let x = 99;
*** Update File: second.rs
@@
-let y = 1;
+let y = 99;
*** End Patch
";
    assert!(
        apply_edit_transactional(
            &EditInput::Script {
                content: multi.to_owned(),
                default_path: None,
            },
            &EditOptions::with_mode(EditMode::Patch),
            &failing,
            &store,
        )
        .await
        .is_err()
    );
    assert_eq!(failing.text("first.rs").unwrap(), "let x = 1;\n");
    assert_eq!(failing.text("second.rs").unwrap(), "let y = 1;\n");
}

#[tokio::test]
async fn patch_mode_refuses_diffs_that_do_not_show_the_current_file() {
    const CHANGED: &str = "alpha\nchanged since the diff\n";
    let insert_at_line = "--- a/a.txt\n+++ b/a.txt\n@@ -1,0 +2,1 @@\n+inserted\n";
    let delete_old = "--- a/a.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-alpha\n-beta\n";
    let delete_part = "--- a/a.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-alpha\n";
    let store = EditStore::new();
    let options = EditOptions::with_mode(EditMode::Patch);
    let script = |content: &str| EditInput::Script {
        content: content.to_owned(),
        default_path: None,
    };

    for diff in [insert_at_line, delete_old, delete_part] {
        let backend = ToctouMemoryBackend::new(&[("a.txt", CHANGED)]);
        let error = apply_edit_transactional(&script(diff), &options, &backend, &store)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, PatchExecError::Edit(edit) if edit.kind == Rejection::NoMatch),
            "{diff}"
        );
        assert_eq!(backend.text("a.txt").unwrap(), CHANGED, "{diff}");
    }

    let backend = ToctouMemoryBackend::new(&[("a.txt", "alpha\nbeta\n")]);
    apply_edit_transactional(&script(delete_old), &options, &backend, &store)
        .await
        .unwrap();
    assert_eq!(backend.text("a.txt"), None);
}

#[tokio::test]
async fn sloppy_mode_replaces_whitespace_shifted_blocks_with_ellipsis_gap_and_refuses_ambiguity() {
    let ws = TempWorkspace::new("sloppy");
    let source = "\
mod demo {
    pub fn calculate(input: i32) -> i32 {
        let step_one = input + 1;
        let step_two = step_one * 2;
        step_two
    }

    pub fn helper() -> i32 {
        0
    }
}
";
    fs::write(ws.dir.join("calc.rs"), source).unwrap();

    let (fence, broker) = make_broker(&ws.dir);
    let tool = HashlineEditTool::new();

    // Anchor has stripped indentation and uses `…` to elide interior lines; also inserts after helper.
    let sloppy_script = "\
@@:open calc.rs
@@:find
pub fn calculate(input: i32) -> i32 {
…
step_two
}
@@:rep
pub fn calculate(input: i32) -> i32 {
    input * 10
}
@@:find
pub fn helper() -> i32 {
    0
}
@@:after

pub fn extra() -> i32 {
    99
}
";
    let out = tool
        .execute(
            make_tool_invocation(json!({ "mode": "sloppy", "patch": sloppy_script }), &fence),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "sloppy edit failed: {}", first_text(&out));
    assert_eq!(out.details_json["mode"], "sloppy");

    let updated = fs::read_to_string(ws.dir.join("calc.rs")).unwrap();
    assert!(
        updated.contains("    pub fn calculate(input: i32) -> i32 {\n        input * 10\n    }")
    );
    assert!(updated.contains("    pub fn extra() -> i32 {\n        99\n    }"));

    // Ambiguous anchor in sloppy mode must be refused.
    let sections = parse_sloppy_sections(
        "@@:open d.rs\n@@:find\nlet x = 1;\n@@:rep\nlet x = 2;\n",
        None,
    )
    .unwrap();
    let err = apply_sloppy_operations(
        "d.rs",
        "let x = 1;\nlet y = 0;\nlet x = 1;\n",
        &sections[0].operations,
    )
    .unwrap_err();
    assert_eq!(err.kind, Rejection::AmbiguousMatch);
}

#[tokio::test]
async fn magic_mode_autodetects_all_formats_and_fails_closed_on_ambiguous_input() {
    let ws = TempWorkspace::new("magic");
    fs::write(ws.dir.join("app.txt"), "alpha\nbeta\ngamma\n").unwrap();
    let (fence, broker) = make_broker(&ws.dir);
    let tool = HashlineEditTool::new();

    // 1. Magic detects Hashline.
    let tag1 = file_hash("alpha\nbeta\ngamma\n");
    let hashline_in = format!("[app.txt#{tag1}]\nPUT 1.=1:\n+ALPHA\n");
    assert_eq!(
        detect_edit_format(&hashline_in, false).unwrap().format,
        DetectedEditFormat::Hashline
    );
    let out1 = tool
        .execute(
            make_tool_invocation(json!({ "mode": "magic", "patch": hashline_in }), &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(
        !out1.is_error,
        "magic hashline failed: {}",
        first_text(&out1)
    );
    assert_eq!(out1.details_json["mode"], "hashline");

    // 2. Magic detects unified diff Patch.
    let diff_in = "--- a/app.txt\n+++ b/app.txt\n@@ -1,3 +1,3 @@\n ALPHA\n-beta\n+BETA\n gamma\n";
    assert_eq!(
        detect_edit_format(diff_in, false).unwrap().format,
        DetectedEditFormat::Patch
    );
    let out2 = tool
        .execute(
            make_tool_invocation(json!({ "mode": "magic", "patch": diff_in }), &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!out2.is_error, "magic patch failed: {}", first_text(&out2));
    assert_eq!(out2.details_json["mode"], "patch");

    // 3. Magic detects Sloppy.
    let sloppy_in = "@@:open app.txt\n@@:find\ngamma\n@@:rep\nGAMMA\n";
    assert_eq!(
        detect_edit_format(sloppy_in, false).unwrap().format,
        DetectedEditFormat::Sloppy
    );
    let out3 = tool
        .execute(
            make_tool_invocation(json!({ "mode": "magic", "patch": sloppy_in }), &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!out3.is_error, "magic sloppy failed: {}", first_text(&out3));
    assert_eq!(out3.details_json["mode"], "sloppy");

    // 4. Magic detects Replace (`<<<<<<< SEARCH` block).
    let replace_in = "FILE: app.txt\n<<<<<<< SEARCH\nALPHA\n=======\nOMEGA\n>>>>>>> REPLACE\n";
    assert_eq!(
        detect_edit_format(replace_in, false).unwrap().format,
        DetectedEditFormat::Replace
    );
    let out4 = tool
        .execute(
            make_tool_invocation(json!({ "mode": "magic", "patch": replace_in }), &fence),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(
        !out4.is_error,
        "magic replace failed: {}",
        first_text(&out4)
    );
    assert_eq!(out4.details_json["mode"], "replace");
    assert_eq!(
        fs::read_to_string(ws.dir.join("app.txt")).unwrap(),
        "OMEGA\nBETA\nGAMMA\n"
    );

    // 5. Magic fails closed on mixed formats or prose.
    let mixed =
        "*** Begin Patch\n*** Update File: a.txt\n[a.txt#1234]\nPUT 1.=1:\n+x\n*** End Patch\n";
    assert_eq!(
        detect_edit_format(mixed, false).unwrap_err().kind,
        Rejection::Parse
    );
    assert_eq!(
        detect_edit_format("please change line 1 to hello", false)
            .unwrap_err()
            .kind,
        Rejection::Parse
    );
}

#[test]
fn structural_block_resolution_classifies_items_and_expands_enclosing_interior_lines() {
    let rust_src = "\
#[derive(Debug)]
pub struct Widget {
    count: usize,
}

impl Widget {
    pub fn increment(&mut self) {
        self.count += 1;
    }
}
";
    let struct_span = resolve_block_at("widget.rs", rust_src, 1).unwrap();
    assert_eq!((struct_span.start, struct_span.end), (1, 4));
    assert_eq!(struct_span.kind, "struct");

    let impl_span = resolve_block_at("widget.rs", rust_src, 6).unwrap();
    assert_eq!((impl_span.start, impl_span.end), (6, 10));
    assert_eq!(impl_span.kind, "impl");

    // Expanding an interior line inside `increment` finds the tightest enclosing function!
    let inner = resolve_enclosing_block_at("widget.rs", rust_src, 8).unwrap();
    assert_eq!((inner.span.start, inner.span.end), (7, 9));
    assert_eq!(inner.structural_kind, StructuralBlockKind::Function);
    assert_eq!(inner.header_line, "pub fn increment(&mut self) {");

    // Expanding a Python interior line finds its enclosing function!
    let py_src = "class Calc:\n    def add(self, left, right):\n        return left + right\n";
    let py_inner = resolve_enclosing_block_at("calc.py", py_src, 3).unwrap();
    assert_eq!((py_inner.span.start, py_inner.span.end), (2, 3));
    assert_eq!(py_inner.structural_kind, StructuralBlockKind::Function);
}

#[tokio::test]
async fn diff_preview_reports_counts_enclosing_headers_truncation_and_dry_run_safety() {
    let old_code = "\
pub fn alpha() -> i32 {
    let a = 1;
    let b = 2;
    let c = 3;
    a + b + c
}

pub fn beta() -> i32 {
    let x = 10;
    let y = 20;
    let z = 30;
    x + y + z
}
";
    let new_code = "\
pub fn alpha() -> i32 {
    let a = 100;
    let b = 2;
    let c = 3;
    a + b + c
}

pub fn beta() -> i32 {
    let x = 10;
    let y = 200;
    let z = 30;
    let extra = 5;
    x + y + z + extra
}
";
    let preview = build_edit_diff_preview(
        "math.rs",
        "math.rs",
        old_code,
        new_code,
        &EditDiffPreviewOptions::default(),
    );
    assert_eq!(preview.added_lines, 4);
    assert_eq!(preview.removed_lines, 3);
    assert_eq!(preview.first_changed_line, Some(2));
    assert!(!preview.truncated);
    assert_eq!(preview.hunks.len(), 2);
    assert_eq!(
        preview.hunks[0].enclosing_header.as_deref(),
        Some("pub fn alpha() -> i32 {")
    );
    assert_eq!(
        preview.hunks[1].enclosing_header.as_deref(),
        Some("pub fn beta() -> i32 {")
    );
    assert!(
        preview.hunks[0]
            .lines
            .iter()
            .any(|line| line.kind == DiffLineKind::Added && line.text.contains("100"))
    );

    // Bounded truncation caps emitted hunks/lines while preserving exact total counts!
    let tight = build_edit_diff_preview(
        "math.rs",
        "math.rs",
        old_code,
        new_code,
        &EditDiffPreviewOptions {
            context_lines: 1,
            max_hunks: 1,
            max_lines: 4,
            max_bytes: 512,
            include_enclosing_header: true,
        },
    );
    assert!(tight.truncated);
    assert_eq!(tight.added_lines, 4);
    assert_eq!(tight.removed_lines, 3);
    assert!(tight.omitted_hunks >= 1 || tight.omitted_lines >= 1);
    assert!(tight.rendered_unified.contains("preview truncated"));

    // Dry-run `preview_edit_transactional` + tool `preview_only: true` never mutates disk!
    let ws = TempWorkspace::new("dry-run");
    fs::write(ws.dir.join("math.rs"), old_code).unwrap();
    let (fence, broker) = make_broker(&ws.dir);
    let tool = HashlineEditTool::new();

    let dry_out = tool
        .execute(
            make_tool_invocation(
                json!({
                    "mode": "replace",
                    "path": "math.rs",
                    "old_string": "let a = 1;",
                    "new_string": "let a = 999;",
                    "preview_only": true
                }),
                &fence,
            ),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(!dry_out.is_error);
    assert_eq!(dry_out.details_json["preview_only"], true);
    assert_eq!(dry_out.details_json["diff_previews"][0]["added_lines"], 1);
    assert_eq!(
        fs::read_to_string(ws.dir.join("math.rs")).unwrap(),
        old_code
    );

    let backend = ToctouMemoryBackend::new(&[("math.rs", old_code)]);
    let store = EditStore::new();
    let previews = preview_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "math.rs".to_owned(),
            edits: vec![ReplaceEdit {
                old_string: "let a = 1;".to_owned(),
                new_string: "let a = 999;".to_owned(),
                replace_all: false,
            }],
            allow_fuzzy: true,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
        }),
        &EditOptions::with_mode(EditMode::Replace),
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(previews.len(), 1);
    assert_eq!(backend.text("math.rs").unwrap(), old_code);
}

#[tokio::test]
async fn auto_repair_rebases_drifted_hashline_anchors_and_refuses_ambiguity() {
    let store = EditStore::new();
    let original = "fn one() {\n    let a = 1;\n}\n\nfn target() {\n    let answer = 41;\n}\n";
    let old_tag = store.record_read("main.rs", original, None);

    // Three header lines inserted above -> `fn target()` and line 6 drifted by +3 lines!
    let drifted = "// banner 1\n// banner 2\n// banner 3\nfn one() {\n    let a = 1;\n}\n\nfn target() {\n    let answer = 41;\n}\n";
    let stale_patch = format!("[main.rs#{old_tag}]\nPUT 6.=6:\n+    let answer = 42;\n");

    let repairer = EditAutoRepair::new(AutoRepairConfig::default());
    let outcome = repairer.repair_hashline_patch(&stale_patch, "main.rs", drifted, &store);
    let AutoRepairOutcome::Repaired {
        repaired_patch,
        notes,
    } = outcome
    else {
        panic!("expected unambiguous repair, got {outcome:?}");
    };
    assert!(repaired_patch.contains(&format!("[main.rs#{}]", file_hash(drifted))));
    assert!(repaired_patch.contains("PUT 9.=9:"));
    assert!(notes.iter().any(|note| matches!(
        note.kind,
        RepairChangeKind::LineAnchorShifted {
            old_line: 6,
            new_line: 9,
            delta: 3
        }
    )));

    // Execute via `HashlineEditTool` with `auto_repair: true`!
    let ws = TempWorkspace::new("auto-repair");
    fs::write(ws.dir.join("main.rs"), drifted).unwrap();
    let (fence, broker) = make_broker(&ws.dir);
    let tool = HashlineEditTool::with_store(store.clone());

    let tool_out = tool
        .execute(
            make_tool_invocation(json!({ "patch": stale_patch, "auto_repair": true }), &fence),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(
        !tool_out.is_error,
        "tool auto-repair failed: {}",
        first_text(&tool_out)
    );
    assert!(
        tool_out.details_json["repair_notes"]
            .as_array()
            .unwrap()
            .len()
            >= 2
    );
    assert!(
        fs::read_to_string(ws.dir.join("main.rs"))
            .unwrap()
            .contains("let answer = 42;")
    );

    // Ambiguous repeated identical blocks MUST be refused (never silently corrupted!).
    let ambig_orig = "same_line();\nother();\n";
    let ambig_tag = store.record_read("ambig.rs", ambig_orig, None);
    let ambig_drifted = "// top\nsame_line();\nother();\n// mid\nsame_line();\nother();\n";
    let ambig_patch = format!("[ambig.rs#{ambig_tag}]\nPUT 1.=1:\n+changed();\n");
    let refused = repairer.repair_hashline_patch(&ambig_patch, "ambig.rs", ambig_drifted, &store);
    assert!(
        matches!(
            refused,
            AutoRepairOutcome::Refused {
                kind: Rejection::AmbiguousMatch,
                ..
            }
        ),
        "expected AmbiguousMatch refusal, got {refused:?}"
    );

    // Missing prior snapshot provenance MUST refuse cleanly.
    let unknown_patch = "[unknown.rs#BEEF]\nPUT 1.=1:\n+x\n";
    let no_snap = repairer.repair_hashline_patch(unknown_patch, "unknown.rs", "hello\n", &store);
    assert!(matches!(
        no_snap,
        AutoRepairOutcome::Refused {
            kind: Rejection::TagMismatch,
            ..
        }
    ));

    // Replace-snippet whitespace repair succeeds uniquely and refuses ambiguous whitespace hits.
    let repaired_pair = repairer
        .repair_replace_snippet(
            "ws.rs",
            "fn f() {\n    let   total = 1;\n}\n",
            "let total = 1;",
            "let total = 2;",
        )
        .unwrap()
        .expect("should repair single whitespace drift");
    assert_eq!(repaired_pair.old_string, "    let   total = 1;");
    assert_eq!(repaired_pair.new_string, "    let total = 2;");

    let ambig_ws = repairer
        .repair_replace_snippet(
            "ws.rs",
            "    let   total = 1;\n    let   total = 1;\n",
            "let total = 1;",
            "let total = 2;",
        )
        .unwrap_err();
    assert_eq!(ambig_ws.kind, Rejection::AmbiguousMatch);
}

#[tokio::test]
async fn notebook_cell_replace_insert_delete_preserves_metadata_and_refuses_invalid_inputs() {
    let sample_ipynb = r##"{
 "cells": [
  {
   "cell_type": "markdown",
   "id": "intro-cell",
   "metadata": {
    "tags": [
     "title"
    ]
   },
   "source": [
    "# Experiment\n",
    "Initial notes"
   ]
  },
  {
   "cell_type": "code",
   "execution_count": 5,
   "id": "compute-cell",
   "metadata": {
    "collapsed": false
   },
   "outputs": [
    {
     "name": "stdout",
     "output_type": "stream",
     "text": [
      "42\n"
     ]
    }
   ],
   "source": [
    "print(42)\n"
   ]
  }
 ],
 "metadata": {
  "kernelspec": {
   "display_name": "Python 3",
   "language": "python",
   "name": "python3"
  }
 },
 "nbformat": 4,
 "nbformat_minor": 5
}
"##;

    // 1. Replace code cell by cell ID: preserves top-level kernelspec, cell metadata, execution_count & outputs!
    let replaced = edit_notebook_cell(
        "analysis.ipynb",
        sample_ipynb,
        &NotebookCellEditOp::Replace {
            selector: CellSelector::Id("compute-cell".to_owned()),
            source: "result = 6 * 7\nprint(result)\n".to_owned(),
            cell_type: None,
        },
    )
    .unwrap();
    assert_eq!(replaced.affected_index, 1);
    assert_eq!(replaced.affected_cell_id.as_deref(), Some("compute-cell"));
    assert!(replaced.diff_preview.added_lines > 0);
    let parsed_after_rep: Value = serde_json::from_str(&replaced.json).unwrap();
    assert_eq!(
        parsed_after_rep["metadata"]["kernelspec"]["name"],
        "python3"
    );
    assert_eq!(parsed_after_rep["cells"][1]["execution_count"], 5);
    assert_eq!(parsed_after_rep["cells"][1]["outputs"][0]["name"], "stdout");
    assert_eq!(
        parsed_after_rep["cells"][1]["source"],
        json!(["result = 6 * 7\n", "print(result)\n"])
    );

    // 2. Insert a new markdown cell immediately after `intro-cell`: generates valid unique nbformat 4.5 ID!
    let inserted = edit_notebook_cell(
        "analysis.ipynb",
        &replaced.json,
        &NotebookCellEditOp::Insert {
            index: None,
            after_id: Some("intro-cell".to_owned()),
            cell_type: NotebookCellType::Markdown,
            source: "## Methods\n".to_owned(),
            cell_id: None,
        },
    )
    .unwrap();
    assert_eq!(inserted.cell_count, 3);
    assert_eq!(inserted.affected_index, 1);
    let new_id = inserted.affected_cell_id.clone().expect("nbformat 4.5 ID");
    assert!(!new_id.is_empty() && new_id != "intro-cell" && new_id != "compute-cell");
    let parsed_after_ins: Value = serde_json::from_str(&inserted.json).unwrap();
    assert_eq!(parsed_after_ins["cells"][1]["cell_type"], "markdown");
    assert!(parsed_after_ins["cells"][1].get("outputs").is_none());

    // 3. Delete cell by index.
    let deleted = edit_notebook_cell(
        "analysis.ipynb",
        &inserted.json,
        &NotebookCellEditOp::Delete {
            selector: CellSelector::Index(0),
        },
    )
    .unwrap();
    assert_eq!(deleted.cell_count, 2);
    assert_eq!(deleted.affected_cell_id.as_deref(), Some("intro-cell"));

    // 4. Error refusals: malformed JSON, missing cell ID, out-of-range index, duplicate cell IDs.
    assert_eq!(
        edit_notebook_cell(
            "bad.ipynb",
            "{not valid json",
            &NotebookCellEditOp::Delete {
                selector: CellSelector::Index(0),
            },
        )
        .unwrap_err()
        .kind,
        Rejection::InvalidNotebook
    );
    assert_eq!(
        edit_notebook_cell(
            "analysis.ipynb",
            sample_ipynb,
            &NotebookCellEditOp::Delete {
                selector: CellSelector::Id("nonexistent".to_owned()),
            },
        )
        .unwrap_err()
        .kind,
        Rejection::NoMatch
    );
    assert_eq!(
        edit_notebook_cell(
            "analysis.ipynb",
            sample_ipynb,
            &NotebookCellEditOp::Delete {
                selector: CellSelector::Index(99),
            },
        )
        .unwrap_err()
        .kind,
        Rejection::OutOfRange
    );

    let dup_ids_nb = r#"{"cells":[{"cell_type":"code","id":"dup","metadata":{},"source":[]},{"cell_type":"code","id":"dup","metadata":{},"source":[]}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#;
    assert_eq!(
        edit_notebook_cell(
            "dup.ipynb",
            dup_ids_nb,
            &NotebookCellEditOp::Delete {
                selector: CellSelector::Id("dup".to_owned()),
            },
        )
        .unwrap_err()
        .kind,
        Rejection::AmbiguousMatch
    );

    // 5. Brokered `HashlineEditTool` invocation with `notebook_edit`.
    let ws = TempWorkspace::new("notebook-tool");
    fs::write(ws.dir.join("study.ipynb"), sample_ipynb).unwrap();
    let (fence, broker) = make_broker(&ws.dir);
    let tool = HashlineEditTool::new();
    let out = tool
        .execute(
            make_tool_invocation(
                json!({
                    "path": "study.ipynb",
                    "notebook_edit": {
                        "op": "insert",
                        "index": 2,
                        "cell_type": "code",
                        "source": "assert True\n",
                        "cell_id": "check-cell"
                    }
                }),
                &fence,
            ),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "notebook tool failed: {}", first_text(&out));
    let on_disk: Value =
        serde_json::from_str(&fs::read_to_string(ws.dir.join("study.ipynb")).unwrap()).unwrap();
    assert_eq!(on_disk["cells"].as_array().unwrap().len(), 3);
    assert_eq!(on_disk["cells"][2]["id"], "check-cell");
    assert_eq!(on_disk["cells"][2]["source"], json!(["assert True\n"]));
}

#[tokio::test]
async fn toctou_concurrent_modification_is_refused_across_alternate_modes() {
    let store = EditStore::new();

    // 1. Replace mode TOCTOU refusal.
    let replace_backend = ToctouMemoryBackend::new(&[("a.rs", "let val = 1;\n")]);
    *replace_backend.mutate_after_first_read.lock().unwrap() =
        Some(("a.rs".to_owned(), b"let val = 777;\n".to_vec()));
    let rep_err = apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "a.rs".to_owned(),
            edits: vec![ReplaceEdit {
                old_string: "let val = 1;".to_owned(),
                new_string: "let val = 2;".to_owned(),
                replace_all: false,
            }],
            allow_fuzzy: true,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
        }),
        &EditOptions::with_mode(EditMode::Replace),
        &replace_backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        rep_err,
        PatchExecError::Edit(err) if err.kind == Rejection::TagMismatch
    ));
    assert_eq!(replace_backend.text("a.rs").unwrap(), "let val = 777;\n");

    // 2. Patch mode TOCTOU refusal.
    let patch_backend = ToctouMemoryBackend::new(&[("b.rs", "let val = 1;\n")]);
    *patch_backend.mutate_after_first_read.lock().unwrap() =
        Some(("b.rs".to_owned(), b"let val = 888;\n".to_vec()));
    let patch_input =
        "*** Begin Patch\n*** Update File: b.rs\n@@\n-let val = 1;\n+let val = 2;\n*** End Patch\n";
    let parsed_check = parse_unified_or_apply_patch(patch_input).unwrap();
    assert_eq!(parsed_check.len(), 1);
    let patch_err = apply_edit_transactional(
        &EditInput::Script {
            content: patch_input.to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Patch),
        &patch_backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        patch_err,
        PatchExecError::Edit(err) if err.kind == Rejection::TagMismatch
    ));
    assert_eq!(patch_backend.text("b.rs").unwrap(), "let val = 888;\n");

    // 3. Sloppy mode TOCTOU refusal.
    let sloppy_backend = ToctouMemoryBackend::new(&[("c.rs", "let val = 1;\n")]);
    *sloppy_backend.mutate_after_first_read.lock().unwrap() =
        Some(("c.rs".to_owned(), b"let val = 999;\n".to_vec()));
    let sloppy_err = apply_edit_transactional(
        &EditInput::Script {
            content: "@@:open c.rs\n@@:find\nlet val = 1;\n@@:rep\nlet val = 2;\n".to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Sloppy),
        &sloppy_backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        sloppy_err,
        PatchExecError::Edit(err) if err.kind == Rejection::TagMismatch
    ));
    assert_eq!(sloppy_backend.text("c.rs").unwrap(), "let val = 999;\n");

    // 4. Notebook mode TOCTOU refusal.
    let nb_orig = r#"{"cells":[{"cell_type":"markdown","id":"m1","metadata":{},"source":["hi"]}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#;
    let nb_concurrent = r#"{"cells":[{"cell_type":"markdown","id":"m1","metadata":{},"source":["concurrent"]}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#;
    let nb_backend = ToctouMemoryBackend::new(&[("n.ipynb", nb_orig)]);
    *nb_backend.mutate_after_first_read.lock().unwrap() =
        Some(("n.ipynb".to_owned(), nb_concurrent.as_bytes().to_vec()));
    let nb_err = edit_notebook_cell_transactional(
        "n.ipynb",
        &NotebookCellEditOp::Replace {
            selector: CellSelector::Index(0),
            source: "updated".to_owned(),
            cell_type: None,
        },
        &nb_backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        nb_err,
        PatchExecError::Edit(err) if err.kind == Rejection::TagMismatch
    ));
    assert_eq!(nb_backend.text("n.ipynb").unwrap(), nb_concurrent);
}

#[tokio::test]
async fn alternate_modes_preserve_bom_crlf_and_handle_edge_cases() {
    // 1. Replace mode preserves UTF-8 BOM & CRLF endings and rejects invalid fuzzy_threshold.
    let backend = ToctouMemoryBackend::new(&[("win.txt", "\u{FEFF}first\r\nsecond\r\n")]);
    let store = EditStore::new();
    let outcome = apply_edit_transactional(
        &EditInput::Replace(ReplaceRequest {
            path: "win.txt".to_owned(),
            edits: vec![ReplaceEdit {
                old_string: "second".to_owned(),
                new_string: "SECOND".to_owned(),
                replace_all: false,
            }],
            allow_fuzzy: true,
            fuzzy_threshold: DEFAULT_FUZZY_THRESHOLD,
        }),
        &EditOptions::with_mode(EditMode::Replace),
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(outcome.resolved_mode(), EditMode::Replace);
    assert_eq!(outcome.diff_previews().len(), 1);
    assert_eq!(
        backend.text("win.txt").unwrap(),
        "\u{FEFF}first\r\nSECOND\r\n"
    );

    let bad_threshold = apply_replace_edits(
        "win.txt",
        "first\n",
        &[ReplaceEdit {
            old_string: "first".to_owned(),
            new_string: "second".to_owned(),
            replace_all: false,
        }],
        true,
        0.10,
    )
    .unwrap_err();
    assert_eq!(bad_threshold.kind, Rejection::InvalidInput);

    // 2. Patch mode supports heredoc wrapper and `\ No newline at end of file`.
    let no_nl_backend = ToctouMemoryBackend::new(&[("raw.txt", "line1\nline2")]);
    let heredoc_patch = "<<'EOF'\n*** Begin Patch\n*** Update File: raw.txt\n@@\n line1\n-line2\n\\ No newline at end of file\n+line2_updated\n\\ No newline at end of file\n*** End Patch\nEOF\n";
    apply_edit_transactional(
        &EditInput::Script {
            content: heredoc_patch.to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Patch),
        &no_nl_backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(
        no_nl_backend.text("raw.txt").unwrap(),
        "line1\nline2_updated"
    );

    // 3. Sloppy mode deletes on empty `@@:rep`, handles column-zero escaped `\@@:find`, and refuses generic anchors.
    let sloppy_src = "fn demo() {\n@@:find\n    remove_me();\n}\n";
    let sections = parse_sloppy_sections(
        "@@:open demo.rs\n@@:find\n\\@@:find\n@@:rep\n// kept\n@@:find\nremove_me();\n@@:rep\n",
        None,
    )
    .unwrap();
    let (sloppy_after, _) =
        apply_sloppy_operations("demo.rs", sloppy_src, &sections[0].operations).unwrap();
    assert_eq!(sloppy_after, "fn demo() {\n// kept\n}\n");

    let generic_ops =
        parse_sloppy_sections("@@:open x.rs\n@@:find\n{\n}\n@@:rep\n{}\n", None).unwrap();
    let generic_err =
        apply_sloppy_operations("x.rs", "{\n}\n", &generic_ops[0].operations).unwrap_err();
    assert_eq!(generic_err.kind, Rejection::InvalidInput);

    // 4. Notebook cell type conversion code <-> markdown and nbformat 4.4 no-id preservation.
    let nb44 = r#"{"cells":[{"cell_type":"code","execution_count":3,"metadata":{},"outputs":[{"output_type":"stream","name":"stdout","text":["x"]}],"source":["x = 1"]}],"metadata":{},"nbformat":4,"nbformat_minor":4}"#;
    let to_md = edit_notebook_cell(
        "legacy.ipynb",
        nb44,
        &NotebookCellEditOp::Replace {
            selector: CellSelector::Index(0),
            source: "# Converted".to_owned(),
            cell_type: Some(NotebookCellType::Markdown),
        },
    )
    .unwrap();
    let md_val: Value = serde_json::from_str(&to_md.json).unwrap();
    assert_eq!(md_val["cells"][0]["cell_type"], "markdown");
    assert!(md_val["cells"][0].get("execution_count").is_none());
    assert!(md_val["cells"][0].get("outputs").is_none());

    let inserted44 = edit_notebook_cell(
        "legacy.ipynb",
        &to_md.json,
        &NotebookCellEditOp::Insert {
            index: None,
            after_id: None,
            cell_type: NotebookCellType::Code,
            source: "y = 2".to_owned(),
            cell_id: None,
        },
    )
    .unwrap();
    let ins_val: Value = serde_json::from_str(&inserted44.json).unwrap();
    assert!(ins_val["cells"][1].get("id").is_none());
    assert_eq!(ins_val["cells"][1]["execution_count"], Value::Null);
    assert_eq!(ins_val["cells"][1]["outputs"], json!([]));

    // 5. Auto-repair refuses drift beyond `max_line_drift`.
    let tight_repair = EditAutoRepair::new(AutoRepairConfig {
        max_line_drift: 2,
        allow_whitespace_repair: true,
        allow_stale_tag_rebase: true,
    });
    let orig_tag = store.record_read("drift.rs", "target_line();\n", None);
    let far_drifted = "a\nb\nc\nd\ne\ntarget_line();\n";
    let far_patch = format!("[drift.rs#{orig_tag}]\nPUT 1.=1:\n+updated();\n");
    assert!(matches!(
        tight_repair.repair_hashline_patch(&far_patch, "drift.rs", far_drifted, &store),
        AutoRepairOutcome::Refused {
            kind: Rejection::NoMatch,
            ..
        }
    ));
}
