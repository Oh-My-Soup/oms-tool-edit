#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::{fs, path::PathBuf, sync::Arc};

use oms_contracts::{
    ArtifactDigest, AuthorizationBinding, BranchId, CapabilitySpec, ContentBlock, ContentDigest,
    ContractSlot, LogicalCallId, ModuleId, ModuleManifest, ModuleTransport, PolicyEpoch,
    PublisherId, ResourceHandleId, SessionId, ToolInvocation, TrustClass, TurnId,
};
use oms_sdk::{CancelSignal, ProgressReporter, SdkError, Tool, ToolExecutionContext};
use oms_security_runtime::{
    BrokeredRoot, ConfinedFsCapBroker, DEFAULT_MAX_WRITE_BYTES, LiveEpochFence,
};
use oms_tool_edit::{
    EditStore, HashlineEditTool, NOOP_HARD_LIMIT, Xxh32, file_hash, format_hashline_header,
    module_manifest_toml, xxh32,
};
use serde_json::json;

struct TempWorkspace {
    dir: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "oms-tool-edit-{label}-{}-{}",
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

fn make_invocation(
    patch: &str,
    root_handle: Option<&str>,
    fence: &LiveEpochFence,
) -> ToolInvocation {
    let cur = fence.current();
    let args = match root_handle {
        Some(handle) => json!({ "root_handle": handle, "patch": patch }),
        None => json!({ "patch": patch }),
    };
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
            finalized_op_digest: ContentDigest::sha256_of(patch.as_bytes()),
            resolved_resource_ids: vec![
                ResourceHandleId::new(root_handle.unwrap_or("workspace")).unwrap(),
            ],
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

#[test]
fn xxh32_matches_official_reference_vectors_and_streaming() {
    // Official xxHash32 reference vectors (seed = 0)
    assert_eq!(xxh32(b"", 0), 0x02CC_5D05);
    assert_eq!(xxh32(b"a", 0), 0x550D_7456);
    assert_eq!(xxh32(b"abc", 0), 0x32D1_53FF);
    assert_eq!(xxh32(b"abcd", 0), 0xA364_3705);
    assert_eq!(xxh32(b"hello", 0), 0xFB00_77F9);
    assert_eq!(
        xxh32(b"Nobody inspects the spammish repetition", 0),
        0xE229_3B2F
    );

    // Streaming in arbitrary chunk sizes MUST match one-shot digest exactly.
    let payload = b"fn main() {\n    println!(\"hello world from oms-next hashline!\");\n}\n";
    let expected = xxh32(payload, 0);
    for chunk_size in [1usize, 3, 7, 15, 16, 17, 31] {
        let mut hasher = Xxh32::new(0);
        for chunk in payload.chunks(chunk_size) {
            hasher.update(chunk);
        }
        assert_eq!(
            hasher.digest(),
            expected,
            "streaming mismatch for chunk_size={chunk_size}"
        );
    }

    // file_hash ignores trailing spaces, tabs, and CR on every line.
    let clean = "alpha\nbeta\ngamma\n";
    let dirty = "alpha   \t\r\nbeta \r\ngamma\t  \n";
    assert_eq!(file_hash(clean), file_hash(dirty));
    assert_eq!(file_hash(""), format!("{:04X}", 0x02CC_5D05u32 & 0xffff));
}

#[test]
fn module_manifest_parses_and_validates() {
    let manifest =
        ModuleManifest::from_toml_str(module_manifest_toml()).expect("oms-module.toml valid");
    assert_eq!(manifest.module_id, ModuleId::new("oms/tool-edit").unwrap());
    assert_eq!(manifest.publisher_id, PublisherId::new("oms-dev").unwrap());
    assert_eq!(manifest.trust_class, TrustClass::ConfinedNative);
    assert_eq!(manifest.transport, ModuleTransport::NativeRpcStdio);
    assert_eq!(manifest.interfaces.len(), 1);
    assert_eq!(manifest.interfaces[0].slot, ContractSlot::Tool);
    assert!(
        manifest.interfaces[0]
            .capabilities
            .iter()
            .any(|cap| matches!(cap, CapabilitySpec::FsWrite { .. }))
    );
}

#[tokio::test]
async fn put_range_insert_bof_eof_literal_prefixes_and_bom_crlf_preservation() {
    let ws = TempWorkspace::new("basic-put");
    let content_crlf_bom = "\u{FEFF}line1\r\nline2\r\nline3\r\n";
    fs::write(ws.dir.join("notes.txt"), content_crlf_bom).unwrap();

    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws.dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );

    let tag = file_hash("line1\nline2\nline3\n");
    let tool = HashlineEditTool::new();
    let patch = format!(
        "*** Begin Patch\n[notes.txt#{tag}]\nPUT <1:\n+# Header\nPUT 2.=2:\n+- bullet\n++ plus\n+\nPUT >$:\n+footer\n*** End Patch"
    );

    let out = tool
        .execute(make_invocation(&patch, None, &fence), make_ctx(broker))
        .await
        .expect("execute must succeed");
    assert!(!out.is_error, "unexpected error: {}", first_text(&out));

    let disk = fs::read_to_string(ws.dir.join("notes.txt")).unwrap();
    assert!(disk.starts_with('\u{FEFF}'), "UTF-8 BOM must be preserved");
    assert_eq!(
        disk,
        "\u{FEFF}# Header\r\nline1\r\n- bullet\r\n+ plus\r\n\r\nline3\r\nfooter\r\n"
    );
    let new_tag = file_hash("# Header\nline1\n- bullet\n+ plus\n\nline3\nfooter\n");
    assert!(first_text(&out).contains(&format_hashline_header("notes.txt", &new_tag)));
}

#[tokio::test]
async fn structural_blocks_rust_python_and_markdown() {
    let ws = TempWorkspace::new("blocks");

    // 1. Rust file with attributes, lifetimes, raw string containing `}`, and nested block comment
    let rust_src = "\
#[derive(Debug)]
/// Greets caller
pub fn greet<'a>(name: &'a str) -> String {
    let tricky = r#\"not a closer } \"#;
    /* outer /* nested } */ */
    format!(\"hi {name} {tricky}\")
}

pub fn keep() -> i32 {
    42
}
";
    fs::write(ws.dir.join("lib.rs"), rust_src).unwrap();

    // 2. Python file with decorator + indented suite
    let py_src = "\
@cache
def compute(
    x: int,
    y: int,
) -> int:
    total = x + y
    return total

def tail():
    return 0
";
    fs::write(ws.dir.join("app.py"), py_src).unwrap();

    // 3. Markdown file with deeper sub-heading and fenced code block containing `# not a heading`
    let md_src = "\
# Intro
Welcome.
```bash
# comment inside fence
echo hi
```
## Details
More info.

# Next Section
Keep me.
";
    fs::write(ws.dir.join("README.md"), md_src).unwrap();

    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws.dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );
    let tool = HashlineEditTool::new();

    let rs_tag = file_hash(rust_src);
    let py_tag = file_hash(py_src);
    let md_tag = file_hash(md_src);

    let patch = format!(
        "\
[lib.rs#{rs_tag}]
PUT 1*:
+pub fn greet(name: &str) -> String {{
+    format!(\"hello {{name}}\")
+}}
PUT >9*:
+
+pub fn added_after_keep() -> i32 {{
+    7
+}}
[app.py#{py_tag}]
PUT 1*:
+@lru_cache
+def compute(x: int, y: int) -> int:
+    return x * y
[README.md#{md_tag}]
PUT 1*:
+# Intro
+Updated intro.
"
    );

    let out = tool
        .execute(
            make_invocation(&patch, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .expect("block patch must execute");
    assert!(
        !out.is_error,
        "unexpected block error: {}",
        first_text(&out)
    );

    let rs_after = fs::read_to_string(ws.dir.join("lib.rs")).unwrap();
    assert!(rs_after.contains("format!(\"hello {name}\")"));
    assert!(rs_after.contains("pub fn keep() -> i32"));
    assert!(rs_after.contains("pub fn added_after_keep() -> i32"));

    let py_after = fs::read_to_string(ws.dir.join("app.py")).unwrap();
    assert_eq!(
        py_after,
        "@lru_cache\ndef compute(x: int, y: int) -> int:\n    return x * y\n\ndef tail():\n    return 0\n"
    );

    let md_after = fs::read_to_string(ws.dir.join("README.md")).unwrap();
    assert!(md_after.starts_with("# Intro\nUpdated intro.\n\n# Next Section\nKeep me.\n"));

    // Closing brace line must be rejected with enclosing block hint.
    let rs_tag2 = file_hash(&rs_after);
    let bad_closer = format!("[lib.rs#{rs_tag2}]\nPUT 3*:\n+nope\n");
    let err_out = tool
        .execute(make_invocation(&bad_closer, None, &fence), make_ctx(broker))
        .await
        .unwrap();
    assert!(err_out.is_error);
    assert!(first_text(&err_out).contains("closing delimiter"));
    assert!(first_text(&err_out).contains("PUT 1*:"));
}

#[tokio::test]
async fn cross_file_cut_paste_named_register_persistence_mv_rem_and_new_file() {
    let ws = TempWorkspace::new("clipboard-mv-rem");
    let src_a = "fn helper() {\n    println!(\"help\");\n}\n\nfn main() {}\n";
    let src_b = "// destination\n";
    fs::write(ws.dir.join("a.rs"), src_a).unwrap();
    fs::write(ws.dir.join("b.rs"), src_b).unwrap();
    #[cfg(unix)]
    fs::set_permissions(ws.dir.join("b.rs"), PermissionsExt::from_mode(0o755)).unwrap();

    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws.dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );
    let tool = HashlineEditTool::new();

    // Call 1: Cut block from a.rs into @helper + REM a.rs, paste into b.rs + MV b.rs -> "sub dir/moved.rs",
    // AND create brand-new file brand_new.rs via #NEW!
    let patch1 = format!(
        "\
[a.rs#{}]
CUT 1* @helper
REM
[b.rs#{}]
PUT >$:
+
PUT >$ @helper
MV \"sub dir/moved.rs\"
[brand_new.rs#NEW]
PUT <1:
+// freshly created
+pub const VERSION: u32 = 1;
",
        file_hash(src_a),
        file_hash(src_b),
    );
    let out1 = tool
        .execute(
            make_invocation(&patch1, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!out1.is_error, "patch1 failed: {}", first_text(&out1));

    assert!(!ws.dir.join("a.rs").exists(), "a.rs should be removed");
    assert!(!ws.dir.join("b.rs").exists(), "b.rs should be moved");
    let moved = fs::read_to_string(ws.dir.join("sub dir/moved.rs")).unwrap();
    assert!(moved.contains("fn helper()"));
    #[cfg(unix)]
    {
        let moved_mode = fs::symlink_metadata(ws.dir.join("sub dir/moved.rs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(moved_mode, 0o755, "MV + edit must preserve file mode");
    }
    assert_eq!(
        fs::read_to_string(ws.dir.join("brand_new.rs")).unwrap(),
        "// freshly created\npub const VERSION: u32 = 1;\n"
    );

    // Call 2: Named register @helper persists across tool calls!
    let new_tag = file_hash("// freshly created\npub const VERSION: u32 = 1;\n");
    let patch2 = format!("[brand_new.rs#{new_tag}]\nPUT >$ @helper\n");
    let out2 = tool
        .execute(
            make_invocation(&patch2, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!out2.is_error, "patch2 failed: {}", first_text(&out2));
    assert!(
        fs::read_to_string(ws.dir.join("brand_new.rs"))
            .unwrap()
            .contains("fn helper()")
    );

    // #NEW on an already-existing file must fail closed!
    let dup_new = "[brand_new.rs#NEW]\nPUT <1:\n+overwrite attempt\n";
    let out3 = tool
        .execute(make_invocation(dup_new, None, &fence), make_ctx(broker))
        .await
        .unwrap();
    assert!(out3.is_error);
    assert_eq!(out3.details_json["error_kind"], "AlreadyExists");
}

#[tokio::test]
async fn multi_file_atomic_staging_tag_mismatch_relocation_echo_seen_lines_and_noop_guard() {
    let ws = TempWorkspace::new("safety-guards");
    let file_one = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
    let file_two = "one\ntwo\nthree\n";
    fs::write(ws.dir.join("one.txt"), file_one).unwrap();
    fs::write(ws.dir.join("two.txt"), file_two).unwrap();

    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws.dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );
    let store = EditStore::new();
    let tool = HashlineEditTool::with_store(store.clone());

    // 1. Multi-file atomic staging: section 2 has a bad tag -> section 1 MUST NOT be written
    //    AND named register @leaked MUST NOT be committed!
    let bad_multi = format!(
        "[one.txt#{}]\nCUT 1.=1 @leaked\nPUT 2.=2:\n+BETA\n[two.txt#DEAD]\nPUT 1.=1:\n+ONE\n",
        file_hash(file_one)
    );
    let res = tool
        .execute(
            make_invocation(&bad_multi, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(res.is_error);
    assert_eq!(res.details_json["error_kind"], "TagMismatch");
    assert_eq!(
        fs::read_to_string(ws.dir.join("one.txt")).unwrap(),
        file_one,
        "section 1 must NOT be written when section 2 fails staging"
    );
    assert!(
        !store.start_clipboard_batch().named.contains_key("leaked"),
        "failed batch must NOT commit clipboard registers"
    );

    // 2. Boundary echo rejection: including untouched neighbor lines in PUT 2.=3: is rejected
    let echo_patch = format!(
        "[one.txt#{}]\nPUT 2.=3:\n+alpha\n+BETA\n+delta\n",
        file_hash(file_one)
    );
    let echo_res = tool
        .execute(
            make_invocation(&echo_patch, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(echo_res.is_error);
    assert_eq!(echo_res.details_json["error_kind"], "AmbiguousBoundary");

    // 3. Seen-line provenance guard: record partial read showing only lines 1..=2,
    //    attempt edit on unseen line 5 -> rejected with reveal, then retry succeeds!
    store.record_read("one.txt", file_one, Some(&[1, 2]));
    let unseen_patch = format!("[one.txt#{}]\nPUT 5.=5:\n+EPSILON\n", file_hash(file_one));
    let unseen_res = tool
        .execute(
            make_invocation(&unseen_patch, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(unseen_res.is_error);
    assert_eq!(unseen_res.details_json["error_kind"], "UnseenLines");
    assert!(first_text(&unseen_res).contains("5:epsilon"));

    // Now that line 5 was revealed & recorded, resending succeeds!
    let retry_res = tool
        .execute(
            make_invocation(&unseen_patch, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(
        !retry_res.is_error,
        "retry after reveal must succeed: {}",
        first_text(&retry_res)
    );

    // 4. Stale tag relocation: file_one was edited (or shifted externally), retry old tag ->
    //    reports stale tag + anchor relocation!
    let old_tag = file_hash(file_one);
    let shifted = "inserted_top\nalpha\nbeta\ngamma\ndelta\nEPSILON\n";
    fs::write(ws.dir.join("one.txt"), shifted).unwrap();
    let stale_patch = format!("[one.txt#{old_tag}]\nPUT 3.=3:\n+GAMMA\n");
    let stale_res = tool
        .execute(
            make_invocation(&stale_patch, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(stale_res.is_error);
    assert_eq!(stale_res.details_json["error_kind"], "TagMismatch");
    assert!(first_text(&stale_res).contains("Stale hashline tag"));
    assert!(first_text(&stale_res).contains("anchor line 3 moved -> line 4"));

    // 5. No-op loop guard escalates after NOOP_HARD_LIMIT identical no-ops!
    store.record_read("one.txt", shifted, None);
    let cur_tag = file_hash(shifted);
    let noop_patch = format!("[one.txt#{cur_tag}]\nPUT 1.=1:\n+inserted_top\n");
    for attempt in 1..=NOOP_HARD_LIMIT {
        let out = tool
            .execute(
                make_invocation(&noop_patch, None, &fence),
                make_ctx(broker.clone()),
            )
            .await
            .unwrap();
        assert!(out.is_error);
        if attempt < NOOP_HARD_LIMIT {
            assert_eq!(out.details_json["error_kind"], "NoChange");
        } else {
            assert_eq!(out.details_json["error_kind"], "NoChangeLoop");
            assert!(first_text(&out).contains("STOP."));
        }
    }
}

#[tokio::test]
async fn security_confinement_blocks_readonly_root_stale_epoch_symlinks_and_git_hooks() {
    let ws = TempWorkspace::new("security");
    fs::write(ws.dir.join("ok.txt"), "hello\n").unwrap();

    #[cfg(unix)]
    let outside = {
        let out_dir = TempWorkspace::new("outside");
        fs::write(out_dir.dir.join("secret.txt"), "do-not-touch\n").unwrap();
        symlink(out_dir.dir.join("secret.txt"), ws.dir.join("escape.txt")).unwrap();
        out_dir
    };

    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    let ro = ResourceHandleId::new("readonly").unwrap();
    let rw = ResourceHandleId::new("workspace").unwrap();
    broker.register_root(BrokeredRoot::open_default(ro, &ws.dir).unwrap());
    broker.register_root(
        BrokeredRoot::open_default(rw, &ws.dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );
    let tool = HashlineEditTool::new();

    // 1. Read-only root denies write with hard SdkError::CapabilityDenied
    let ok_patch = format!("[ok.txt#{}]\nPUT 1.=1:\n+world\n", file_hash("hello\n"));
    let err = tool
        .execute(
            make_invocation(&ok_patch, Some("readonly"), &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SdkError::CapabilityDenied(_)));

    // 2. Symlink escape denied with hard SdkError::CapabilityDenied
    #[cfg(unix)]
    {
        let sym_patch = format!(
            "[escape.txt#{}]\nPUT 1.=1:\n+pwned\n",
            file_hash("do-not-touch\n")
        );
        let err = tool
            .execute(
                make_invocation(&sym_patch, Some("workspace"), &fence),
                make_ctx(broker.clone()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SdkError::CapabilityDenied(_)));
        assert_eq!(
            fs::read_to_string(outside.dir.join("secret.txt")).unwrap(),
            "do-not-touch\n"
        );
    }

    // 3. Reserved metadata path (.git/hooks/pre-commit) denied with hard SdkError::CapabilityDenied
    let git_patch = "[.git/hooks/pre-commit#NEW]\nPUT <1:\n+#!/bin/sh\n+echo pwn\n";
    let err = tool
        .execute(
            make_invocation(git_patch, Some("workspace"), &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SdkError::CapabilityDenied(_)));

    // 4. Stale fencing epoch denied with hard SdkError::StaleEpoch
    let stale_inv = make_invocation(&ok_patch, Some("workspace"), &fence);
    fence.advance_policy(PolicyEpoch::new(2));
    let err = tool.execute(stale_inv, make_ctx(broker)).await.unwrap_err();
    assert!(matches!(err, SdkError::StaleEpoch(_)));
}

// ============================================================================
// Astra 6.3 Code Review Regression Suite (C1, H1-H8, M1-M9, L1-L4)
// ============================================================================

#[tokio::test]
async fn astra_c1_h2_multi_file_commit_failure_rolls_back_prior_files_and_store() {
    use std::{collections::HashMap, sync::Mutex};

    use async_trait::async_trait;
    use oms_contracts::RelativeResourcePath;
    use oms_tool_edit::{BackendError, FileBackend, apply_patch_transactional};

    struct FailingSecondWriteBackend {
        files: Mutex<HashMap<String, Vec<u8>>>,
        fail_on_path: String,
    }

    #[async_trait]
    impl FileBackend for FailingSecondWriteBackend {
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
            if path.as_str() == self.fail_on_path {
                return Err(BackendError::Io("simulated ENOSPC".to_owned()));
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

    let mut initial = HashMap::new();
    initial.insert("first.txt".to_owned(), b"orig-1\n".to_vec());
    initial.insert("second.txt".to_owned(), b"orig-2\n".to_vec());
    initial.insert("moved.txt".to_owned(), b"orig-mv\n".to_vec());

    let backend = FailingSecondWriteBackend {
        files: Mutex::new(initial),
        fail_on_path: "second.txt".to_owned(),
    };
    let store = EditStore::new();
    let patch = format!(
        "[moved.txt#{}]\nPUT 1.=1:\n+changed-mv\nMV moved_dest.txt\n[first.txt#{}]\nCUT 1.=1 @saved\nPUT <1:\n+changed-1\n[second.txt#{}]\nPUT 1.=1:\n+changed-2\n",
        file_hash("orig-mv\n"),
        file_hash("orig-1\n"),
        file_hash("orig-2\n"),
    );

    let err = apply_patch_transactional(&patch, &backend, &store)
        .await
        .expect_err("second.txt write must fail");
    let _ = err;

    // ALL prior writes & moves MUST be rolled back to exact original bytes & locations!
    let guard = backend.files.lock().unwrap();
    assert_eq!(guard.get("first.txt").unwrap(), b"orig-1\n");
    assert_eq!(guard.get("second.txt").unwrap(), b"orig-2\n");
    assert_eq!(guard.get("moved.txt").unwrap(), b"orig-mv\n");
    assert!(!guard.contains_key("moved_dest.txt"));
    // Neither snapshot store nor clipboard registers should have been mutated!
    assert!(
        store
            .by_hash("first.txt", &file_hash("changed-1\n"))
            .is_none()
    );
    assert!(!store.start_clipboard_batch().named.contains_key("saved"));
}

#[tokio::test]
async fn astra_h1_move_chain_and_two_file_swap_cycle() {
    let ws = TempWorkspace::new("astra-h1-moves");
    fs::write(ws.dir.join("a.txt"), "A\n").unwrap();
    fs::write(ws.dir.join("b.txt"), "B\n").unwrap();
    fs::write(ws.dir.join("x.txt"), "X\n").unwrap();
    fs::write(ws.dir.join("y.txt"), "Y\n").unwrap();

    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws.dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );
    let tool = HashlineEditTool::new();

    // Chain `a -> b` followed by `b -> c` in section order + swap cycle `x <-> y` with edit!
    let patch = format!(
        "\
[a.txt#{}]
MV b.txt
[b.txt#{}]
MV c.txt
[x.txt#{}]
PUT 1.=1:
+X_SWAPPED
MV y.txt
[y.txt#{}]
MV x.txt
",
        file_hash("A\n"),
        file_hash("B\n"),
        file_hash("X\n"),
        file_hash("Y\n"),
    );

    let out = tool
        .execute(make_invocation(&patch, None, &fence), make_ctx(broker))
        .await
        .unwrap();
    assert!(
        !out.is_error,
        "move chain + swap must succeed: {}",
        first_text(&out)
    );

    assert!(!ws.dir.join("a.txt").exists());
    assert_eq!(fs::read_to_string(ws.dir.join("b.txt")).unwrap(), "A\n");
    assert_eq!(fs::read_to_string(ws.dir.join("c.txt")).unwrap(), "B\n");
    assert_eq!(fs::read_to_string(ws.dir.join("x.txt")).unwrap(), "Y\n");
    assert_eq!(
        fs::read_to_string(ws.dir.join("y.txt")).unwrap(),
        "X_SWAPPED\n"
    );
}

#[tokio::test]
async fn astra_h3_h4_h7_h8_verbatim_yaml_mixed_eol_interleaved_clipboard_and_size_cap() {
    let ws = TempWorkspace::new("astra-h3-h4-h7-h8");
    // H4: Mixed CRLF/LF file + lone CR file
    fs::write(ws.dir.join("mixed.txt"), b"one\r\ntwo\nthree\r\n").unwrap();
    fs::write(ws.dir.join("cr_only.txt"), b"first\rsecond\r").unwrap();
    // H7: Interleaved clipboard files
    fs::write(ws.dir.join("a.txt"), "alpha\nbeta\n").unwrap();
    fs::write(ws.dir.join("b.txt"), "head\n").unwrap();

    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws.dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );
    let tool = HashlineEditTool::new();

    // H3: Verbatim YAML numbered keys are NOT stripped
    let yaml_patch = "[example.yaml#NEW]\nPUT <1:\n+1: first\n+2: second\n+3: third\n";
    let out = tool
        .execute(
            make_invocation(yaml_patch, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(!out.is_error);
    assert_eq!(
        fs::read_to_string(ws.dir.join("example.yaml")).unwrap(),
        "1: first\n2: second\n3: third\n"
    );

    // H4: Mixed CRLF/LF untouched line 2 keeps `\n`; lone CR file keeps `\r`!
    let eol_patch = format!(
        "[mixed.txt#{}]\nPUT 3.=3:\n+THREE\n[cr_only.txt#{}]\nPUT 2.=2:\n+SECOND\n",
        file_hash("one\ntwo\nthree\n"),
        file_hash("first\nsecond\n"),
    );
    let out_eol = tool
        .execute(
            make_invocation(&eol_patch, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(
        !out_eol.is_error,
        "mixed eol edit failed: {}",
        first_text(&out_eol)
    );
    assert_eq!(
        fs::read(ws.dir.join("mixed.txt")).unwrap(),
        b"one\r\ntwo\nTHREE\r\n"
    );
    assert_eq!(
        fs::read(ws.dir.join("cr_only.txt")).unwrap(),
        b"first\rSECOND\r"
    );

    // H7: Interleaved `[a] CUT 1.=1 @r` -> `[b] PUT >$ @r` -> `[a] CUT 2.=2 @r`:
    // `b.txt` MUST receive `alpha` (NOT `beta`!)
    let tag_a = file_hash("alpha\nbeta\n");
    let tag_b = file_hash("head\n");
    let interleave_patch = format!(
        "[a.txt#{tag_a}]\nCUT 1.=1 @r\n[b.txt#{tag_b}]\nPUT >$ @r\n[a.txt#{tag_a}]\nCUT 2.=2 @r\n"
    );
    let out_il = tool
        .execute(
            make_invocation(&interleave_patch, None, &fence),
            make_ctx(broker.clone()),
        )
        .await
        .unwrap();
    assert!(
        !out_il.is_error,
        "interleaved clipboard failed: {}",
        first_text(&out_il)
    );
    assert_eq!(
        fs::read_to_string(ws.dir.join("b.txt")).unwrap(),
        "head\nalpha\n"
    );
    assert_eq!(fs::read_to_string(ws.dir.join("a.txt")).unwrap(), "");

    // H8: Oversized staged output (> 4 MiB) rejected BEFORE writing earlier section!
    let huge_line = "x".repeat(oms_tool_edit::MAX_EDIT_FILE_BYTES + 10);
    let oversized_patch = format!(
        "[b.txt#{}]\nPUT 1.=1:\n+SHOULD_NOT_WRITE\n[huge.txt#NEW]\nPUT <1:\n+{huge_line}\n",
        file_hash("head\nalpha\n")
    );
    let out_big = tool
        .execute(
            make_invocation(&oversized_patch, None, &fence),
            make_ctx(broker),
        )
        .await
        .unwrap();
    assert!(out_big.is_error);
    assert_eq!(
        fs::read_to_string(ws.dir.join("b.txt")).unwrap(),
        "head\nalpha\n",
        "earlier section must not commit when a later staged file exceeds 4 MiB"
    );
}

#[test]
fn astra_h5_h6_m3_m4_block_resolver_edge_cases() {
    use oms_tool_edit::{Rejection, resolve_block_at};

    // H5: Inline attribute + single-line fn must NOT skip into fn second()!
    let rust_attr = "#[inline] fn first() {}\nfn second() {\n    work();\n}\n";
    let err = resolve_block_at("lib.rs", rust_attr, 1).unwrap_err();
    assert_eq!(err.kind, Rejection::UnresolvedBlock);
    assert!(err.message.contains("single-line construct"));

    // H6: `if ... { ... } else { ... }` resolves the complete compound statement!
    let rust_if_else = "if condition {\n    first();\n} else {\n    second();\n}\nlet after = 1;\n";
    let span = resolve_block_at("lib.rs", rust_if_else, 1).unwrap();
    assert_eq!((span.start, span.end), (1, 5));

    // M3: Python dedented comment inside suite does NOT prematurely end the block!
    let py_comment =
        "def example():\n    first()\n# explanatory comment\n    second()\n\nnext_statement()\n";
    let py_span = resolve_block_at("app.py", py_comment, 1).unwrap();
    assert_eq!((py_span.start, py_span.end), (1, 4));

    // M4: TypeScript parameter object type `{ enabled: boolean }` is NOT mistaken for body!
    let ts_fn = "function configure(\n    options: { enabled: boolean },\n) {\n    return options.enabled;\n}\n";
    let ts_span = resolve_block_at("cfg.ts", ts_fn, 1).unwrap();
    assert_eq!((ts_span.start, ts_span.end), (1, 5));
}

#[tokio::test]
async fn astra_m1_m2_m5_m6_m8_m9_l1_l2_l3_l4_regressions() {
    use oms_contracts::ToolProgressUpdate;
    use oms_sdk::ProgressSink;
    use oms_tool_edit::{
        Anchor, Clipboard, Cursor, Edit, Rejection, apply_edits, parse_patch, unified_diff,
    };

    struct FailingPostCommitProgress {
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ProgressSink for FailingPostCommitProgress {
        async fn report(&self, _update: ToolProgressUpdate, _ctx: Vec<u8>) -> Result<(), SdkError> {
            let count = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if count == 0 {
                Ok(())
            } else {
                Err(SdkError::Internal("sink closed after commit".into()))
            }
        }
    }

    // M1: Intentional blank final line without trailing newline + EOF insert
    let m1_edits = vec![
        Edit::Insert {
            cursor: Cursor::BeforeAnchor(Anchor::new(2)),
            text: String::new(),
            replacement: true,
            index: 0,
        },
        Edit::Delete {
            anchor: Anchor::new(2),
            index: 1,
        },
        Edit::Insert {
            cursor: Cursor::Eof,
            text: "c".to_owned(),
            replacement: false,
            index: 2,
        },
    ];
    let m1_res = apply_edits("a\nb", &m1_edits, None).unwrap();
    assert_eq!(m1_res.text, "a\n\nc");

    // M5: Unpaired *** Begin Patch / *** End Patch rejected
    assert!(parse_patch("*** Begin Patch\n[a.txt#NEW]\nPUT <1:\n+hi\n").is_err());
    assert!(parse_patch("[a.txt#NEW]\nPUT <1:\n+hi\n*** End Patch\n").is_err());

    // M6: Public apply_edits does NOT mutate caller's clipboard on failure
    let mut clip = Clipboard::default();
    let fail_edits = vec![
        Edit::Cut {
            start: Anchor::new(1),
            end: Anchor::new(1),
            register: Some("should_not_leak".to_owned()),
        },
        Edit::Cut {
            start: Anchor::new(99),
            end: Anchor::new(99),
            register: None,
        },
    ];
    assert!(apply_edits("line1\n", &fail_edits, Some(&mut clip)).is_err());
    assert!(!clip.named.contains_key("should_not_leak"));

    // M9 & L2: unified_diff preserves terminal-newline diffs and emits bare `/dev/null`
    let nl_diff = unified_diff("f.txt", "f.txt", "alpha", "alpha\n");
    assert!(nl_diff.contains("\\ No newline at end of file"));
    let new_diff = unified_diff("/dev/null", "new.txt", "", "hello\n");
    assert!(new_diff.contains("--- /dev/null\n+++ b/new.txt\n"));
    assert!(!new_diff.contains("a//dev/null"));

    // L1: Independent two-line leading boundary echo detection
    let l1_src = "alpha\nbravo\ncharlie\ndelta\n";
    let l1_edits = vec![
        Edit::Insert {
            cursor: Cursor::BeforeAnchor(Anchor::new(3)),
            text: "alpha".to_owned(),
            replacement: true,
            index: 0,
        },
        Edit::Insert {
            cursor: Cursor::BeforeAnchor(Anchor::new(3)),
            text: "bravo".to_owned(),
            replacement: true,
            index: 1,
        },
        Edit::Insert {
            cursor: Cursor::BeforeAnchor(Anchor::new(3)),
            text: "replacement".to_owned(),
            replacement: true,
            index: 2,
        },
        Edit::Delete {
            anchor: Anchor::new(3),
            index: 3,
        },
        Edit::Delete {
            anchor: Anchor::new(4),
            index: 4,
        },
    ];
    let l1_err = apply_edits(l1_src, &l1_edits, None).unwrap_err();
    assert_eq!(l1_err.kind, Rejection::AmbiguousBoundary);

    // L4: `CUT` after `REM` rejected
    let rem_then_cut = parse_patch("[a.txt#1234]\nREM\nCUT 1.=1 @saved\n").unwrap();
    assert!(rem_then_cut.sections[0].parse_body().is_err());

    // M2 (BOM on #NEW), L3 (trailing Markdown spaces in summary), and M8 (post-commit progress fail)
    let ws = TempWorkspace::new("astra-m2-m8-l3");
    let fence = LiveEpochFence::initial();
    let broker = Arc::new(ConfinedFsCapBroker::new(fence.clone()));
    broker.register_root(
        BrokeredRoot::open_default(ResourceHandleId::new("workspace").unwrap(), &ws.dir)
            .unwrap()
            .with_write_enabled(DEFAULT_MAX_WRITE_BYTES),
    );
    let tool = HashlineEditTool::new();

    // Create BOM-prefixed Markdown file whose line ends with two trailing spaces (hard break)
    let bom_md_patch = "[doc.md#NEW]\nPUT <1:\n+\u{FEFF}hello  \n";
    let ctx = ToolExecutionContext {
        host_caps: broker.clone(),
        progress: ProgressReporter::new(
            LogicalCallId::new(1),
            Arc::new(FailingPostCommitProgress {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
        ),
        cancel: CancelSignal::never(),
        earlier_settled: oms_sdk::EarlierSettled::default(),
    };
    let out = tool
        .execute(make_invocation(bom_md_patch, None, &fence), ctx)
        .await
        .expect("M8: post-commit progress error must NOT fail a committed edit");
    assert!(!out.is_error);
    assert!(out.details_json["progress_warning"].is_string());

    // M2: Creation tag must match canonical BOM-stripped file_hash!
    let expected_tag = file_hash("hello  \n");
    assert_eq!(out.details_json["files"][0]["new_tag"], expected_tag);

    // L3: Final numbered line in summary preserves trailing two spaces!
    assert!(
        first_text(&out).ends_with("1:hello  "),
        "expected trailing two spaces preserved, got: {:?}",
        first_text(&out)
    );

    // Follow-up edit using the creation tag succeeds seamlessly!
    let follow_up = format!("[doc.md#{expected_tag}]\nPUT 1.=1:\n+updated\n");
    let out2 = tool
        .execute(make_invocation(&follow_up, None, &fence), make_ctx(broker))
        .await
        .unwrap();
    assert!(
        !out2.is_error,
        "follow-up after BOM #NEW failed: {}",
        first_text(&out2)
    );
    assert!(
        fs::read_to_string(ws.dir.join("doc.md"))
            .unwrap()
            .starts_with('\u{FEFF}')
    );
}
