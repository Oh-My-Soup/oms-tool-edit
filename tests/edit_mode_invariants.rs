//! Regression tests covering multi-mode editing safety invariants, fail-closed limits,
//! provenance enforcement, dry-run store isolation, patch/magic parsing, diff preview
//! accounting/performance, tool argument validation, and CRLF notebook preservation.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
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
    DetectedEditFormat, EditAutoRepair, EditDiffPreviewOptions, EditInput, EditMode, EditOptions,
    EditStore, FileBackend, HashlineEditTool, NotebookCellEditOp, PatchExecError, Rejection,
    ReplaceEdit, apply_edit_transactional, apply_patch_transactional, apply_replace_edits,
    apply_sloppy_operations, apply_unified_hunks, build_edit_diff_preview, detect_edit_format,
    edit_notebook_cell, file_hash, parse_sloppy_sections, parse_unified_or_apply_patch,
    preview_edit_transactional, unified_diff,
};
use serde_json::{Value, json};

struct TempWorkspace {
    dir: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "oms-tool-edit-inv-{label}-{}-{}",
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
struct MemoryBackend {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl MemoryBackend {
    fn new(entries: &[(&str, &str)]) -> Self {
        let mut files = BTreeMap::new();
        for &(path, text) in entries {
            files.insert(path.to_owned(), text.as_bytes().to_vec());
        }
        Self {
            files: Mutex::new(files),
        }
    }

    fn text(&self, path: &str) -> Option<String> {
        self.files
            .lock()
            .unwrap()
            .get(path)
            .map(|bytes| String::from_utf8(bytes.clone()).unwrap())
    }

    fn set(&self, path: &str, text: &str) {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), text.as_bytes().to_vec());
    }
}

#[async_trait]
impl FileBackend for MemoryBackend {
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

fn find_colliding_versions() -> (String, String, String) {
    let mut by_tag = HashMap::new();
    let (first, second) = (0u32..)
        .map(|num| format!("fn version_{num}() {{\n    let value = {num};\n}}\n"))
        .find_map(|text| {
            by_tag
                .insert(file_hash(&text), text.clone())
                .map(|earlier| (earlier, text))
        })
        .expect("16-bit tag space guarantees a collision");
    let tag = file_hash(&first);
    assert_eq!(tag, file_hash(&second));
    (first, second, tag)
}

#[test]
fn sloppy_rejects_overlapping_insertions_and_transitive_span_overlaps() {
    let source = "line_zero();\nline_one();\nline_two();\nline_three();\nline_four();\n";

    // Same-line `@@:before` and `@@:after` must be refused instead of duplicating the anchor.
    let same_line_script = "\
@@:open demo.rs
@@:find
line_two();
@@:before
before_two();
@@:find
line_two();
@@:after
after_two();
";
    let sections = parse_sloppy_sections(same_line_script, None).unwrap();
    let err = apply_sloppy_operations("demo.rs", source, &sections[0].operations).unwrap_err();
    assert_eq!(err.kind, Rejection::Overlap);

    // Transitive overlap: [0, 5) InsertBefore, [1, 2) InsertAfter, [3, 4) Replace.
    let transitive_script = "\
@@:open demo.rs
@@:find
line_zero();
…
line_four();
@@:before
header();
@@:find
line_one();
@@:after
after_one();
@@:find
line_three();
@@:rep
replaced_three();
";
    let trans_sections = parse_sloppy_sections(transitive_script, None).unwrap();
    let trans_err =
        apply_sloppy_operations("demo.rs", source, &trans_sections[0].operations).unwrap_err();
    assert_eq!(trans_err.kind, Rejection::Overlap);

    // Adjacent non-overlapping insertions work cleanly with zero duplication.
    let disjoint_script = "\
@@:open demo.rs
@@:find
line_zero();
line_one();
@@:before
top();
@@:find
line_two();
line_three();
@@:after
after_three();
";
    let disjoint_sections = parse_sloppy_sections(disjoint_script, None).unwrap();
    let (after, _) =
        apply_sloppy_operations("demo.rs", source, &disjoint_sections[0].operations).unwrap();
    assert_eq!(
        after,
        "top();\nline_zero();\nline_one();\nline_two();\nline_three();\nafter_three();\nline_four();\n"
    );
}

#[test]
fn patch_round_trips_unified_diff_without_trailing_newline_after_context() {
    let old_text = "alpha\nbeta\ngamma";
    let new_text = "ALPHA\nbeta\ngamma";
    let diff = unified_diff("notes.txt", "notes.txt", old_text, new_text);
    assert!(diff.contains(" gamma\n\\ No newline at end of file\n"));

    let parsed = parse_unified_or_apply_patch(&diff).unwrap();
    assert_eq!(parsed.len(), 1);
    let (applied, _) = apply_unified_hunks(
        "notes.txt",
        old_text,
        &parsed[0].hunks,
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(applied, new_text);

    // Remove with `\ No newline at end of file` followed by Add without one DOES add newline.
    let add_nl_diff = unified_diff("notes.txt", "notes.txt", "alpha\nbeta", "alpha\nbeta\n");
    let parsed_add_nl = parse_unified_or_apply_patch(&add_nl_diff).unwrap();
    let (with_nl, _) = apply_unified_hunks(
        "notes.txt",
        "alpha\nbeta",
        &parsed_add_nl[0].hunks,
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(with_nl, "alpha\nbeta\n");

    // Removing the final newline via `unified_diff` round-trips cleanly.
    let strip_nl_diff = unified_diff("notes.txt", "notes.txt", "alpha\nbeta\n", "alpha\nbeta");
    let parsed_strip_nl = parse_unified_or_apply_patch(&strip_nl_diff).unwrap();
    let (without_nl, _) = apply_unified_hunks(
        "notes.txt",
        "alpha\nbeta\n",
        &parsed_strip_nl[0].hunks,
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(without_nl, "alpha\nbeta");

    // Deleting a final no-newline line leaves the preceding newline-terminated line with `\n`.
    let delete_last_diff = "--- a/notes.txt\n+++ b/notes.txt\n@@ -1,2 +1,1 @@\n alpha\n-beta\n\\ No newline at end of file\n";
    let parsed_del = parse_unified_or_apply_patch(delete_last_diff).unwrap();
    let (after_del, _) = apply_unified_hunks(
        "notes.txt",
        "alpha\nbeta",
        &parsed_del[0].hunks,
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(after_del, "alpha\n");

    // Pure insertion into an empty file with `\ No newline at end of file` omits trailing `\n`.
    let empty_no_nl =
        "--- a/new.txt\n+++ b/new.txt\n@@ -0,0 +1,1 @@\n+solo\n\\ No newline at end of file\n";
    let parsed_empty = parse_unified_or_apply_patch(empty_no_nl).unwrap();
    let (empty_applied, _) = apply_unified_hunks(
        "new.txt",
        "",
        &parsed_empty[0].hunks,
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert_eq!(empty_applied, "solo");
}

#[tokio::test]
async fn auto_repair_enforces_seen_lines_provenance_and_retains_seen_tracking() {
    let store = EditStore::new();
    let original = "\
fn top() {
    let seen_val = 1;
}

fn secret() {
    let unseen_val = 2;
}
";
    // Caller only viewed lines 1..=2.
    let old_tag = store.record_read("app.rs", original, Some(&[1, 2]));
    let drifted = format!("// banner 1\n// banner 2\n{original}");
    let repairer = EditAutoRepair::new(AutoRepairConfig::default());

    // 1. Stale edit targeting unseen line 6 must be refused with UnseenLines.
    let unseen_patch = format!("[app.rs#{old_tag}]\nPUT 6.=6:\n+    let unseen_val = 99;\n");
    let refused = repairer.repair_hashline_patch(&unseen_patch, "app.rs", &drifted, &store);
    assert!(
        matches!(
            refused,
            AutoRepairOutcome::Refused {
                kind: Rejection::UnseenLines,
                ..
            }
        ),
        "expected UnseenLines refusal, got {refused:?}"
    );

    // 2. Stale block edit whose opener line 1 was seen but closer line 3 was unseen must refuse.
    let unseen_block_patch = format!("[app.rs#{old_tag}]\nPUT 1*:\n+fn top() {{}}\n");
    let block_refused =
        repairer.repair_hashline_patch(&unseen_block_patch, "app.rs", &drifted, &store);
    assert!(
        matches!(
            block_refused,
            AutoRepairOutcome::Refused {
                kind: Rejection::UnseenLines,
                ..
            }
        ),
        "expected UnseenLines refusal on partially-seen block, got {block_refused:?}"
    );

    // 3. Transactional auto_repair on unseen line also fails closed without mutating backend.
    let backend = MemoryBackend::new(&[("app.rs", &drifted)]);
    let mut opts = EditOptions::with_mode(EditMode::Hashline);
    opts.auto_repair = true;
    let unseen_tx_err = apply_edit_transactional(
        &EditInput::Script {
            content: unseen_patch,
            default_path: None,
        },
        &opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        unseen_tx_err,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));
    assert_eq!(backend.text("app.rs").unwrap(), drifted);

    // 4. Auto-repair on seen line 2 succeeds, AND post-commit snapshot retains seen-line tracking
    //    so a follow-up edit to unseen line 19 (far below the edited hunk) is STILL refused.
    let mut long_orig = String::from("fn top() {\n    let seen_val = 1;\n}\n");
    for idx in 0..12 {
        writeln!(&mut long_orig, "// spacer {idx}").unwrap();
    }
    long_orig.push_str("\nfn distant() {\n    let hidden = 7;\n}\n");
    let long_tag = store.record_read("long.rs", &long_orig, Some(&[1, 2, 3]));
    let long_drifted = format!("// prepended\n{long_orig}");
    backend.set("long.rs", &long_drifted);

    let seen_patch = format!("[long.rs#{long_tag}]\nPUT 2.=2:\n+    let seen_val = 42;\n");
    let committed = apply_edit_transactional(
        &EditInput::Script {
            content: seen_patch,
            default_path: None,
        },
        &opts,
        &backend,
        &store,
    )
    .await
    .unwrap();
    let new_text = backend.text("long.rs").unwrap();
    let new_tag = file_hash(&new_text);
    assert!(new_text.contains("let seen_val = 42;"));
    assert_ne!(committed.repair_notes(), []);

    // Line 19 (`let hidden = 7;`) was never displayed in the read or updated hunk -> must refuse.
    let followup_unseen = format!("[long.rs#{new_tag}]\nPUT 19.=19:\n+    let hidden = 0;\n");
    let followup_err = apply_patch_transactional(&followup_unseen, &backend, &store)
        .await
        .unwrap_err();
    assert!(
        matches!(
            followup_err,
            PatchExecError::Edit(ref edit_err) if edit_err.kind == Rejection::UnseenLines
        ),
        "expected follow-up unseen edit to be rejected, got {followup_err:?}"
    );
}

#[test]
fn auto_repair_refuses_block_rebase_when_body_or_extent_changed() {
    let store = EditStore::new();
    let original = "\
fn target() {
    let a = 1;
    let b = 2;
}
";
    let old_tag = store.record_read("blk.rs", original, None);
    let repairer = EditAutoRepair::new(AutoRepairConfig::default());

    // Shifted unchanged block rebases cleanly for PUT N*:, PUT >N*:, and CUT N*.
    let shifted_clean = format!("// header 1\n// header 2\n{original}");
    for op in [
        "PUT 1*:\n+fn target() {}\n",
        "PUT >1*:\n+fn after() {}\n",
        "CUT 1*\n",
    ] {
        let patch = format!("[blk.rs#{old_tag}]\n{op}");
        let outcome = repairer.repair_hashline_patch(&patch, "blk.rs", &shifted_clean, &store);
        assert!(
            matches!(outcome, AutoRepairOutcome::Repaired { .. }),
            "expected clean shifted block op `{op}` to rebase, got {outcome:?}"
        );
    }

    // Concurrent modification inside the shifted block body MUST be refused for all block ops.
    let shifted_mutated = "\
// header 1
// header 2
fn target() {
    let a = 1;
    let b = 999;
}
";
    for op in [
        "PUT 1*:\n+fn target() {}\n",
        "PUT >1*:\n+fn after() {}\n",
        "CUT 1*\n",
    ] {
        let patch = format!("[blk.rs#{old_tag}]\n{op}");
        let outcome = repairer.repair_hashline_patch(&patch, "blk.rs", shifted_mutated, &store);
        assert!(
            matches!(outcome, AutoRepairOutcome::Refused { .. }),
            "expected mutated block body to refuse `{op}`, got {outcome:?}"
        );
    }

    // Concurrent `else` clause on the following line keeps lines 2..=4 byte-identical while
    // expanding the resolved block extent -> must refuse with AmbiguousMatch!
    let if_orig = "fn check(flag: bool) {\n    if flag {\n        run_a();\n    }\n}\n";
    let if_tag = store.record_read("branch.rs", if_orig, None);
    let if_extended = "\
// moved down
fn check(flag: bool) {
    if flag {
        run_a();
    }
    else {
        run_b();
    }
}
";
    let if_patch = format!("[branch.rs#{if_tag}]\nPUT 2*:\n+    if flag {{ run_c(); }}\n");
    let extent_outcome =
        repairer.repair_hashline_patch(&if_patch, "branch.rs", if_extended, &store);
    assert!(
        matches!(
            extent_outcome,
            AutoRepairOutcome::Refused {
                kind: Rejection::AmbiguousMatch,
                ..
            }
        ),
        "expected block extent change refusal, got {extent_outcome:?}"
    );
}

#[test]
fn auto_repair_refuses_colliding_sixteen_bit_tags() {
    let (v1, v2, shared_tag) = find_colliding_versions();
    let store = EditStore::new();
    store.record_read("col.rs", &v1, None);
    store.record_read("col.rs", &v2, None);

    let repairer = EditAutoRepair::new(AutoRepairConfig::default());
    let patch = format!("[col.rs#{shared_tag}]\nPUT 2.=2:\n+    let value = 0;\n");

    // Case A: old_tag != current_tag, but old_tag stood for two prior versions (v1 and v2).
    let v3 = format!("// shifted\n{v2}");
    assert_ne!(file_hash(&v3), shared_tag);
    let diff_tag_outcome = repairer.repair_hashline_patch(&patch, "col.rs", &v3, &store);
    assert!(
        matches!(
            diff_tag_outcome,
            AutoRepairOutcome::Refused {
                kind: Rejection::TagMismatch,
                ..
            }
        ),
        "expected colliding stale tag refusal, got {diff_tag_outcome:?}"
    );

    // Case B: old_tag == current_tag (v2), while v1 also shared the same 16-bit tag.
    let same_tag_outcome = repairer.repair_hashline_patch(&patch, "col.rs", &v2, &store);
    assert!(
        matches!(
            same_tag_outcome,
            AutoRepairOutcome::Refused {
                kind: Rejection::TagMismatch,
                ..
            }
        ),
        "expected colliding current tag refusal, got {same_tag_outcome:?}"
    );
}

#[test]
fn fuzzy_and_patch_matching_fail_closed_above_window_limit_instead_of_clamping() {
    let mut lines: Vec<String> = (1..=22_500)
        .map(|num| format!("let filler_line_{num} = {num};"))
        .collect();
    lines[99] = "    let duplicate_target_alpha = compute_value(100);".to_owned();
    lines[21_999] = "    let duplicate_target_alpha = compute_value(100);".to_owned();
    lines[22_100] = "    let unique_exact_anchor = compute_value(999);".to_owned();
    let big_file = format!("{}\n", lines.join("\n"));

    // Fuzzy Replace on a >20,000-line file with duplicate targets at lines 100 & 22,000 must NOT
    // clamp at 20,000 and falsely treat line 100 as unique! (Include `\n` + unindented block so
    // exact Pass 1 misses and enters fuzzy matching.)
    let fuzzy_replace_err = apply_replace_edits(
        "huge.rs",
        &big_file,
        &[ReplaceEdit {
            old_string: "    let duplicate_target_alphx = compute_value(100);\n".to_owned(),
            new_string: "    let replaced = 0;\n".to_owned(),
            replace_all: false,
        }],
        true,
        0.90,
    )
    .unwrap_err();
    assert_eq!(fuzzy_replace_err.kind, Rejection::NoMatch);

    // Exact duplicate across lines 100 and 22,000 is caught as AmbiguousMatch.
    let exact_dup_err = apply_replace_edits(
        "huge.rs",
        &big_file,
        &[ReplaceEdit {
            old_string: "    let duplicate_target_alpha = compute_value(100);".to_owned(),
            new_string: "    let replaced = 0;".to_owned(),
            replace_all: false,
        }],
        true,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap_err();
    assert_eq!(exact_dup_err.kind, Rejection::AmbiguousMatch);

    // Tier-4 fuzzy Patch on a >20,000-line file must fail closed instead of clamping at 20,000!
    let typo_patch = "\
*** Begin Patch
*** Update File: huge.rs
@@
-    let duplicate_target_alphx = compute_value(100);
+    let replaced = 0;
*** End Patch
";
    let parsed = parse_unified_or_apply_patch(typo_patch).unwrap();
    let patch_err =
        apply_unified_hunks("huge.rs", &big_file, &parsed[0].hunks, true, 0.90).unwrap_err();
    assert_eq!(patch_err.kind, Rejection::NoMatch);

    // Exact unique match beyond line 20,000 still succeeds cleanly.
    let exact_ok = apply_replace_edits(
        "huge.rs",
        &big_file,
        &[ReplaceEdit {
            old_string: "    let unique_exact_anchor = compute_value(999);".to_owned(),
            new_string: "    let unique_exact_anchor = compute_value(1000);".to_owned(),
            replace_all: false,
        }],
        true,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap();
    assert!(exact_ok.text.contains("compute_value(1000)"));
}

#[test]
fn sloppy_repn_replaces_every_occurrence_beyond_sixty_four_and_fails_closed_on_gap_overflow() {
    let mut repeated = String::new();
    for idx in 0..100 {
        writeln!(
            &mut repeated,
            "let entry_{idx} = 0;\nlet shared_marker = 1;"
        )
        .unwrap();
    }
    let script =
        "@@:open many.rs\n@@:find\nlet shared_marker = 1;\n@@:repn\nlet shared_marker = 2;\n";
    let sections = parse_sloppy_sections(script, None).unwrap();
    let (after, _) =
        apply_sloppy_operations("many.rs", &repeated, &sections[0].operations).unwrap();
    assert_eq!(after.matches("let shared_marker = 1;").count(), 0);
    assert_eq!(after.matches("let shared_marker = 2;").count(), 100);

    // Gap anchor overflowing MAX_GAP_COMBINATIONS (2,048) on `@@:repn` must fail closed, not
    // silently apply a partial prefix.
    let gap_source: String = (0..2_200).map(|_| "open_tag();\nclose_tag();\n").collect();
    let gap_script = "@@:open gap.rs\n@@:find\nopen_tag();\n…\nclose_tag();\n@@:repn\nmerged();\n";
    let gap_sections = parse_sloppy_sections(gap_script, None).unwrap();
    let gap_err =
        apply_sloppy_operations("gap.rs", &gap_source, &gap_sections[0].operations).unwrap_err();
    assert_eq!(gap_err.kind, Rejection::InvalidInput);
}

#[test]
fn fuzzy_threshold_one_disables_normalized_matches_in_replace_and_patch() {
    let source = "fn demo() {\n    let label = \"hello\";  \n}\n";

    // Trailing-whitespace difference (with `\n` so exact Pass 1 misses) refused at threshold == 1.0
    // even when allow_fuzzy == true.
    let rep_trim_err = apply_replace_edits(
        "strict.rs",
        source,
        &[ReplaceEdit {
            old_string: "    let label = \"hello\";\n".to_owned(),
            new_string: "    let label = \"world\";\n".to_owned(),
            replace_all: false,
        }],
        true,
        1.0,
    )
    .unwrap_err();
    assert_eq!(rep_trim_err.kind, Rejection::NoMatch);

    // At 0.99, trailing-whitespace normalized match succeeds in Replace mode.
    let rep_trim_ok = apply_replace_edits(
        "strict.rs",
        source,
        &[ReplaceEdit {
            old_string: "    let label = \"hello\";\n".to_owned(),
            new_string: "    let label = \"world\";\n".to_owned(),
            replace_all: false,
        }],
        true,
        0.99,
    )
    .unwrap();
    assert!(rep_trim_ok.text.contains("let label = \"world\";"));

    // Indentation difference (multi-line so exact Pass 1 misses) refused at 1.0 and 0.99.
    for strict_threshold in [1.0, 0.99] {
        let rep_indent_err = apply_replace_edits(
            "strict.rs",
            source,
            &[ReplaceEdit {
                old_string: "fn demo() {\nlet label = \"hello\";\n}".to_owned(),
                new_string: "fn demo() {\nlet label = \"world\";\n}".to_owned(),
                replace_all: false,
            }],
            true,
            strict_threshold,
        )
        .unwrap_err();
        assert_eq!(rep_indent_err.kind, Rejection::NoMatch);
    }

    // Patch mode respects fuzzy_threshold == 1.0 and 0.99 identically.
    let patch_trim = "\
*** Begin Patch
*** Update File: strict.rs
@@
-    let label = \"hello\";
+    let label = \"world\";
*** End Patch
";
    let parsed_trim = parse_unified_or_apply_patch(patch_trim).unwrap();
    assert_eq!(
        apply_unified_hunks("strict.rs", source, &parsed_trim[0].hunks, true, 1.0)
            .unwrap_err()
            .kind,
        Rejection::NoMatch
    );
    // At 0.99, trailing-whitespace normalization (confidence 0.99) succeeds.
    assert!(apply_unified_hunks("strict.rs", source, &parsed_trim[0].hunks, true, 0.99).is_ok());

    let patch_indent = "\
*** Begin Patch
*** Update File: strict.rs
@@
-let label = \"hello\";
+let label = \"world\";
*** End Patch
";
    let parsed_indent = parse_unified_or_apply_patch(patch_indent).unwrap();
    for strict_threshold in [1.0, 0.99] {
        assert_eq!(
            apply_unified_hunks(
                "strict.rs",
                source,
                &parsed_indent[0].hunks,
                true,
                strict_threshold
            )
            .unwrap_err()
            .kind,
            Rejection::NoMatch
        );
    }
}

#[tokio::test]
async fn hashline_preview_never_mutates_store_on_noop_tag_mismatch_unseen_or_header_only() {
    let store = EditStore::new();
    let content = "line1\nline2\nline3\n";
    let tag = file_hash(content);
    let backend = MemoryBackend::new(&[("a.txt", content)]);
    let opts = EditOptions::with_mode(EditMode::Hashline);

    // 1. Dry-run HeaderOnly does not insert snapshot into store.
    let header_only = format!("[a.txt#{tag}]\n");
    let hdr_err = preview_edit_transactional(
        &EditInput::Script {
            content: header_only,
            default_path: None,
        },
        &opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        hdr_err,
        PatchExecError::Edit(err) if err.kind == Rejection::HeaderOnly
    ));
    assert!(store.by_hash("a.txt", &tag).is_none());

    // 2. Dry-run Hashline no-ops never increment noop_streaks into NoChangeLoop.
    let noop_patch = format!("[a.txt#{tag}]\nPUT 1.=1:\n+line1\n");
    for _ in 0..5 {
        let err = preview_edit_transactional(
            &EditInput::Script {
                content: noop_patch.clone(),
                default_path: None,
            },
            &opts,
            &backend,
            &store,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PatchExecError::Edit(ref edit_err) if edit_err.kind == Rejection::NoChange),
            "dry-run no-op must never escalate to NoChangeLoop, got {err:?}"
        );
    }
    // First real no-op must start at count 1 (NoChange), proving dry-run left streak untouched.
    let real_noop_err = apply_patch_transactional(&noop_patch, &backend, &store)
        .await
        .unwrap_err();
    assert!(matches!(
        real_noop_err,
        PatchExecError::Edit(err) if err.kind == Rejection::NoChange
    ));

    // 3. Dry-run UnseenLines does not reveal/record seen lines in store.
    store.record_read("b.txt", content, Some(&[1]));
    backend.set("b.txt", content);
    let unseen_patch = format!("[b.txt#{tag}]\nPUT 3.=3:\n+LINE3\n");
    let preview_unseen = preview_edit_transactional(
        &EditInput::Script {
            content: unseen_patch.clone(),
            default_path: None,
        },
        &opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        preview_unseen,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));
    let real_unseen = apply_patch_transactional(&unseen_patch, &backend, &store)
        .await
        .unwrap_err();
    assert!(matches!(
        real_unseen,
        PatchExecError::Edit(err) if err.kind == Rejection::UnseenLines
    ));

    // 4. Dry-run TagMismatch on a 16-bit tag collision neither records snapshot nor settles tag.
    let (v1, v2, shared_tag) = find_colliding_versions();
    store.record_read("col.rs", &v1, None);
    backend.set("col.rs", &v2);
    let col_patch = format!("[col.rs#{shared_tag}]\nPUT 2.=2:\n+    let value = 777;\n");
    let preview_col = preview_edit_transactional(
        &EditInput::Script {
            content: col_patch.clone(),
            default_path: None,
        },
        &opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        preview_col,
        PatchExecError::Edit(err) if err.kind == Rejection::TagMismatch
    ));
    // Real call MUST still hit TagMismatch because dry-run must not have called settle_tag!
    let real_col = apply_patch_transactional(&col_patch, &backend, &store)
        .await
        .unwrap_err();
    assert!(matches!(
        real_col,
        PatchExecError::Edit(err) if err.kind == Rejection::TagMismatch
    ));
}

#[tokio::test]
async fn patch_parser_ignores_blank_section_separators_and_keeps_dash_plus_hunk_lines() {
    let backend = MemoryBackend::new(&[
        ("a.rs", "fn one() {\n    1\n}\n\nfn two() {\n    2\n}\n"),
        ("b.rs", "let x = 1;\n"),
        ("query.sql", "SELECT 1;\n-- old comment\nSELECT 2;\n"),
        ("other.sql", "SELECT 9;\n"),
    ]);
    let store = EditStore::new();

    // Codex multi-file patch with blank lines between hunks, between sections, and before End Patch.
    let codex_with_blanks = "\
*** Begin Patch
*** Update File: a.rs
@@ fn one() {
-    1
+    10

@@ fn two() {
-    2
+    20

*** Update File: b.rs
@@
-let x = 1;
+let x = 2;

*** End Patch
";
    apply_edit_transactional(
        &EditInput::Script {
            content: codex_with_blanks.to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Patch),
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(
        backend.text("a.rs").unwrap(),
        "fn one() {\n    10\n}\n\nfn two() {\n    20\n}\n"
    );
    assert_eq!(backend.text("b.rs").unwrap(), "let x = 2;\n");

    // Standard unified diff removing `-- old comment` (`--- old comment`) and adding `++ new`
    // (`+++ new`) inside a hunk, followed by a blank separator and a second file diff.
    let sql_diff = "\
--- a/query.sql
+++ b/query.sql
@@ -1,3 +1,3 @@
 SELECT 1;
--- old comment
+++ new counter
 SELECT 2;

--- a/other.sql
+++ b/other.sql
@@ -1,1 +1,1 @@
-SELECT 9;
+SELECT 99;
";
    apply_edit_transactional(
        &EditInput::Script {
            content: sql_diff.to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Patch),
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(
        backend.text("query.sql").unwrap(),
        "SELECT 1;\n++ new counter\nSELECT 2;\n"
    );
    assert_eq!(backend.text("other.sql").unwrap(), "SELECT 99;\n");

    // Back-to-back `---`/`+++` at the very end of a counted hunk right before the next file header.
    backend.set("tail.sql", "-- drop\n");
    backend.set("next.sql", "keep\n");
    let tight_diff = "\
--- a/tail.sql
+++ b/tail.sql
@@ -1,1 +1,1 @@
--- drop
+++ add
--- a/next.sql
+++ b/next.sql
@@ -1,1 +1,1 @@
-keep
+kept
";
    apply_edit_transactional(
        &EditInput::Script {
            content: tight_diff.to_owned(),
            default_path: None,
        },
        &EditOptions::with_mode(EditMode::Patch),
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(backend.text("tail.sql").unwrap(), "++ add\n");
    assert_eq!(backend.text("next.sql").unwrap(), "kept\n");
}

#[tokio::test]
async fn magic_mode_accepts_diff_context_containing_hashline_headers_and_routes_heredocs() {
    let backend = MemoryBackend::new(&[
        ("docs.md", "[src/lib.rs#ABCD]\nold_body\n"),
        ("heredoc.txt", "alpha\nbeta\ngamma\ndelta\n"),
    ]);
    let store = EditStore::new();
    let magic = EditOptions::with_mode(EditMode::Magic);

    // 1. Unified diff with context line ` [src/lib.rs#ABCD]` must classify as Patch, not ambiguous.
    let unified_doc_diff = "\
--- a/docs.md
+++ b/docs.md
@@ -1,2 +1,2 @@
 [src/lib.rs#ABCD]
-old_body
+new_body
";
    assert_eq!(
        detect_edit_format(unified_doc_diff, false).unwrap().format,
        DetectedEditFormat::Patch
    );
    apply_edit_transactional(
        &EditInput::Script {
            content: unified_doc_diff.to_owned(),
            default_path: None,
        },
        &magic,
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(
        backend.text("docs.md").unwrap(),
        "[src/lib.rs#ABCD]\nnew_body\n"
    );

    // 2. Codex patch with context line ` [src/lib.rs#ABCD]` must also classify as Patch.
    let codex_doc_diff = "\
*** Begin Patch
*** Update File: docs.md
@@
 [src/lib.rs#ABCD]
-new_body
+final_body
*** End Patch
";
    assert_eq!(
        detect_edit_format(codex_doc_diff, false).unwrap().format,
        DetectedEditFormat::Patch
    );
    apply_edit_transactional(
        &EditInput::Script {
            content: codex_doc_diff.to_owned(),
            default_path: None,
        },
        &magic,
        &backend,
        &store,
    )
    .await
    .unwrap();
    assert_eq!(
        backend.text("docs.md").unwrap(),
        "[src/lib.rs#ABCD]\nfinal_body\n"
    );

    // 3. Heredoc-wrapped Hashline, Sloppy, Replace (`<<<<<<< SEARCH`), and JSON Replace all route
    //    cleanly through Magic mode without parse errors.
    let tag = file_hash(&backend.text("heredoc.txt").unwrap());
    let heredoc_hashline = format!("<<EOF\n[heredoc.txt#{tag}]\nPUT 1.=1:\n+ALPHA\nEOF\n");
    apply_edit_transactional(
        &EditInput::Script {
            content: heredoc_hashline,
            default_path: None,
        },
        &magic,
        &backend,
        &store,
    )
    .await
    .unwrap();

    let heredoc_sloppy = "<<'EOF'\n@@:open heredoc.txt\n@@:find\nbeta\n@@:rep\nBETA\nEOF\n";
    apply_edit_transactional(
        &EditInput::Script {
            content: heredoc_sloppy.to_owned(),
            default_path: None,
        },
        &magic,
        &backend,
        &store,
    )
    .await
    .unwrap();

    let heredoc_replace = "<<\"EOF\"\nFILE: heredoc.txt\n<<<<<<< SEARCH\ngamma\n=======\nGAMMA\n>>>>>>> REPLACE\nEOF\n";
    apply_edit_transactional(
        &EditInput::Script {
            content: heredoc_replace.to_owned(),
            default_path: None,
        },
        &magic,
        &backend,
        &store,
    )
    .await
    .unwrap();

    let heredoc_json = "<<EOF\n{\"path\":\"heredoc.txt\",\"old_string\":\"delta\",\"new_string\":\"DELTA\"}\nEOF\n";
    apply_edit_transactional(
        &EditInput::Script {
            content: heredoc_json.to_owned(),
            default_path: None,
        },
        &magic,
        &backend,
        &store,
    )
    .await
    .unwrap();

    assert_eq!(
        backend.text("heredoc.txt").unwrap(),
        "ALPHA\nBETA\nGAMMA\nDELTA\n"
    );
}

#[test]
fn diff_preview_counts_completely_omitted_hunk_when_truncated_at_byte_limit() {
    let old_text = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\n";
    let new_text = "LINE1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nLINE10\n";

    // Full preview has 2 hunks; measure byte length of headers + hunk 0.
    let full = build_edit_diff_preview(
        "f.txt",
        "f.txt",
        old_text,
        new_text,
        &EditDiffPreviewOptions {
            context_lines: 0,
            include_enclosing_header: false,
            ..EditDiffPreviewOptions::default()
        },
    );
    assert_eq!(full.hunks.len(), 2);
    assert_eq!(full.omitted_hunks, 0);

    // Choose max_bytes so hunk 0 fits completely, while hunk 1 truncates at offset == 0.
    let hunk_two_pos = full
        .rendered_unified
        .rfind("@@ ")
        .expect("second hunk header");
    let tight = build_edit_diff_preview(
        "f.txt",
        "f.txt",
        old_text,
        new_text,
        &EditDiffPreviewOptions {
            context_lines: 0,
            max_bytes: hunk_two_pos.saturating_add(5),
            include_enclosing_header: false,
            ..EditDiffPreviewOptions::default()
        },
    );
    assert!(tight.truncated);
    assert_eq!(tight.hunks.len(), 1);
    assert_eq!(tight.omitted_hunks, 1);
    assert_eq!(tight.hunks.len() + tight.omitted_hunks, 2);

    // Tiny max_bytes that truncates hunk 0 at offset == 0 counts BOTH hunks as omitted.
    let zero_hunks = build_edit_diff_preview(
        "f.txt",
        "f.txt",
        old_text,
        new_text,
        &EditDiffPreviewOptions {
            context_lines: 0,
            max_bytes: 12,
            include_enclosing_header: false,
            ..EditDiffPreviewOptions::default()
        },
    );
    assert!(zero_hunks.truncated);
    assert_eq!(zero_hunks.hunks.len(), 0);
    assert_eq!(zero_hunks.omitted_hunks, 2);
}

#[test]
fn diff_preview_stays_fast_on_large_unclosed_brace_file_with_many_hunks() {
    let mut old_lines = Vec::with_capacity(6_000);
    let mut new_lines = Vec::with_capacity(6_000);
    for idx in 0..6_000usize {
        if idx % 10 == 0 {
            let opener = format!("pub fn unclosed_{idx}() {{");
            old_lines.push(opener.clone());
            new_lines.push(opener);
        } else if idx % 90 == 5 {
            old_lines.push(format!("    let old_val_{idx} = {idx};"));
            new_lines.push(format!("    let new_val_{idx} = {idx};"));
        } else {
            let body = format!("    let body_{idx} = {idx};");
            old_lines.push(body.clone());
            new_lines.push(body);
        }
    }
    let old_text = format!("{}\n", old_lines.join("\n"));
    let new_text = format!("{}\n", new_lines.join("\n"));

    let started = Instant::now();
    let preview = build_edit_diff_preview(
        "unclosed.rs",
        "unclosed.rs",
        &old_text,
        &new_text,
        &EditDiffPreviewOptions::default(),
    );
    let elapsed = started.elapsed();

    assert!(
        elapsed.as_secs() < 2,
        "diff preview stalled on unclosed-brace file: took {elapsed:?}"
    );
    assert!(preview.added_lines >= 64);
    assert_ne!(preview.hunks.len(), 0);
}

#[tokio::test]
async fn tool_rejects_conflicting_arguments_reports_preview_metadata_and_preserves_notebook_crlf() {
    let ws = TempWorkspace::new("tool-args");
    let source = "fn alpha() {\n    let x = 1;\n}\n";
    fs::write(ws.dir.join("main.rs"), source).unwrap();

    let (fence, broker) = make_broker(&ws.dir);
    let store = EditStore::new();
    let tool = HashlineEditTool::with_store(store.clone());

    // 1. Conflicting tool arguments must fail closed with SdkError::InvalidArgument.
    let conflicting_payloads = [
        json!({
            "path": "nb.ipynb",
            "notebook_edit": { "op": "delete", "selector": { "index": 0 } },
            "patch": "[nb.ipynb#1234]\n"
        }),
        json!({
            "path": "nb.ipynb",
            "notebook_edit": { "op": "delete", "selector": { "index": 0 } },
            "old_string": "a",
            "new_string": "b"
        }),
        json!({
            "path": "nb.ipynb",
            "notebook_edit": { "op": "delete", "selector": { "index": 0 } },
            "mode": "replace"
        }),
        json!({
            "path": "main.rs",
            "edits": [{ "old_string": "x = 1", "new_string": "x = 2" }],
            "old_string": "x = 1",
            "new_string": "x = 3"
        }),
        json!({
            "path": "main.rs",
            "edits": [{ "old_string": "x = 1", "new_string": "x = 2" }],
            "replace_all": true
        }),
        json!({
            "path": "main.rs",
            "old_string": "x = 1",
            "new_string": "x = 2",
            "patch": "[main.rs#1234]\n"
        }),
        json!({
            "patch": "[main.rs#1234]\n",
            "replace_all": true
        }),
    ];
    for args in conflicting_payloads {
        let err = tool
            .execute(
                make_tool_invocation(args.clone(), &fence),
                make_ctx(broker.clone()),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, SdkError::InvalidArgument(_)),
            "expected InvalidArgument for {args}, got {err:?}"
        );
    }

    // 2. `preview_only: true` with `mode: "magic"` reports the resolved concrete mode.
    let magic_diff = "--- a/main.rs\n+++ b/main.rs\n@@ -1,3 +1,3 @@\n fn alpha() {\n-    let x = 1;\n+    let x = 2;\n }\n";
    let magic_preview = tool
        .execute(
            make_tool_invocation(
                json!({ "mode": "magic", "patch": magic_diff, "preview_only": true }),
                &fence,
            ),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!magic_preview.is_error);
    assert_eq!(magic_preview.details_json["preview_only"], true);
    assert_eq!(magic_preview.details_json["mode"], "patch");
    assert_eq!(fs::read_to_string(ws.dir.join("main.rs")).unwrap(), source);

    // 3. `preview_only: true` with `auto_repair: true` surfaces `repair_notes` without mutating disk.
    let old_tag = store.record_read("main.rs", source, None);
    let drifted = format!("// banner\n{source}");
    fs::write(ws.dir.join("main.rs"), &drifted).unwrap();
    let stale_patch = format!("[main.rs#{old_tag}]\nPUT 2.=2:\n+    let x = 99;\n");
    let repair_preview = tool
        .execute(
            make_tool_invocation(
                json!({
                    "mode": "magic",
                    "patch": stale_patch,
                    "auto_repair": true,
                    "preview_only": true
                }),
                &fence,
            ),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!repair_preview.is_error);
    assert_eq!(repair_preview.details_json["mode"], "hashline");
    assert!(
        repair_preview.details_json["repair_notes"]
            .as_array()
            .is_some_and(|notes| notes.len() >= 2),
        "expected repair_notes in preview details: {}",
        repair_preview.details_json
    );
    assert_eq!(fs::read_to_string(ws.dir.join("main.rs")).unwrap(), drifted);

    // 4. CRLF `.ipynb` files preserve CRLF endings in both direct and transactional notebook edits.
    let crlf_nb = "{\r\n \"cells\": [\r\n  {\r\n   \"cell_type\": \"code\",\r\n   \"execution_count\": 1,\r\n   \"id\": \"c1\",\r\n   \"metadata\": {},\r\n   \"outputs\": [],\r\n   \"source\": [\r\n    \"x = 1\\n\"\r\n   ]\r\n  }\r\n ],\r\n \"metadata\": {},\r\n \"nbformat\": 4,\r\n \"nbformat_minor\": 5\r\n}\r\n";
    let direct = edit_notebook_cell(
        "win.ipynb",
        crlf_nb,
        &NotebookCellEditOp::Replace {
            selector: CellSelector::Index(0),
            source: "x = 2\n".to_owned(),
            cell_type: None,
        },
    )
    .unwrap();
    assert!(direct.json.contains("\r\n"));
    assert!(
        !direct.json.replace("\r\n", "").contains('\n'),
        "direct notebook edit leaked bare LF: {:?}",
        direct.json
    );

    fs::write(ws.dir.join("win.ipynb"), crlf_nb).unwrap();
    let nb_out = tool
        .execute(
            make_tool_invocation(
                json!({
                    "path": "win.ipynb",
                    "notebook_edit": {
                        "op": "replace",
                        "selector": { "id": "c1" },
                        "source": "x = 42\n"
                    }
                }),
                &fence,
            ),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(!nb_out.is_error);
    let saved_nb = fs::read_to_string(ws.dir.join("win.ipynb")).unwrap();
    assert!(saved_nb.ends_with("\r\n"));
    assert!(
        !saved_nb.replace("\r\n", "").contains('\n'),
        "transactional notebook edit converted CRLF to LF: {saved_nb:?}",
    );
    let parsed_nb: Value = serde_json::from_str(&saved_nb).unwrap();
    assert_eq!(parsed_nb["cells"][0]["source"], json!(["x = 42\n"]));
}

#[tokio::test]
async fn preview_only_neither_discloses_unseen_file_tags_nor_mutates_edit_store() {
    let content = "secret_alpha = 1\nsecret_beta = 2\n";
    let real_tag = file_hash(content);
    let wrong_tag = if real_tag == "0000" { "1111" } else { "0000" };
    let backend = MemoryBackend::new(&[("secret.txt", content)]);
    let store = EditStore::new();
    let hashline_opts = EditOptions::with_mode(EditMode::Hashline);
    let patch_opts = EditOptions::with_mode(EditMode::Patch);

    // 1. Dry-run tag mismatch on unread file must not leak real tag, file lines, or populate store.
    let mismatch_script = format!("[secret.txt#{wrong_tag}]\nPUT 1.=1:\n+pwned\n");
    let mismatch_err = preview_edit_transactional(
        &EditInput::Script {
            content: mismatch_script,
            default_path: None,
        },
        &hashline_opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    match mismatch_err {
        PatchExecError::Edit(err) => {
            assert_eq!(err.kind, Rejection::TagMismatch);
            assert!(
                !err.message.contains(&real_tag),
                "preview tag mismatch leaked real tag `{real_tag}`: {}",
                err.message
            );
            assert!(
                !err.message.contains("secret_alpha"),
                "preview tag mismatch leaked unseen file lines: {}",
                err.message
            );
        }
        PatchExecError::Security(other) => panic!("expected TagMismatch, got Security({other:?})"),
    }
    assert!(store.by_hash("secret.txt", &real_tag).is_none());

    // 2. Dry-run header-only on unread file must not leak real tag or populate store.
    let header_only_script = format!("[secret.txt#{wrong_tag}]\n");
    let header_err = preview_edit_transactional(
        &EditInput::Script {
            content: header_only_script,
            default_path: None,
        },
        &hashline_opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    match header_err {
        PatchExecError::Edit(err) => {
            assert_eq!(err.kind, Rejection::HeaderOnly);
            assert!(
                !err.message.contains(&real_tag),
                "preview header-only leaked real tag `{real_tag}`: {}",
                err.message
            );
        }
        PatchExecError::Security(other) => panic!("expected HeaderOnly, got Security({other:?})"),
    }
    assert!(store.by_hash("secret.txt", &real_tag).is_none());

    // 3. Dry-run `#NEW` on existing unread file must neither mutate store nor leak real tag.
    let new_script = "[secret.txt#NEW]\nPUT <1:\n+overwrite\n".to_owned();
    let new_err = preview_edit_transactional(
        &EditInput::Script {
            content: new_script,
            default_path: None,
        },
        &hashline_opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    match new_err {
        PatchExecError::Edit(err) => {
            assert_eq!(err.kind, Rejection::AlreadyExists);
            assert!(
                !err.message.contains(&real_tag),
                "preview #NEW leaked real tag `{real_tag}`: {}",
                err.message
            );
        }
        PatchExecError::Security(other) => {
            panic!("expected AlreadyExists, got Security({other:?})")
        }
    }
    assert!(store.by_hash("secret.txt", &real_tag).is_none());

    // 4. Dry-run Codex `*** Add File:` on existing unread file must not mutate store or leak tag.
    let add_patch = "*** Begin Patch\n*** Add File: secret.txt\n+overwrite\n*** End Patch\n";
    let add_err = preview_edit_transactional(
        &EditInput::Script {
            content: add_patch.to_owned(),
            default_path: None,
        },
        &patch_opts,
        &backend,
        &store,
    )
    .await
    .unwrap_err();
    match add_err {
        PatchExecError::Edit(err) => {
            assert_eq!(err.kind, Rejection::AlreadyExists);
            assert!(
                !err.message.contains(&real_tag),
                "preview Add File leaked real tag `{real_tag}`: {}",
                err.message
            );
        }
        PatchExecError::Security(other) => {
            panic!("expected AlreadyExists, got Security({other:?})")
        }
    }
    assert!(store.by_hash("secret.txt", &real_tag).is_none());

    // 5. Same invariant holds through `HashlineEditTool::execute` with `preview_only: true`.
    let ws = TempWorkspace::new("preview-oracle");
    fs::write(ws.dir.join("secret.txt"), content).unwrap();
    let (fence, broker) = make_broker(&ws.dir);
    let tool_store = EditStore::new();
    let tool = HashlineEditTool::with_store(tool_store.clone());
    let tool_out = tool
        .execute(
            make_tool_invocation(
                json!({
                    "mode": "hashline",
                    "patch": format!("[secret.txt#{wrong_tag}]\nPUT 1.=1:\n+pwned\n"),
                    "preview_only": true
                }),
                &fence,
            ),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(tool_out.is_error);
    let rendered = serde_json::to_string(&tool_out).unwrap();
    assert!(
        !rendered.contains(&real_tag),
        "tool preview response leaked real tag `{real_tag}`: {rendered}"
    );
    assert!(
        !rendered.contains("secret_alpha"),
        "tool preview response leaked unseen content: {rendered}"
    );
    assert!(tool_store.by_hash("secret.txt", &real_tag).is_none());
}

#[test]
fn replace_sloppy_and_patch_modes_reject_exponential_memory_amplification() {
    // 1. Replace mode: 30x doubling (`a` -> `aa` with `replace_all: true`) would allocate 1 GiB
    //    if unchecked; must fail closed with `Rejection::InvalidInput` at MAX_EDIT_FILE_BYTES.
    let doubling_edits: Vec<ReplaceEdit> = (0..30)
        .map(|_| ReplaceEdit {
            old_string: "a".to_owned(),
            new_string: "aa".to_owned(),
            replace_all: true,
        })
        .collect();
    let rep_err = apply_replace_edits("bomb.txt", "a", &doubling_edits, false, 1.0).unwrap_err();
    assert_eq!(rep_err.kind, Rejection::InvalidInput);

    // 2. Sloppy mode: `@@:repn` repeating a 200 KiB replacement across 100 matching lines
    //    (~20 MiB > 16 MiB) must fail closed before assembling the oversized buffer.
    let source: String = (0..100).map(|_| "MARKER\n").collect();
    let big_block = "x".repeat(200 * 1024);
    let sloppy_script = format!("@@:open bomb.txt\n@@:find\nMARKER\n@@:repn\n{big_block}\n");
    let sections = parse_sloppy_sections(&sloppy_script, None).unwrap();
    let sloppy_err =
        apply_sloppy_operations("bomb.txt", &source, &sections[0].operations).unwrap_err();
    assert_eq!(sloppy_err.kind, Rejection::InvalidInput);

    // 3. Patch mode: unified diff adding > 16 MiB fails closed with `Rejection::InvalidInput`.
    let big_line = "y".repeat(64 * 1024);
    let mut huge_patch = String::from("*** Begin Patch\n*** Update File: bomb.txt\n@@\n");
    for _ in 0..270 {
        huge_patch.push('+');
        huge_patch.push_str(&big_line);
        huge_patch.push('\n');
    }
    huge_patch.push_str("*** End Patch\n");
    let parsed = parse_unified_or_apply_patch(&huge_patch).unwrap();
    let patch_err =
        apply_unified_hunks("bomb.txt", "seed\n", &parsed[0].hunks, false, 1.0).unwrap_err();
    assert_eq!(patch_err.kind, Rejection::InvalidInput);
}

#[test]
fn fuzzy_and_patch_matching_bound_dp_work_on_large_non_matching_inputs() {
    let file_lines: Vec<String> = (0..500)
        .map(|idx| {
            format!(
                "pub fn compute_metric_{idx:04}(input: usize) -> usize {{ input.saturating_add({idx}) }} // pad_{idx:04}"
            )
        })
        .collect();
    let haystack = format!("{}\n", file_lines.join("\n"));

    let needle_lines: Vec<String> = (0..100)
        .map(|idx| {
            format!(
                "pub fn unrelated_query_{idx:04}(value: usize) -> usize {{ value.wrapping_mul({idx}) }} // diff_{idx:04}"
            )
        })
        .collect();
    let needle = format!("{}\n", needle_lines.join("\n"));

    let started = Instant::now();

    // Even with `allow_fuzzy: false`, closest-window diagnostic hinting must stay bounded.
    let exact_err = apply_replace_edits(
        "large.rs",
        &haystack,
        &[ReplaceEdit {
            old_string: needle.clone(),
            new_string: "// replaced\n".to_owned(),
            replace_all: false,
        }],
        false,
        DEFAULT_FUZZY_THRESHOLD,
    )
    .unwrap_err();
    assert_eq!(exact_err.kind, Rejection::NoMatch);

    // With `allow_fuzzy: true`, Levenshtein DP cell budget must fail closed without stalling.
    let fuzzy_err = apply_replace_edits(
        "large.rs",
        &haystack,
        &[ReplaceEdit {
            old_string: needle,
            new_string: "// replaced\n".to_owned(),
            replace_all: false,
        }],
        true,
        0.70,
    )
    .unwrap_err();
    assert_eq!(fuzzy_err.kind, Rejection::NoMatch);

    // Patch mode Tier-4 fuzzy search on a large non-matching hunk must also stay bounded.
    let mut patch_text = String::from("*** Begin Patch\n*** Update File: large.rs\n@@\n");
    for line in &needle_lines {
        patch_text.push('-');
        patch_text.push_str(line);
        patch_text.push('\n');
    }
    patch_text.push_str("+// replaced\n*** End Patch\n");
    let parsed = parse_unified_or_apply_patch(&patch_text).unwrap();
    let patch_err =
        apply_unified_hunks("large.rs", &haystack, &parsed[0].hunks, true, 0.70).unwrap_err();
    assert_eq!(patch_err.kind, Rejection::NoMatch);

    let elapsed = started.elapsed();
    assert!(
        elapsed.as_secs() < 2,
        "fuzzy/hint DP matching exceeded bounded latency: took {elapsed:?}"
    );
}
